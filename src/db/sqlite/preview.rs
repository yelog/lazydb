//! Keep at most one forward continuation per single-connection SQLite pool.
//! Any other request can be answered independently with LIMIT/OFFSET.

use sqlx::SqliteConnection;

use crate::{
    db::{RelationPreview, catalog::CatalogId, value::CellValue},
    model::pagination::PageRequest,
};

#[derive(Debug, PartialEq)]
pub(super) struct KeyOrder {
    column: String,
    descending: bool,
    // External commits, local writes, and DDL invalidate a saved boundary.
    version: (i64, i64, i64),
}

#[derive(Debug)]
pub(super) struct Cursor {
    relation: CatalogId,
    order: KeyOrder,
    next: PageRequest,
    key: i64,
}

impl KeyOrder {
    /// Accept only an explicit sort on a rowid alias. In particular, composite
    /// keys and INTEGER PRIMARY KEY DESC backed by a separate index are excluded.
    pub(super) async fn resolve(
        connection: &mut SqliteConnection,
        table: &str,
        order_by: &str,
    ) -> Option<Self> {
        let (column, external, local, schema): (String, i64, i64, i64) = sqlx::query_as(
            "SELECT c.name, (SELECT data_version FROM pragma_data_version), total_changes(),
                    (SELECT schema_version FROM pragma_schema_version)
             FROM pragma_table_xinfo(?1, 'main') AS c
             WHERE c.pk = 1 AND upper(c.type) = 'INTEGER'
             AND EXISTS (SELECT 1 FROM pragma_table_list
                         WHERE schema = 'main' AND name = ?1 AND type = 'table' AND wr = 0)
             AND NOT EXISTS (SELECT 1 FROM pragma_index_list(?1, 'main') WHERE origin = 'pk')",
        )
        .bind(table)
        .fetch_optional(connection)
        .await
        .ok()??;
        let quoted = format!("\"{}\"", column.replace('"', "\"\""));
        let mut order = order_by.trim();
        let descending = order.ends_with(" DESC");
        if let Some(name) = order
            .strip_suffix(" ASC")
            .or_else(|| order.strip_suffix(" DESC"))
        {
            order = name.trim_end();
        }
        if order != quoted
            && !(order == column
                && column.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && column
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_'))
        {
            return None;
        }
        Some(Self {
            column,
            descending,
            version: (external, local, schema),
        })
    }

    pub(super) fn continuation(
        self,
        relation: &CatalogId,
        preview: &RelationPreview,
    ) -> Option<Cursor> {
        let next = preview.pagination.next_request()?;
        let set = preview.result.result_sets.first()?;
        let position = set
            .columns
            .iter()
            .position(|column| column.name == self.column)?;
        let CellValue::Integer(key) = set.rows.last()?.get(position)? else {
            return None;
        };
        Some(Cursor {
            relation: relation.clone(),
            order: self,
            next,
            key: *key,
        })
    }
}

impl Cursor {
    pub(super) fn boundary(
        &self,
        relation: &CatalogId,
        page: PageRequest,
        order: &KeyOrder,
    ) -> Option<(String, i64)> {
        if self.next != page || &self.relation != relation || &self.order != order {
            return None;
        }
        let op = if order.descending { "<" } else { ">" };
        let column = order.column.replace('"', "\"\"");
        Some((format!(" WHERE \"{column}\" {op} ?1"), self.key))
    }
}
