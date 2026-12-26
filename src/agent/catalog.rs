mod relationships;
pub(super) use relationships::{Lookup, relationships};
pub use relationships::{RelationshipDirection, RelationshipResult};

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    db::{
        DatabaseConnection, DatabaseError,
        catalog::{
            CatalogEntry, CatalogKind, CatalogMetadata, CatalogRequest, CatalogRequestKey,
            CatalogSearchHit, CatalogSearchObjectScope, CatalogSearchPage, CatalogSearchRequest,
            CatalogTarget, ConstraintMetadata, DdlProvenance, MAX_CATALOG_PAGE_SIZE,
            MAX_CATALOG_SEARCH_RESULTS, OptionalMetadata, QualifiedName,
        },
    },
    identity::ConnectionIdentity,
    profile::{ConnectionProfile, DatabaseKind},
    sql::{SqlDialect, quote_identifier},
};

use super::{
    selection::{AgentError, AgentErrorCode},
    types::AgentTarget,
};

#[derive(Clone, Debug, Serialize)]
pub struct SchemaSearchResult {
    pub target: AgentTarget,
    pub hits: Vec<SchemaSearchHit>,
    pub total_count: Option<usize>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct SchemaSearchHit {
    pub kind: CatalogKind,
    pub name: String,
    pub qualified_path: String,
    /// Round-trippable identifier, unlike the display-only qualified path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub describe_name: Option<String>,
    pub native_kind: String,
    pub comment: Option<String>,
}

impl From<CatalogSearchHit> for SchemaSearchHit {
    fn from(hit: CatalogSearchHit) -> Self {
        Self {
            qualified_path: hit.qualified_path(),
            describe_name: None,
            kind: hit.entry.kind,
            name: hit.entry.qualified_name.object,
            native_kind: hit.entry.native_kind,
            comment: match hit.entry.comment {
                OptionalMetadata::Supported(value) => value,
                OptionalMetadata::Unsupported => None,
            },
        }
    }
}

fn database_error(error: DatabaseError) -> AgentError {
    AgentError {
        code: AgentErrorCode::DatabaseFailure,
        message: error.to_string(),
    }
}

async fn search(
    connection: &DatabaseConnection,
    profile: &ConnectionProfile,
    query: String,
    object_scope: CatalogSearchObjectScope,
    limit: usize,
) -> Result<CatalogSearchPage, AgentError> {
    let request = CatalogSearchRequest {
        connection: ConnectionIdentity {
            profile_id: profile.id,
            generation: 0,
        },
        session_id: 1,
        generation: 1,
        query,
        scope: profile.catalog_scope.clone(),
        object_scope,
        limit,
    };
    connection
        .search_catalog(&request)
        .await
        .map_err(database_error)
}

pub async fn search_schema(
    connection: &DatabaseConnection,
    profile: &ConnectionProfile,
    target: AgentTarget,
    query: String,
    limit: usize,
) -> Result<SchemaSearchResult, AgentError> {
    let page = search(
        connection,
        profile,
        query,
        CatalogSearchObjectScope::AllObjects,
        limit,
    )
    .await?;
    Ok(SchemaSearchResult {
        target,
        hits: page
            .hits
            .into_iter()
            .map(|hit| {
                let describe_name = hit
                    .entry
                    .kind
                    .is_relation()
                    .then(|| relation_path(&hit.entry.qualified_name, profile.kind));
                SchemaSearchHit {
                    describe_name,
                    ..hit.into()
                }
            })
            .collect(),
        total_count: page.total_count,
        truncated: page.truncated,
    })
}

#[derive(Debug, Serialize)]
pub struct ObjectDescription {
    pub target: AgentTarget,
    pub object: Value,
    pub columns: Vec<Value>,
    pub constraints: Vec<Value>,
    pub indexes: Vec<Value>,
    pub metadata_status: MetadataStatus,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ddl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ddl_provenance: Option<DdlProvenance>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    Partial,
    Unsupported,
}

#[derive(Debug, Serialize)]
pub struct MetadataStatus {
    pub columns: Coverage,
    pub primary_keys: Coverage,
    pub foreign_keys: Coverage,
    pub indexes: Coverage,
}

impl MetadataStatus {
    fn for_driver(kind: DatabaseKind) -> Self {
        use Coverage::*;
        use DatabaseKind::*;
        // Describe only promises the metadata provided by RelationChildren.
        // DuckDB reports PK positions on columns, not constraint entries.
        let (primary_keys, foreign_keys, indexes) = match kind {
            Postgres | Sqlite | MySql | MariaDb | TiDb | SqlServer => {
                (Complete, Complete, Complete)
            }
            CockroachDb => (Complete, Unsupported, Complete),
            DuckDb => (Partial, Unsupported, Partial),
            _ => (Unsupported, Unsupported, Unsupported),
        };
        Self {
            columns: Complete,
            primary_keys,
            foreign_keys,
            indexes,
        }
    }

    fn mark_truncated(&mut self) {
        for status in [
            &mut self.columns,
            &mut self.primary_keys,
            &mut self.foreign_keys,
            &mut self.indexes,
        ] {
            if *status == Coverage::Complete {
                *status = Coverage::Partial;
            }
        }
    }
}

fn parse_name(name: &str) -> Result<QualifiedName, AgentError> {
    let invalid = || AgentError {
        code: AgentErrorCode::ObjectNotFound,
        message: "Expected a table or view name, optionally qualified by schema and database."
            .into(),
    };
    let name = name.trim();
    let mut parts = if name.contains(['"', '`']) {
        sqlparser::parser::Parser::new(&sqlparser::dialect::GenericDialect)
            .try_with_sql(name)
            .and_then(|mut parser| parser.parse_multipart_identifier())
            .map_err(|_| invalid())?
            .into_iter()
            .map(|ident| ident.value)
            .collect::<Vec<_>>()
    } else {
        // SQLite's database name may itself be a path containing dots.
        let mut parts = name.rsplitn(3, '.').map(str::to_owned).collect::<Vec<_>>();
        parts.reverse();
        parts
    };
    if parts.len() > 3 || parts.iter().any(String::is_empty) {
        return Err(invalid());
    }
    Ok(QualifiedName {
        object: parts.pop().ok_or_else(invalid)?,
        schema: parts.pop(),
        database: parts.pop(),
    })
}

// CatalogSearchHit::qualified_path is a display label: it collapses adjacent
// equal names and doesn't quote dots. A describe candidate must parse back.
fn relation_path(name: &QualifiedName, kind: DatabaseKind) -> String {
    let database_is_schema = matches!(
        kind,
        DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb | DatabaseKind::ClickHouse
    ) || kind.is_search_rest();
    name.database
        .iter()
        .chain(name.schema.iter().filter(|_| !database_is_schema))
        .chain(std::iter::once(&name.object))
        .map(|part| {
            if part.starts_with(|c: char| c.is_alphabetic() || c == '_')
                && part.chars().all(|c| c.is_alphanumeric() || c == '_')
            {
                part.clone()
            } else {
                quote_identifier(part, SqlDialect::Generic)
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

async fn exact_relation(
    connection: &DatabaseConnection,
    profile: &ConnectionProfile,
    name: &str,
) -> Result<CatalogEntry, AgentError> {
    let requested = parse_name(name)?;
    let (mut matches, truncated) = match connection {
        DatabaseConnection::Sqlite(db) => (
            db.exact_relations(&requested, &profile.catalog_scope)
                .await
                .map_err(database_error)?,
            false,
        ),
        DatabaseConnection::Postgres(db) => (
            db.exact_relations(&requested, &profile.catalog_scope)
                .await
                .map_err(database_error)?,
            false,
        ),
        _ => {
            let page = search(
                connection,
                profile,
                requested.object.clone(),
                CatalogSearchObjectScope::RelationsOnly,
                MAX_CATALOG_SEARCH_RESULTS,
            )
            .await?;
            // The catalog search ranks fuzzy matches. Never infer identity from that order.
            let matches = page
                .hits
                .into_iter()
                .filter(|hit| {
                    let qualified = &hit.entry.qualified_name;
                    let namespace = qualified.schema.as_ref().or(qualified.database.as_ref());
                    hit.entry.kind.is_relation()
                        && qualified.object == requested.object
                        && (requested.schema.is_none() || requested.schema.as_ref() == namespace)
                        && (requested.database.is_none()
                            || requested.database == qualified.database)
                })
                .take(5)
                .map(|hit| hit.entry)
                .collect::<Vec<_>>();
            (matches, page.truncated)
        }
    };
    if matches.len() > 1 {
        let candidates = matches
            .iter()
            .map(|hit| {
                let path = relation_path(&hit.qualified_name, profile.kind);
                crate::security::sanitize_terminal_text(&path)
                    .replace(['\n', '\t'], " ")
                    .chars()
                    .take(256)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AgentError {
            code: AgentErrorCode::ObjectAmbiguous,
            message: format!("Ambiguous object name. Use a qualified name such as {candidates}."),
        });
    }
    if truncated {
        return Err(AgentError {
            code: AgentErrorCode::ResultTooLarge,
            message: "Catalog search was truncated. Narrow the profile's catalog scope to verify a unique match.".into(),
        });
    }
    matches.pop().ok_or_else(|| AgentError {
        code: AgentErrorCode::ObjectNotFound,
        message:
            "Table or view not found in the selected catalog scope. Use the exact catalog spelling."
                .into(),
    })
}

fn children_request(hit: &CatalogEntry, profile: &ConnectionProfile) -> CatalogRequest {
    CatalogRequest {
        key: CatalogRequestKey {
            connection: ConnectionIdentity {
                profile_id: profile.id,
                generation: 0,
            },
            catalog_epoch: 0,
            request_id: 1,
            target: CatalogTarget::RelationChildren {
                relation: hit.id.clone(),
            },
            cursor: None,
        },
        scope: profile.catalog_scope.clone(),
        page_size: MAX_CATALOG_PAGE_SIZE,
    }
}

fn object_info(hit: &CatalogEntry, profile: &ConnectionProfile) -> Value {
    let mut object = json!({
        "kind": hit.kind,
        "name": hit.qualified_name.object,
        "qualified_path": relation_path(&hit.qualified_name, profile.kind),
        "native_kind": hit.native_kind,
    });
    if let OptionalMetadata::Supported(value) = &hit.comment {
        object["comment"] = json!(value);
    }
    object
}

pub(super) async fn describe_object(
    connection: &DatabaseConnection,
    profile: &ConnectionProfile,
    mut target: AgentTarget,
    name: &str,
    include_ddl: bool,
    max_bytes: usize,
) -> Result<ObjectDescription, AgentError> {
    let hit = exact_relation(connection, profile, name).await?;
    let mut request = children_request(&hit, profile);
    let (ddl, ddl_provenance) = if include_ddl {
        let definition = connection
            .relation_ddl_with_scope(&hit.id, &profile.catalog_scope)
            .await
            .map_err(database_error)?;
        (Some(definition.sql), Some(definition.provenance))
    } else {
        (None, None)
    };
    target.schema = hit.qualified_name.schema.clone();
    let mut description = ObjectDescription {
        target,
        object: object_info(&hit, profile),
        metadata_status: MetadataStatus::for_driver(profile.kind),
        columns: Vec::new(),
        constraints: Vec::new(),
        indexes: Vec::new(),
        truncated: false,
        ddl,
        ddl_provenance,
    };
    // Count the envelope (including any DDL) once, then only the appended array items.
    let mut remaining = max_bytes
        .checked_sub(serde_json::to_vec(&description).map_or(usize::MAX, |json| json.len()))
        .ok_or_else(|| AgentError {
            code: AgentErrorCode::ResultTooLarge,
            message: "Object description exceeds the result-size limit. Try omitting DDL.".into(),
        })?;
    // DDL may omit children (ClickHouse) or the next cursor (MySQL family).
    // Read metadata through the same paged interface with and without DDL.
    loop {
        let children = connection
            .load_catalog_page(&request)
            .await
            .map_err(database_error)?;
        for entry in children.entries {
            if !description.append(entry, &mut remaining) {
                description.truncated = true;
                description.metadata_status.mark_truncated();
                return Ok(description);
            }
        }
        let Some(cursor) = children.next_cursor else {
            return Ok(description);
        };
        request.key.cursor = Some(cursor);
        request.key.request_id += 1;
    }
}

impl ObjectDescription {
    fn append(&mut self, entry: CatalogEntry, remaining: &mut usize) -> bool {
        let name = entry.qualified_name.object;
        let kind = entry.kind;
        let (array, item) = match entry.metadata {
            CatalogMetadata::Column(column) => {
                let mut details = json!({
                    "name": name, "ordinal_position": column.ordinal_position,
                    "native_type": column.native_type, "nullable": column.nullable,
                });
                if let OptionalMetadata::Supported(value) = column.default_expression {
                    details["default_expression"] = json!(value);
                }
                if let OptionalMetadata::Supported(value) = column.comment {
                    details["comment"] = json!(value);
                }
                // DuckDB exposes primary keys only as column memberships.
                if let Some(key) = column
                    .constraint_memberships
                    .iter()
                    .find(|membership| membership.constraint_id.kind == CatalogKind::PrimaryKey)
                {
                    details["primary_key_position"] = json!(key.ordinal_position);
                }
                (&mut self.columns, details)
            }
            CatalogMetadata::Index(index) => {
                if index.columns.is_empty()
                    || index.columns.iter().any(|c| c.starts_with("<expression:"))
                {
                    self.metadata_status.indexes = Coverage::Partial;
                }
                (
                    &mut self.indexes,
                    json!({
                        "name": name, "columns": index.columns, "unique": index.unique,
                    }),
                )
            }
            CatalogMetadata::Constraint(constraint) => (
                &mut self.constraints,
                match constraint {
                    ConstraintMetadata::PrimaryKey { columns }
                    | ConstraintMetadata::Unique { columns } => {
                        json!({"name": name, "kind": kind, "columns": columns})
                    }
                    ConstraintMetadata::ForeignKey {
                        columns,
                        referenced_relation,
                        referenced_columns,
                    } => json!({"name": name, "kind": kind, "columns": columns,
                        "referenced_relation": referenced_relation, "referenced_columns": referenced_columns}),
                    ConstraintMetadata::Check { expression } => {
                        json!({"name": name, "kind": kind, "expression": expression})
                    }
                },
            ),
            CatalogMetadata::None => return true,
        };
        let bytes = item.to_string().len() + usize::from(!array.is_empty());
        if bytes > *remaining {
            return false;
        }
        *remaining -= bytes;
        array.push(item);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{CatalogSelection, import_connection_url};

    #[test]
    fn describe_paths_preserve_repeated_and_quoted_names() {
        for (kind, name) in [
            (DatabaseKind::Sqlite, r#""/tmp/app.db".main."order.items""#),
            (DatabaseKind::Postgres, r#"orders.orders.orders"#),
            (DatabaseKind::Postgres, r#"app.public."a""b.c""#),
        ] {
            let expected = parse_name(name).unwrap();
            let path = relation_path(&expected, kind);
            assert_eq!(parse_name(&path).unwrap(), expected);
        }
        let mysql = parse_name("app.app.app").unwrap();
        assert_eq!(relation_path(&mysql, DatabaseKind::MySql), "app.app");
    }

    #[tokio::test]
    async fn duplicate_names_require_a_schema_and_respect_the_profile_scope() {
        let mut profile = import_connection_url(":memory:", None).unwrap().profile;
        let main_only = profile.catalog_scope.clone();
        profile.catalog_scope.databases = CatalogSelection::All;
        let db = DatabaseConnection::connect(&profile, None).await.unwrap();
        db.execute(
            r#"ATTACH DATABASE ':memory:' AS archive;
               CREATE TABLE main.users (id INTEGER);
               CREATE TABLE archive.users (name TEXT);
               CREATE TABLE main."archive.users" (value TEXT);"#,
        )
        .await
        .unwrap();
        let error = exact_relation(&db, &profile, "users").await.unwrap_err();
        assert_eq!(error.code, AgentErrorCode::ObjectAmbiguous);
        assert!(error.message.contains("main.users"));
        assert!(error.message.contains("archive.users"));
        let archived = exact_relation(&db, &profile, "archive.users")
            .await
            .unwrap();
        assert_eq!(archived.qualified_name.schema.as_deref(), Some("archive"));
        let literal = exact_relation(&db, &profile, r#"main."archive.users""#)
            .await
            .unwrap();
        assert_eq!(literal.qualified_name.object, "archive.users");
        profile.catalog_scope = main_only;
        let visible = exact_relation(&db, &profile, "users").await.unwrap();
        assert_eq!(visible.qualified_name.schema.as_deref(), Some("main"));
        assert_eq!(
            exact_relation(&db, &profile, "archive.users")
                .await
                .unwrap_err()
                .code,
            AgentErrorCode::ObjectNotFound
        );
        db.close().await;
    }
}
