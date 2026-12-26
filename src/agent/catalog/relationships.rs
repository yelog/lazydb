use super::*;
use crate::db::catalog::{ForeignKeyLink, LinkPage, LinkRequest};
use rmcp::schemars;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(
    Clone, Copy, Debug, Default, Deserialize, Serialize, clap::ValueEnum, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RelationshipDirection {
    #[default]
    Both,
    Outgoing,
    Incoming,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct RelationshipCoverage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incoming: Option<Coverage>,
}

#[derive(Debug, Serialize)]
pub struct RelationshipResult {
    pub target: AgentTarget,
    pub object: Value,
    pub direction: RelationshipDirection,
    pub coverage: RelationshipCoverage,
    pub relationships: Vec<Value>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

fn bad_cursor() -> AgentError {
    AgentError {
        code: AgentErrorCode::InvalidArgument,
        message: "Invalid or stale relationship cursor. Restart without a cursor.".to_owned(),
    }
}

fn offsets(cursor: Option<&str>) -> Result<(u32, u32), AgentError> {
    let Some(cursor) = cursor else {
        return Ok((0, 0));
    };
    let mut parts = cursor.split('.');
    let mut number = || {
        parts
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or_else(bad_cursor)
    };
    let offsets = (number()?, number()?);
    if parts.next().is_none_or(|v| v.len() != 64) || parts.next().is_some() {
        return Err(bad_cursor());
    }
    Ok(offsets)
}

// A cursor is an advisory continuation, never authorization. Every request
// resolves the target again and applies the current catalog scope on both ends.
fn cursor_for(binding: &[u8], table: u32, edge: u32) -> String {
    let mut hash = Sha256::new();
    hash.update(binding);
    hash.update(table.to_be_bytes());
    hash.update(edge.to_be_bytes());
    format!("{table}.{edge}.{:x}", hash.finalize())
}

fn in_scope(name: &QualifiedName, profile: &ConnectionProfile) -> bool {
    let (Some(db), Some(schema)) = (&name.database, &name.schema) else {
        return false;
    };
    profile.catalog_scope.allows_schema(db, schema)
}

async fn outgoing_links(
    connection: &DatabaseConnection,
    profile: &ConnectionProfile,
    hit: &CatalogEntry,
    request: LinkRequest,
) -> Result<LinkPage, AgentError> {
    let mut query = children_request(hit, profile);
    let mut links = Vec::new();
    loop {
        let children = connection
            .load_catalog_page(&query)
            .await
            .map_err(database_error)?;
        for entry in children.entries {
            if let CatalogMetadata::Constraint(ConstraintMetadata::ForeignKey {
                columns,
                referenced_relation,
                referenced_columns,
            }) = entry.metadata
                && in_scope(&referenced_relation, profile)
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

fn too_large() -> AgentError {
    AgentError {
        code: AgentErrorCode::ResultTooLarge,
        message: "The relationship result cannot fit a complete entry and continuation within the response limit.".into(),
    }
}

pub(in crate::agent) struct Lookup<'a> {
    pub name: &'a str,
    pub direction: RelationshipDirection,
    pub limit: usize,
    pub cursor: Option<&'a str>,
}

pub(in crate::agent) async fn relationships(
    connection: &DatabaseConnection,
    profile: &ConnectionProfile,
    mut target: AgentTarget,
    lookup: Lookup<'_>,
    max_bytes: usize,
) -> Result<RelationshipResult, AgentError> {
    let Lookup {
        name,
        direction,
        limit,
        cursor,
    } = lookup;
    if !(1..=100).contains(&limit) {
        return Err(AgentError {
            code: AgentErrorCode::InvalidArgument,
            message: "Relationship limit must be between 1 and 100.".into(),
        });
    }
    let (table_offset, edge_offset) = offsets(cursor)?;
    let hit = exact_relation(connection, profile, name).await?;
    target.schema = hit.qualified_name.schema.clone();
    if !in_scope(&hit.qualified_name, profile) {
        return Err(AgentError {
            code: AgentErrorCode::ObjectNotFound,
            message: "Relation is outside the selected scope.".into(),
        });
    }
    let request = LinkRequest {
        incoming: !matches!(direction, RelationshipDirection::Outgoing),
        outgoing: !matches!(direction, RelationshipDirection::Incoming),
        table_offset,
        edge_offset,
        limit,
    };
    let supports_incoming = matches!(
        connection,
        DatabaseConnection::Postgres(_) | DatabaseConnection::Sqlite(_)
    );
    let coverage = RelationshipCoverage {
        outgoing: request
            .outgoing
            .then(|| MetadataStatus::for_driver(profile.kind).foreign_keys),
        incoming: request.incoming.then_some(if supports_incoming {
            Coverage::Complete
        } else {
            Coverage::Unsupported
        }),
    };
    let page = match connection {
        DatabaseConnection::Sqlite(db) => db
            .foreign_key_links(&hit, &profile.catalog_scope, request)
            .await
            .map_err(database_error)?,
        DatabaseConnection::Postgres(db) => db
            .foreign_key_links(&hit, &profile.catalog_scope, request)
            .await
            .map_err(database_error)?,
        _ if coverage.outgoing == Some(Coverage::Complete) => {
            outgoing_links(connection, profile, &hit, request).await?
        }
        _ => LinkPage {
            revision: String::new(),
            links: Vec::new(),
            next_table: None,
        },
    };
    let binding = serde_json::to_vec(&(
        &target,
        &hit.id,
        &profile.catalog_scope,
        direction,
        &page.revision,
    ))
    .expect("catalog cursor");
    if let Some(cursor) = cursor
        && cursor != cursor_for(&binding, table_offset, edge_offset)
    {
        return Err(bad_cursor());
    }
    let count = page.links.len();
    let mut result = RelationshipResult {
        target,
        object: object_info(&hit, profile),
        direction,
        coverage,
        relationships: Vec::new(),
        truncated: false,
        next_cursor: None,
    };
    for link in page.links.into_iter().take(limit) {
        result.relationships.push(json!({
            "constraint": link.constraint,
            "from": relation_path(&link.from, profile.kind),
            "to": relation_path(&link.to, profile.kind),
            "column_pairs": link.column_pairs,
        }));
    }
    // Charge for the exact envelope too, including a cursor if reducing
    // the batch requires one. A composite FK is always returned atomically.
    let mut used = result
        .relationships
        .iter()
        .map(|v| v.to_string().len())
        .sum::<usize>()
        + result.relationships.len().saturating_sub(1);
    loop {
        let len = result.relationships.len();
        if len == 0 && count != 0 {
            return Err(too_large());
        }
        result.next_cursor = if len < count {
            Some(cursor_for(
                &binding,
                table_offset,
                edge_offset.checked_add(len as u32).ok_or_else(bad_cursor)?,
            ))
        } else {
            page.next_table
                .map(|offset| cursor_for(&binding, offset, 0))
        };
        result.truncated = result.next_cursor.is_some();
        result.coverage = coverage;
        for (endpoint, status) in [
            ("from", &mut result.coverage.outgoing),
            ("to", &mut result.coverage.incoming),
        ] {
            if *status == Some(Coverage::Complete)
                && (result.truncated
                    || result.relationships.iter().any(|edge| {
                        edge["column_pairs"].is_null()
                            && edge[endpoint] == result.object["qualified_path"]
                    }))
            {
                *status = Some(Coverage::Partial);
            }
        }
        let links = std::mem::take(&mut result.relationships);
        let envelope = serde_json::to_vec(&result)
            .expect("relationship envelope")
            .len();
        result.relationships = links;
        if envelope + used <= max_bytes {
            return Ok(result);
        }
        let last = result.relationships.pop().ok_or_else(too_large)?;
        used -= last.to_string().len() + usize::from(len > 1);
    }
}
