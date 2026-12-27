//! Session-local relationship navigation. The picker holds only catalog metadata.
//! Values are read from the live row when the user confirms a relationship.
use super::workspace::ForeignKeySelectorOption;
use crate::{
    db::{
        catalog::{CatalogId, LinkPage, LinkRequest, QualifiedName},
        relationships::Lookup,
        value::CellValue,
    },
    identity::ConnectionIdentity,
    profile::{CatalogScope, DatabaseKind},
    sql::{self, SqlDialect},
};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Source {
    pub tab: Uuid,
    pub generation: u64,
    pub revision: u64,
    pub edit_revision: u64,
    pub catalog_epoch: Option<u64>,
    pub request: u64,
    pub row: usize,
    pub column: usize,
    pub connection: ConnectionIdentity,
    pub active_connection: Option<ConnectionIdentity>,
    pub scope: CatalogScope,
    pub relation: CatalogId,
    pub name: QualifiedName,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Choice {
    pub incoming: bool,
    pub candidate: ForeignKeySelectorOption,
    pub disabled: Option<String>,
}

impl Choice {
    pub(crate) fn outgoing(candidate: ForeignKeySelectorOption) -> Self {
        Self {
            incoming: false,
            candidate,
            disabled: None,
        }
    }

    pub fn label(&self) -> String {
        let candidate = &self.candidate;
        let name = &candidate.referenced_relation;
        let target = name
            .database
            .iter()
            .chain(&name.schema)
            .chain(std::iter::once(&name.object))
            .cloned()
            .collect::<Vec<_>>()
            .join(".");
        let arrow = if self.incoming { "←" } else { "→" };
        format!(
            "{arrow} {target} · {}  ({}) → ({})",
            candidate.constraint_name,
            candidate.source_columns.join(", "),
            candidate.referenced_columns.join(", ")
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Picker {
    pub source: Source,
    pub pending: Option<Lookup>,
    pub resolving: Option<Choice>,
    pub choices: Vec<Choice>,
    pub shown: Vec<usize>,
    pub selected: usize,
    pub query: String,
    pub searching: bool,
    pub next: Option<LinkRequest>,
    pub revision: Option<String>,
    pub error: Option<String>,
}

impl Picker {
    pub fn new(source: Source, incoming: bool) -> Self {
        Self {
            source,
            pending: None,
            resolving: None,
            choices: Vec::new(),
            shown: Vec::new(),
            selected: 0,
            query: String::new(),
            searching: false,
            next: Some(LinkRequest {
                incoming,
                outgoing: true,
                edge_offset: 0,
                table_offset: 0,
                limit: 64,
            }),
            revision: None,
            error: None,
        }
    }

    pub fn len_with_more(&self) -> usize {
        self.shown.len() + usize::from(self.next.is_some() && self.pending.is_none())
    }

    pub fn search(&mut self) {
        let query = self.query.to_lowercase();
        self.shown = self
            .choices
            .iter()
            .enumerate()
            .filter(|(_, item)| query.is_empty() || item.label().to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect();
        self.selected = 0;
    }

    pub fn load(&mut self) -> Lookup {
        let lookup = Lookup {
            id: Uuid::new_v4(),
            connection: self.source.connection,
            scope: self.source.scope.clone(),
            name: self
                .resolving
                .as_ref()
                .map(|choice| &choice.candidate.referenced_relation)
                .unwrap_or(&self.source.name)
                .clone(),
            page: if self.resolving.is_some() {
                None
            } else {
                self.next.map(|page| (self.source.relation.clone(), page))
            },
        };
        self.pending = Some(lookup.clone());
        self.error = None;
        lookup
    }

    /// A version change invalidates all accumulated edges, including empty slices.
    pub fn append(&mut self, request: LinkRequest, page: LinkPage) -> bool {
        if self
            .revision
            .as_ref()
            .is_some_and(|revision| *revision != page.revision)
        {
            *self = Self::new(self.source.clone(), request.incoming);
            return false;
        }
        self.revision = Some(page.revision);
        self.next = if page.links.len() > request.limit {
            request
                .edge_offset
                .checked_add(request.limit as u32)
                .map(|edge_offset| LinkRequest {
                    edge_offset,
                    ..request
                })
        } else {
            page.next_table.map(|table_offset| LinkRequest {
                table_offset,
                edge_offset: 0,
                ..request
            })
        };
        for link in page.links.into_iter().take(request.limit) {
            if !crate::db::relationships::in_scope(&link.from, &self.source.scope)
                || !crate::db::relationships::in_scope(&link.to, &self.source.scope)
            {
                continue;
            }
            let (from, to): (Vec<_>, Vec<_>) =
                link.column_pairs.unwrap_or_default().into_iter().unzip();
            for (incoming, target, left, right) in [
                (false, &link.to, &from, &to),
                (true, &link.from, &to, &from),
            ] {
                if !(if incoming {
                    request.incoming && link.to == self.source.name
                } else {
                    request.outgoing && link.from == self.source.name
                }) {
                    continue;
                }
                self.choices.push(Choice {
                    incoming,
                    disabled: None,
                    candidate: ForeignKeySelectorOption {
                        constraint_name: link.constraint.clone(),
                        source_columns: left.clone(),
                        referenced_relation: target.clone(),
                        referenced_columns: right.clone(),
                    },
                });
            }
        }
        self.choices.sort_by(|a, b| {
            let (left, right) = (&a.candidate, &b.candidate);
            let (x, y) = (&left.referenced_relation, &right.referenced_relation);
            a.incoming
                .cmp(&b.incoming)
                .then_with(|| x.database.cmp(&y.database))
                .then_with(|| x.schema.cmp(&y.schema))
                .then_with(|| x.object.cmp(&y.object))
                .then_with(|| left.constraint_name.cmp(&right.constraint_name))
                .then_with(|| {
                    left.source_columns
                        .iter()
                        .zip(&left.referenced_columns)
                        .cmp(right.source_columns.iter().zip(&right.referenced_columns))
                })
        });
        self.search();
        true
    }
}

#[derive(Clone, PartialEq)]
pub struct RelatedFilter {
    pub source: QualifiedName,
    pub(crate) incoming: bool,
    pub(crate) connection: ConnectionIdentity,
    pub candidate: ForeignKeySelectorOption,
    pub(crate) values: Vec<CellValue>,
    pub(crate) kind: DatabaseKind,
    predicate: String,
}

impl std::fmt::Debug for RelatedFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelatedFilter")
            .field("source", &self.source)
            .field("candidate", &self.candidate)
            .finish_non_exhaustive()
    }
}

impl RelatedFilter {
    pub(crate) fn build(
        source: &Source,
        choice: &Choice,
        columns: &[String],
        types: &[String],
        row: &[CellValue],
        kind: DatabaseKind,
    ) -> Result<Self, String> {
        let candidate = &choice.candidate;
        let left = &candidate.source_columns;
        let right = &candidate.referenced_columns;
        if left.is_empty()
            || left.len() != right.len()
            || columns.len() != row.len()
            || types.len() != columns.len()
            || [left, right].iter().any(|cols| {
                cols.iter()
                    .enumerate()
                    .any(|(i, c)| c.is_empty() || cols[..i].contains(c))
            })
        {
            return Err("Missing or ambiguous foreign key column pairs".into());
        }
        let mut values = Vec::new();
        let mut terms = Vec::new();
        let dialect = if kind == DatabaseKind::MariaDb {
            SqlDialect::MySql
        } else {
            SqlDialect::for_database_kind(kind)
        };
        for (i, (src, dst)) in left.iter().zip(right).enumerate() {
            let mut hits = columns.iter().enumerate().filter(|(_, name)| {
                *name == src || (kind == DatabaseKind::Sqlite && name.eq_ignore_ascii_case(src))
            });
            let Some((index, _)) = hits.next() else {
                return Err(format!("Source column {src} is missing"));
            };
            if hits.next().is_some() {
                return Err(format!("Source column {src} is ambiguous"));
            }
            let value = &row[index];
            match value {
                CellValue::Null => return Err("NULL key in this row".into()),
                CellValue::Unsupported { .. } | CellValue::MySqlGeometry { .. } => {
                    return Err("Key cannot be bound losslessly".into());
                }
                CellValue::Float(n) if !n.is_finite() => return Err("Non-finite key".into()),
                CellValue::Unsigned(n)
                    if *n > i64::MAX as u64
                        && crate::db::relationships::supports_incoming(kind) =>
                {
                    return Err("Unsigned key out of range".into());
                }
                _ => {}
            }
            let column = sql::quote_identifier(dst, dialect);
            match kind {
                DatabaseKind::Sqlite if !choice.incoming => {
                    // Qualify to prevent SQLite from treating a dropped column as a quoted string.
                    let table =
                        sql::quote_identifier(&candidate.referenced_relation.object, dialect);
                    terms.push(format!("{table}.{column} = ?"));
                }
                DatabaseKind::Postgres => {
                    // The explicit cast fixes the prepared wire type even when the FK columns
                    // have different integer widths. Cast only the argument, never the column.
                    let cast = match value {
                        CellValue::Integer(_) | CellValue::Unsigned(_) => "bigint",
                        CellValue::Boolean(_) => "boolean",
                        CellValue::Float(_) => "double precision",
                        CellValue::Date(_) => "date",
                        CellValue::Time(_) => "time",
                        CellValue::DateTime(_) => "timestamp",
                        CellValue::Timestamp(_) => "timestamptz",
                        CellValue::Bytes(_) if types[index].eq_ignore_ascii_case("bytea") => {
                            "bytea"
                        }
                        CellValue::Text(_) => match types[index].to_ascii_uppercase().as_str() {
                            "TEXT" | "VARCHAR" | "NAME" => "text",
                            "UUID" => "text::uuid",
                            "NUMERIC" => "text::numeric",
                            _ => return Err("Unsupported PostgreSQL key type".into()),
                        },
                        _ => return Err("Unsupported PostgreSQL key type".into()),
                    };
                    terms.push(format!("{column} = ${}::{cast}", i + 1));
                }
                _ => {}
            }
            values.push(value.clone());
        }
        let predicate = if kind == DatabaseKind::Sqlite && choice.incoming {
            sqlite_incoming_predicate(&source.name, candidate)?
        } else if terms.is_empty() {
            // Other drivers retain the existing outbound literal path and its validation.
            if values
                .iter()
                .any(|value| matches!(value, CellValue::Text(s) if s.contains('\\')))
            {
                return Err("Cannot safely quote this key on this driver".into());
            }
            let text = sql::relation_filter_for_values(right, &values, dialect)
                .map_err(|e| e.to_string())?
                .ok_or("NULL key")?;
            sql::validate_relation_preview_options(&text, "", dialect)
                .map_err(|e| e.to_string())?;
            text
        } else {
            terms.join(" AND ")
        };
        Ok(Self {
            source: source.name.clone(),
            incoming: choice.incoming,
            connection: source.connection,
            candidate: candidate.clone(),
            values,
            kind,
            predicate,
        })
    }

    pub(crate) fn apply(
        &self,
        options: &super::relation::RelationPreviewOptions,
    ) -> super::relation::RelationPreviewOptions {
        let mut options = options.clone();
        options.where_clause = Some(match &options.where_clause {
            Some(user) => format!("({}) AND ({user})", self.predicate),
            None => self.predicate.clone(),
        });
        options
    }
}

/// SQLite compares an FK using the parent key's collation and affinity.
/// Keep the parent column on the left and strip the child column's declared
/// affinity with unary +. In particular, child NOCASE must not merge two
/// distinct BINARY parent keys, nor should a numeric child coerce a text key.
fn sqlite_incoming_predicate(
    parent: &QualifiedName,
    candidate: &ForeignKeySelectorOption,
) -> Result<String, String> {
    let child = &candidate.referenced_relation;
    let schema = parent.schema.as_deref().ok_or("Missing SQLite schema")?;
    if child.schema != parent.schema || child.database != parent.database {
        return Err("SQLite foreign keys cannot cross schemas".into());
    }
    let quote = |s: &str| sql::quote_identifier(s, SqlDialect::Sqlite);
    // A case-insensitive alias collision would hide the outer row on self-links.
    let alias = if child.object.eq_ignore_ascii_case("__lazydb_parent") {
        "__lazydb_parent_1"
    } else {
        "__lazydb_parent"
    };
    let table = quote(&child.object);
    let terms = candidate
        .source_columns
        .iter()
        .zip(&candidate.referenced_columns)
        .map(|(key, fk)| {
            let column = format!("{alias}.{}", quote(key));
            format!("{column} = ? AND {column} = +{table}.{}", quote(fk))
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    Ok(format!(
        "EXISTS (SELECT 1 FROM {}.{} AS {alias} WHERE {terms})",
        quote(schema),
        quote(&parent.object)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::catalog::{CatalogKind, ForeignKeyLink};

    fn source() -> Source {
        let profile_id = Uuid::new_v4();
        Source {
            tab: Uuid::new_v4(),
            generation: 0,
            revision: 0,
            edit_revision: 0,
            catalog_epoch: None,
            request: 1,
            row: 0,
            column: 0,
            active_connection: None,
            connection: ConnectionIdentity {
                profile_id,
                generation: 1,
            },
            scope: CatalogScope::for_profile(DatabaseKind::Sqlite, "db", Some("main")),
            relation: CatalogId::new(profile_id, CatalogKind::Table, ["db", "main", "people"]),
            name: QualifiedName {
                database: Some("db".into()),
                schema: Some("main".into()),
                object: "people".into(),
            },
        }
    }

    #[test]
    fn related_rows_keep_empty_batches_advance_edges_and_restart_on_catalog_changes() {
        let mut picker = Picker::new(source(), true);
        let request = picker.next.unwrap();
        let page = |rev: &str, links, next_table| LinkPage {
            revision: rev.into(),
            links,
            next_table,
        };
        assert!(picker.append(request, page("1", vec![], Some(128))));
        assert_eq!(picker.len_with_more(), 1);
        let next = picker.next.unwrap();
        assert_eq!(next.table_offset, 128);
        let link = |name: &str, schema: &str| ForeignKeyLink {
            constraint: name.into(),
            from: QualifiedName {
                database: Some("db".into()),
                schema: Some(schema.into()),
                object: "orders".into(),
            },
            to: source().name,
            column_pairs: Some(vec![("customer".into(), "id".into())]),
        };
        assert!(picker.append(
            LinkRequest { limit: 2, ..next },
            page(
                "1",
                vec![
                    link("payer", "main"),
                    link("customer", "main"),
                    link("ignored", "main")
                ],
                Some(256)
            )
        ));
        assert_eq!(picker.choices[0].candidate.constraint_name, "customer");
        assert_eq!(picker.choices[1].candidate.constraint_name, "payer");
        let next = picker.next.unwrap();
        assert_eq!((next.table_offset, next.edge_offset), (128, 2));
        assert!(picker.append(next, page("1", vec![link("hidden", "other")], Some(256))));
        assert_eq!(picker.choices.len(), 2);
        picker.query = "payer".into();
        picker.search();
        assert_eq!(picker.shown, [1]);
        assert!(!picker.append(picker.next.unwrap(), page("2", vec![], None)));
        assert_eq!(picker.next, Some(request));
        assert!(picker.choices.is_empty());
    }

    #[test]
    fn related_rows_reject_null_missing_duplicate_and_nonfinite_values() {
        let source = source();
        let candidate = ForeignKeySelectorOption {
            constraint_name: "fk".into(),
            source_columns: vec!["id".into()],
            referenced_columns: vec!["parent".into()],
            referenced_relation: source.name.clone(),
        };
        let build = |names: &[&str], value: CellValue| {
            RelatedFilter::build(
                &source,
                &Choice::outgoing(candidate.clone()),
                &names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &vec!["INTEGER".into(); names.len()],
                &vec![value; names.len()],
                DatabaseKind::Sqlite,
            )
        };
        assert!(
            build(&["id"], CellValue::Null)
                .unwrap_err()
                .contains("NULL")
        );
        assert!(build(&["id", "id"], CellValue::Integer(0)).is_err());
        assert!(build(&["other"], CellValue::Integer(0)).is_err());
        assert!(build(&["id"], CellValue::Float(f64::NAN)).is_err());
        let filter = build(&["id"], CellValue::Integer(i64::MAX)).unwrap();
        assert_eq!(filter.values, [CellValue::Integer(i64::MAX)]);
        assert!(!format!("{filter:?}").contains(&i64::MAX.to_string()));
    }
}
