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
    keys: Vec<(String, Key)>,
    order_by: String,
    descending: bool,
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

/// Match the entire escaped identifier before splitting on a comma. Quoted
/// identifiers may themselves contain commas, quotes, and direction keywords.
fn column_tail<'a>(kind: DatabaseKind, order: &'a str, column: &str) -> Option<&'a str> {
    let tail = match kind {
        DatabaseKind::Postgres if order.starts_with('"') => {
            order.strip_prefix(&postgres::quote_identifier(column))?
        }
        DatabaseKind::MySql if order.starts_with('`') => {
            order.strip_prefix(&mysql::quote_identifier(column))?
        }
        _ => {
            let tail = order.strip_prefix(column)?;
            // Bare CURRENT_USER, NULL, etc. can be expressions even with a
            // same-named column. ID is a plain identifier in both dialects.
            if !column.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                || !column
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
                || (column != "id"
                    && sqlparser::keywords::ALL_KEYWORDS
                        .binary_search(&column.to_ascii_uppercase().as_str())
                        .is_ok())
            {
                return None;
            }
            tail
        }
    };
    (tail.is_empty()
        || tail.starts_with(',')
        || tail.starts_with(|ch: char| ch.is_ascii_whitespace()))
    .then_some(tail)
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
    let result = previous.result.result_sets.first()?;
    if result.rows.len() != previous.pagination.visible_rows {
        return None;
    }
    let last = result.rows.last()?;
    let mut keys = Vec::new();
    let mut descending = false;
    let mut order = order_by.trim_ascii();
    loop {
        let (index, column, tail) =
            result
                .columns
                .iter()
                .enumerate()
                .find_map(|(index, column)| {
                    let tail = column_tail(kind, order, &column.name)?;
                    Some((index, &column.name, tail))
                })?;
        let (direction, rest) = match tail.split_once(',') {
            Some((direction, rest)) => (direction.trim_ascii(), Some(rest.trim_ascii_start())),
            None => (tail.trim_ascii(), None),
        };
        let desc = direction.eq_ignore_ascii_case("DESC");
        if !(direction.is_empty() || desc || direction.eq_ignore_ascii_case("ASC"))
            || (!keys.is_empty() && descending != desc)
            || keys.iter().any(|(name, _)| name == column)
        {
            return None;
        }
        descending = desc;
        let value = match last.get(index)? {
            CellValue::Integer(n) => Key::Signed(*n),
            CellValue::Unsigned(n) if kind == DatabaseKind::MySql => Key::Unsigned(*n),
            _ => return None,
        };
        keys.push((column.clone(), value));
        let Some(rest) = rest else {
            break;
        };
        order = rest;
    }
    let suffix = format!(" ORDER BY {order_by} LIMIT {}", page.size.lookahead_limit());
    let source = previous
        .sql
        .strip_suffix(&format!(" OFFSET {}", previous.pagination.offset))
        .unwrap_or(&previous.sql)
        .strip_suffix(&suffix)?;
    Some(Boundary {
        keys,
        order_by: order_by.to_owned(),
        descending,
        page,
        source: source.to_owned(),
    })
}

impl Boundary {
    /// The source is either the initial projection or the same projection
    /// continued from an earlier key. Never re-use arbitrary filter SQL.
    fn append_predicate(&self, sql: &mut String, predicate: &str) -> Option<()> {
        let tail = self.source.strip_prefix(sql.as_str())?;
        if !tail.is_empty() && tail != predicate {
            return None;
        }
        sql.push_str(predicate);
        Some(())
    }

    pub(super) fn apply_postgres(&self, sql: &mut String, primary: &[String]) -> Option<Vec<i64>> {
        if primary.is_empty() || !self.keys.iter().map(|(name, _)| name).eq(primary) {
            return None;
        }
        let mut values = Vec::with_capacity(primary.len());
        let mut columns = Vec::with_capacity(primary.len());
        let mut params = Vec::with_capacity(primary.len());
        for (column, value) in &self.keys {
            let Key::Signed(value) = value else {
                return None;
            };
            values.push(*value);
            columns.push(postgres::quote_identifier(column));
            params.push(format!("${}::bigint", values.len()));
        }
        let op = if self.descending { "<" } else { ">" };
        let predicate = if primary.len() == 1 {
            format!(" WHERE {} {op} {}", columns[0], params[0])
        } else {
            format!(
                " WHERE ({}) {op} ({})",
                columns.join(", "),
                params.join(", ")
            )
        };
        self.append_predicate(sql, &predicate)?;
        Some(values)
    }

    pub(super) fn apply_mysql(
        &self,
        sql: &mut String,
        primary: &[(String, bool)],
    ) -> Option<Vec<Key>> {
        if primary.is_empty() || self.keys.len() != primary.len() {
            return None;
        }
        // MySQL can scan an entire index for a tuple inequality. Expand the
        // comparison as a range with equality prefixes, binding each repeated
        // value separately and preserving its signedness.
        let op = if self.descending { "<" } else { ">" };
        let mut predicate = String::from(" WHERE ");
        let mut values = Vec::with_capacity(primary.len() * 2);
        for (index, ((name, value), (column, unsigned))) in
            self.keys.iter().zip(primary).enumerate()
        {
            if name != column || matches!(value, Key::Unsigned(_)) != *unsigned {
                return None;
            }
            let column = mysql::quote_identifier(column);
            predicate.push_str(&format!("{column} {op} ?"));
            values.push(*value);
            if index + 1 < primary.len() {
                predicate.push_str(&format!(" OR ({column} = ? AND ("));
                values.push(*value);
            }
        }
        predicate.push_str(&"))".repeat(primary.len() - 1));
        self.append_predicate(sql, &predicate)?;
        Some(values)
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
                        .preview_page(relation, scope, options, page, Some(boundary), &[])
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
