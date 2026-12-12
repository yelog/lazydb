//! A forward boundary travels with a single "Next" request. No state is
//! shared by tabs or held on a pooled database connection between requests.

use std::fmt;

use super::{
    DatabaseConnection, DatabaseError, RelationPreview,
    catalog::{CatalogId, CatalogKind},
    mysql, postgres,
    value::CellValue,
};
use crate::{
    model::{pagination::PageRequest, relation::RelationPreviewOptions},
    profile::{CatalogScope, DatabaseKind},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Key {
    Signed(i64),
    Unsigned(u64),
}

#[derive(Clone, PartialEq, Eq)]
pub struct Boundary {
    column: String,
    order_by: String,
    descending: bool,
    key: Key,
    page: PageRequest,
    // Match the adapter's projection and table again before using this key.
    source: String,
}

impl fmt::Debug for Boundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Boundary")
            .field("page", &self.page)
            .finish_non_exhaustive()
    }
}

fn simple_column(kind: DatabaseKind, order: &str, column: &str) -> bool {
    if order == column
        && column.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && column
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        // Bare CURRENT_USER, NULL, etc. can be expressions even with a
        // same-named column. ID is a plain identifier in both dialects.
        return column == "id"
            || sqlparser::keywords::ALL_KEYWORDS
                .binary_search(&column.to_ascii_uppercase().as_str())
                .is_err();
    }
    match kind {
        DatabaseKind::Postgres => order == postgres::quote_identifier(column),
        DatabaseKind::MySql => order == mysql::quote_identifier(column),
        _ => false,
    }
}

pub(crate) fn next_boundary(
    kind: DatabaseKind,
    options: &RelationPreviewOptions,
    previous: &RelationPreview,
    page: PageRequest,
) -> Option<Boundary> {
    if !matches!(kind, DatabaseKind::Postgres | DatabaseKind::MySql)
        || options.where_clause.is_some()
        || previous.pagination.next_request() != Some(page)
    {
        return None;
    }
    let order_by = options.order_by_clause.as_deref()?;
    let order = order_by.trim();
    let (identifier, descending) = match order.rsplit_once(char::is_whitespace) {
        Some((name, suffix)) if suffix.eq_ignore_ascii_case("desc") => (name.trim_end(), true),
        Some((name, suffix)) if suffix.eq_ignore_ascii_case("asc") => (name.trim_end(), false),
        _ => (order, false),
    };
    let result = previous.result.result_sets.first()?;
    if result.rows.len() != previous.pagination.visible_rows {
        return None;
    }
    let (index, column) = result
        .columns
        .iter()
        .enumerate()
        .find(|(_, column)| simple_column(kind, identifier, &column.name))?;
    let key = match result.rows.last()?.get(index)? {
        CellValue::Integer(n) => Key::Signed(*n),
        CellValue::Unsigned(n) if kind == DatabaseKind::MySql => Key::Unsigned(*n),
        _ => return None,
    };
    let suffix = format!(" ORDER BY {order_by} LIMIT {}", page.size.lookahead_limit());
    let source = previous
        .sql
        .strip_suffix(&format!(" OFFSET {}", previous.pagination.offset))
        .unwrap_or(&previous.sql)
        .strip_suffix(&suffix)?;
    Some(Boundary {
        column: column.name.clone(),
        order_by: order_by.to_owned(),
        descending,
        key,
        page,
        source: source.to_owned(),
    })
}

impl Boundary {
    /// The source is either the initial projection or the same projection
    /// continued from an earlier key. Never re-use arbitrary filter SQL.
    pub(super) fn apply(
        &self,
        sql: &mut String,
        primary: Option<&str>,
        kind: DatabaseKind,
    ) -> Option<Key> {
        let primary = primary.filter(|name| *name == self.column)?;
        let op = if self.descending { "<" } else { ">" };
        let predicate = match kind {
            DatabaseKind::Postgres => format!(
                " WHERE {} {op} $1::bigint",
                postgres::quote_identifier(primary)
            ),
            DatabaseKind::MySql => format!(" WHERE {} {op} ?", mysql::quote_identifier(primary)),
            _ => return None,
        };
        let tail = self.source.strip_prefix(sql.as_str())?;
        if !tail.is_empty() && tail != predicate {
            return None;
        }
        sql.push_str(&predicate);
        Some(self.key)
    }
}

impl DatabaseConnection {
    pub(crate) async fn preview_relation_with_boundary(
        &self,
        relation: &CatalogId,
        scope: &CatalogScope,
        options: &RelationPreviewOptions,
        page: PageRequest,
        boundary: Option<&Boundary>,
    ) -> Result<RelationPreview, DatabaseError> {
        if let Some(boundary) = boundary
            && relation.kind == CatalogKind::Table
            && boundary.page == page
            && options.where_clause.is_none()
            && options.order_by_clause.as_ref() == Some(&boundary.order_by)
        {
            match self {
                Self::Postgres(adapter) => {
                    return adapter
                        .preview_page(relation, scope, options, page, Some(boundary))
                        .await;
                }
                Self::MySql(adapter) => {
                    return adapter
                        .preview_page(relation, scope, options, page, Some(boundary))
                        .await;
                }
                _ => {}
            }
        }
        self.preview_relation_with_scope(relation, scope, options, page)
            .await
    }
}

#[cfg(test)]
mod tests;
