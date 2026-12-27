//! Scoped catalog lookups shared by the TUI and the agent. No row values are cached.
use super::{DatabaseConnection, DatabaseError, catalog::*};
use crate::{
    identity::ConnectionIdentity,
    profile::{CatalogScope, DatabaseKind},
};
use sha2::{Digest, Sha256};

pub(crate) fn in_scope(name: &QualifiedName, scope: &CatalogScope) -> bool {
    let (Some(db), Some(schema)) = (&name.database, &name.schema) else {
        return false;
    };
    scope.allows_database(db) && scope.allows_schema(db, schema)
}

pub(crate) fn supports_incoming(kind: DatabaseKind) -> bool {
    matches!(kind, DatabaseKind::Postgres | DatabaseKind::Sqlite)
}

pub(crate) fn supports_outgoing(kind: DatabaseKind) -> bool {
    supports_incoming(kind)
        || matches!(
            kind,
            DatabaseKind::MySql
                | DatabaseKind::MariaDb
                | DatabaseKind::TiDb
                | DatabaseKind::SqlServer
        )
}

pub(crate) fn children_request(hit: &CatalogEntry, scope: &CatalogScope) -> CatalogRequest {
    CatalogRequest {
        key: CatalogRequestKey {
            connection: ConnectionIdentity {
                profile_id: hit.id.profile_id(),
                generation: 0,
            },
            catalog_epoch: 0,
            request_id: 1,
            target: CatalogTarget::RelationChildren {
                relation: hit.id.clone(),
            },
            cursor: None,
        },
        scope: scope.clone(),
        page_size: MAX_CATALOG_PAGE_SIZE,
    }
}

async fn outgoing_links(
    connection: &DatabaseConnection,
    scope: &CatalogScope,
    hit: &CatalogEntry,
    request: LinkRequest,
) -> Result<LinkPage, DatabaseError> {
    let mut query = children_request(hit, scope);
    let mut links = Vec::new();
    loop {
        let children = connection.load_catalog_page(&query).await?;
        for entry in children.entries {
            if let CatalogMetadata::Constraint(ConstraintMetadata::ForeignKey {
                columns,
                referenced_relation,
                referenced_columns,
            }) = entry.metadata
                && in_scope(&referenced_relation, scope)
            {
                links.push(ForeignKeyLink {
                    constraint: entry.qualified_name.object,
                    from: hit.qualified_name.clone(),
                    to: referenced_relation,
                    column_pairs: (!columns.is_empty()
                        && columns.len() == referenced_columns.len())
                    .then(|| columns.into_iter().zip(referenced_columns).collect()),
                });
            }
        }
        let Some(cursor) = children.next_cursor else {
            break;
        };
        query.key.cursor = Some(cursor);
        query.key.request_id += 1;
    }
    links.sort_by(|a, b| a.constraint.cmp(&b.constraint));
    let revision = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&links).expect("foreign key metadata"))
    );
    Ok(LinkPage {
        revision,
        links: links
            .into_iter()
            .skip(request.edge_offset as usize)
            .take(request.limit + 1)
            .collect(),
        next_table: None,
    })
}

impl DatabaseConnection {
    pub(crate) async fn exact_scoped_relations(
        &self,
        connection: ConnectionIdentity,
        requested: &QualifiedName,
        scope: &CatalogScope,
    ) -> Result<(Vec<CatalogEntry>, bool), DatabaseError> {
        Ok(match self {
            DatabaseConnection::Sqlite(db) => (db.exact_relations(requested, scope).await?, false),
            DatabaseConnection::Postgres(db) => {
                (db.exact_relations(requested, scope).await?, false)
            }
            _ => {
                let page = self
                    .search_catalog(&CatalogSearchRequest {
                        connection,
                        session_id: 1,
                        generation: 1,
                        query: requested.object.clone(),
                        scope: scope.clone(),
                        object_scope: CatalogSearchObjectScope::RelationsOnly,
                        limit: MAX_CATALOG_SEARCH_RESULTS,
                    })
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
                            && (requested.schema.is_none()
                                || requested.schema.as_ref() == namespace)
                            && (requested.database.is_none()
                                || requested.database == qualified.database)
                    })
                    .take(5)
                    .map(|hit| hit.entry)
                    .collect::<Vec<_>>();
                (matches, page.truncated)
            }
        })
    }

    pub(crate) async fn relationship_page(
        &self,
        hit: &CatalogEntry,
        scope: &CatalogScope,
        request: LinkRequest,
    ) -> Result<LinkPage, DatabaseError> {
        if !in_scope(&hit.qualified_name, scope) {
            return Err(DatabaseError::configuration(
                "Relation outside the selected scope",
            ));
        }
        let mut page = match self {
            Self::Sqlite(db) => db.foreign_key_links(hit, scope, request).await?,
            Self::Postgres(db) => db.foreign_key_links(hit, scope, request).await?,
            Self::MySql(_) | Self::MariaDb(_) | Self::TiDb(_) | Self::SqlServer(_)
                if request.outgoing =>
            {
                outgoing_links(self, scope, hit, request).await?
            }
            _ => LinkPage {
                revision: String::new(),
                links: Vec::new(),
                next_table: None,
            },
        };
        page.links
            .retain(|link| in_scope(&link.from, scope) && in_scope(&link.to, scope));
        Ok(page)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lookup {
    pub id: uuid::Uuid,
    pub connection: ConnectionIdentity,
    pub scope: CatalogScope,
    pub name: QualifiedName,
    /// None requests exact target resolution only.
    pub page: Option<(CatalogId, LinkRequest)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LookupResult {
    Target(CatalogId),
    Page(LinkPage),
}

impl DatabaseConnection {
    pub(crate) async fn lookup_relationship(
        &self,
        lookup: &Lookup,
    ) -> Result<LookupResult, DatabaseError> {
        if !in_scope(&lookup.name, &lookup.scope) {
            return Err(DatabaseError::configuration(
                "Table is outside the selected scope",
            ));
        }
        let (matches, truncated) = self
            .exact_scoped_relations(lookup.connection, &lookup.name, &lookup.scope)
            .await?;
        let [hit] = matches.as_slice() else {
            return Err(DatabaseError::configuration(
                "No unique visible table with this exact name",
            ));
        };
        if truncated
            || hit.kind != CatalogKind::Table
            || hit.qualified_name != lookup.name
            || hit.id.profile_id() != lookup.connection.profile_id
        {
            return Err(DatabaseError::configuration(
                "Cannot verify the exact table in this scope",
            ));
        }
        if let Some((source, request)) = &lookup.page {
            if *source != hit.id {
                return Err(DatabaseError::configuration(
                    "Table changed. Refresh the source first",
                ));
            }
            Ok(LookupResult::Page(
                self.relationship_page(hit, &lookup.scope, *request).await?,
            ))
        } else {
            Ok(LookupResult::Target(hit.id.clone()))
        }
    }
}

impl DatabaseConnection {
    pub(crate) async fn preview_related(
        &self,
        request: &crate::model::relation::RelationRequest,
        filter: &crate::model::related_rows::RelatedFilter,
    ) -> Result<super::RelationPreview, DatabaseError> {
        let relation = &request.relation.object_id;
        let scope = &request.scope;
        let target = &filter.candidate.referenced_relation;
        // These two adapters use the qualified name as the first three
        // components of a table ID (PostgreSQL also includes the OID).
        let target_matches = match self {
            Self::Sqlite(_) | Self::Postgres(_) => matches!(
                relation.native_path.as_slice(), [database, schema, name, ..]
                    if Some(database) == target.database.as_ref()
                        && Some(schema) == target.schema.as_ref() && *name == target.object
            ),
            _ => true,
        };
        if request.connection != filter.connection
            || !target_matches
            || filter.kind != self.kind()
            || !in_scope(&filter.source, scope)
            || !in_scope(target, scope)
            || relation.profile_id() != request.connection.profile_id
            || relation.kind != CatalogKind::Table
        {
            return Err(DatabaseError::configuration(
                "Relationship target changed or is out of scope",
            ));
        }
        let options = filter.apply(&request.options);
        match self {
            Self::Sqlite(db) => {
                db.preview_bound(relation, scope, &options, request.page, &filter.values)
                    .await
            }
            Self::Postgres(db) => {
                db.preview_page(
                    relation,
                    scope,
                    &options,
                    request.page,
                    None,
                    &filter.values,
                )
                .await
            }
            _ => {
                self.preview_relation_with_scope(relation, scope, &options, request.page)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::value::CellValue,
        model::{
            pagination::{PageRequest, PageSize, TotalRows},
            related_rows::{Picker, RelatedFilter, Source},
            relation::{RelationKey, RelationRequest, RelationRequestKind},
        },
        profile::import_connection_url,
    };
    use uuid::Uuid;

    #[tokio::test]
    async fn related_rows_sqlite_self_reference_uses_parent_collation_and_affinity() {
        let profile = import_connection_url("sqlite::memory:", None)
            .unwrap()
            .profile;
        let db = DatabaseConnection::connect(&profile, None).await.unwrap();
        // The table name intentionally shadows the usual inner alias. Both
        // child columns use different comparison rules from the parent key.
        db.execute(
            r#"
            CREATE TABLE "__LAZYDB_PARENT"(
                "key no" TEXT, "key""name" TEXT, "parent no" INTEGER,
                "ref""name" TEXT COLLATE NOCASE,
                PRIMARY KEY("key no", "key""name"),
                FOREIGN KEY("parent no","ref""name") REFERENCES "__LAZYDB_PARENT"
            );
            INSERT INTO "__LAZYDB_PARENT" VALUES
                ('1','A',NULL,NULL),('1','a',NULL,NULL),('01','A',NULL,NULL),
                ('2','x',1,'A'),('3','y',1,'a');
        "#,
        )
        .await
        .unwrap();
        let connection = ConnectionIdentity {
            profile_id: profile.id,
            generation: 1,
        };
        let name = QualifiedName {
            database: Some(":memory:".into()),
            schema: Some("main".into()),
            object: "__LAZYDB_PARENT".into(),
        };
        let scope = &profile.catalog_scope;
        let (hits, _) = db
            .exact_scoped_relations(connection, &name, scope)
            .await
            .unwrap();
        let mut picker = Picker::new(
            Source {
                tab: Uuid::new_v4(),
                generation: 0,
                revision: 0,
                edit_revision: 0,
                catalog_epoch: None,
                request: 1,
                row: 0,
                column: 0,
                connection,
                active_connection: Some(connection),
                scope: scope.clone(),
                relation: hits[0].id.clone(),
                name,
            },
            true,
        );
        let req = picker.next.unwrap();
        let page = db.relationship_page(&hits[0], scope, req).await.unwrap();
        assert!(picker.append(req, page));
        let incoming = picker.choices.iter().find(|c| c.incoming).unwrap();
        for (key, expected) in [("1", 1), ("01", 0)] {
            let filter = RelatedFilter::build(
                &picker.source,
                incoming,
                &["key no".into(), "key\"name".into()],
                &["TEXT".into(), "TEXT".into()],
                &[CellValue::Text(key.into()), CellValue::Text("A".into())],
                DatabaseKind::Sqlite,
            )
            .unwrap();
            let request = RelationRequest {
                tab_id: Uuid::new_v4(),
                console_id: Uuid::new_v4(),
                tab_generation: 0,
                request_id: 1,
                connection,
                relation: RelationKey {
                    profile_id: connection.profile_id,
                    object_id: hits[0].id.clone(),
                },
                kind: RelationRequestKind::Preview,
                scope: scope.clone(),
                options: Default::default(),
                page: PageRequest::last(PageSize::Ten, 0),
            };
            let result = db.preview_related(&request, &filter).await.unwrap();
            assert_eq!(result.pagination.total, TotalRows::Exact(expected));
            let rows = &result.result.result_sets[0].rows;
            assert_eq!(rows.len(), expected as usize);
            if expected == 1 {
                assert_eq!(rows[0][0], CellValue::Text("2".into()));
            }
        }
        db.close().await;
    }

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL database with schema creation privileges"]
    async fn related_rows_postgres_cross_schema_bound_count_and_page() {
        let imported =
            import_connection_url(&std::env::var("LAZYDB_TEST_POSTGRES_URL").unwrap(), None)
                .unwrap();
        let db =
            DatabaseConnection::connect(&imported.profile, imported.transient_password.as_ref())
                .await
                .unwrap();
        let db_name = imported.profile.database.clone().unwrap();
        let connection = ConnectionIdentity {
            profile_id: imported.profile.id,
            generation: 1,
        };
        let scope = CatalogScope::for_profile(DatabaseKind::Postgres, &db_name, None);
        let a = format!("p2_fk_{}", Uuid::new_v4().simple());
        let b = format!("{a}_b");
        db.execute(&format!("CREATE SCHEMA {a}; CREATE SCHEMA {b};
            CREATE TABLE {a}.people(tenant int, code text, PRIMARY KEY(tenant,code));
            CREATE TABLE {a}.orders(id int);
            CREATE TABLE {b}.orders(id bigint, code text, tenant int, FOREIGN KEY (tenant,code) REFERENCES {a}.people);
            INSERT INTO {a}.people VALUES(7,'a;--b'),(9,'a;--b');
            INSERT INTO {b}.orders SELECT i,'a;--b',7 FROM generate_series(1,12) i;
            INSERT INTO {b}.orders VALUES(99,'a;--b',9);")).await.unwrap();
        let name = QualifiedName {
            database: Some(db_name),
            schema: Some(a.clone()),
            object: "people".into(),
        };
        let (hits, _) = db
            .exact_scoped_relations(connection, &name, &scope)
            .await
            .unwrap();
        let source = Source {
            tab: Uuid::new_v4(),
            generation: 0,
            revision: 0,
            edit_revision: 0,
            catalog_epoch: None,
            request: 1,
            row: 0,
            column: 0,
            connection,
            active_connection: Some(connection),
            scope: scope.clone(),
            relation: hits[0].id.clone(),
            name,
        };
        let mut picker = Picker::new(source, true);
        let req = picker.next.unwrap();
        let page = db.relationship_page(&hits[0], &scope, req).await.unwrap();
        assert!(picker.append(req, page));
        let candidate = &picker.choices[0].candidate;
        assert_eq!(candidate.referenced_relation.schema.as_ref(), Some(&b));
        let (targets, _) = db
            .exact_scoped_relations(connection, &candidate.referenced_relation, &scope)
            .await
            .unwrap();
        let filter = RelatedFilter::build(
            &picker.source,
            &picker.choices[0],
            &["code".into(), "tenant".into()],
            &["TEXT".into(), "INT4".into()],
            &[CellValue::Text("a;--b".into()), CellValue::Integer(7)],
            DatabaseKind::Postgres,
        )
        .unwrap();
        let request = RelationRequest {
            tab_id: Uuid::new_v4(),
            console_id: Uuid::new_v4(),
            tab_generation: 0,
            request_id: 1,
            connection,
            relation: RelationKey {
                profile_id: connection.profile_id,
                object_id: targets[0].id.clone(),
            },
            kind: RelationRequestKind::Preview,
            scope,
            options: Default::default(),
            page: PageRequest::last(PageSize::Ten, 0),
        };
        let page = db.preview_related(&request, &filter).await;
        db.execute(&format!(
            "DROP SCHEMA {b} CASCADE; DROP SCHEMA {a} CASCADE;"
        ))
        .await
        .unwrap();
        db.close().await;
        let page = page.unwrap();
        assert_eq!(page.pagination.total, TotalRows::Exact(12));
        assert_eq!(page.result.result_sets[0].rows.len(), 2);
        assert!(!page.sql.contains("a;--b"));
    }
}
