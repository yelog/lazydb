//! Local edits to a completed PostgreSQL result. The projection and row order
//! belong to one immutable page. Only a base table's original keys locate writes.
use std::collections::BTreeMap;

use uuid::Uuid;

use super::{
    execution_target::ExecutionTarget,
    relation::RelationKey,
    relation_edit::{EditableRowId, EditableRowState, RelationEditSession, RelationGridMode},
    relation_review::{literal, quote_identifier, quote_qualified_parts},
};
use crate::{
    db::{
        catalog::CatalogKind,
        mutation::{
            InputValue, RelationMutation, RelationMutationRequest, RowLocator, UpdateCellMutation,
        },
        query::{QueryEditColumn, QueryEditMetadata, QueryEditTable, ResultSet},
        value::CellValue,
    },
    identity::ConnectionIdentity,
    profile::{CatalogScope, DatabaseKind},
};

type Position = (usize, usize);

#[derive(Clone, Debug, PartialEq)]
pub struct QueryResultEditSession {
    pub edit: RelationEditSession,
    metadata: QueryEditMetadata,
    /// The first occurrence of a physical field owns its aliases and repeated
    /// JOIN rows. Groups are built only for touched cells and survive undo.
    groups: BTreeMap<Position, Vec<Position>>,
}

struct Change<'a> {
    table: &'a QueryEditTable,
    row_id: EditableRowId,
    update: UpdateCellMutation,
    occurrences: usize,
}

const INVALID_RESULT: &str = "Result metadata has changed. Run the query again";
const INVALID_KEY: &str = "Editing requires all original primary key columns";

fn supported(value: &CellValue) -> bool {
    !matches!(
        value,
        CellValue::Unsupported { .. } | CellValue::MySqlGeometry { .. }
    ) && !matches!(value, CellValue::Float(number) if !number.is_finite())
}

impl QueryResultEditSession {
    pub fn new(result: &ResultSet, mut metadata: QueryEditMetadata) -> Self {
        if result.columns.len() != metadata.columns.len() {
            metadata.columns.clear();
        }
        Self {
            edit: RelationEditSession::from_rows(result.rows.clone()),
            metadata,
            groups: BTreeMap::new(),
        }
    }

    pub fn metadata(&self) -> &QueryEditMetadata {
        &self.metadata
    }

    pub fn editable_column_count(&self) -> usize {
        self.metadata
            .columns
            .iter()
            .flatten()
            .filter(|column| column.editable)
            .count()
    }

    fn binding(
        &self,
        row: usize,
        column: usize,
    ) -> Result<(QueryEditColumn, &QueryEditTable), String> {
        let binding =
            self.metadata.columns.get(column).copied().flatten().ok_or(
                "Read-only column. Select a base table column and its complete primary key",
            )?;
        let table = self
            .metadata
            .tables
            .get(binding.table)
            .ok_or(INVALID_RESULT)?;
        let metadata = &table.metadata;
        let name = &metadata
            .columns
            .get(binding.column)
            .ok_or(INVALID_RESULT)?
            .0;
        if metadata.primary_key.contains(name) {
            return Err("Primary key columns are read-only in query results".into());
        }
        if !binding.editable {
            return Err("This column is read-only in query results".into());
        }
        if table.relation.kind != CatalogKind::Table
            || table.relation.native_path.len() != 4
            || table.relation.native_path[2] != metadata.relation
        {
            return Err(INVALID_RESULT.into());
        }
        let original = &self.edit.rows.get(row).ok_or(INVALID_RESULT)?.original;
        if original.len() != self.metadata.columns.len()
            || !original.get(column).is_some_and(supported)
        {
            return Err("Unsupported result value".into());
        }
        if table.key_columns.is_empty() || table.key_columns.len() != metadata.primary_key.len() {
            return Err(INVALID_KEY.into());
        }
        for (&key, expected) in table.key_columns.iter().zip(&metadata.primary_key) {
            let source = self
                .metadata
                .columns
                .get(key)
                .copied()
                .flatten()
                .ok_or(INVALID_KEY)?;
            if source.table != binding.table
                || metadata
                    .columns
                    .get(source.column)
                    .is_none_or(|(name, _, _)| name != expected)
                || !original
                    .get(key)
                    .is_some_and(|value| !matches!(value, CellValue::Null) && supported(value))
            {
                return Err(INVALID_KEY.into());
            }
        }
        Ok((binding, table))
    }

    pub fn editable_cell(&self, row: usize, column: usize) -> Result<(), String> {
        self.binding(row, column).map(|_| ())
    }

    pub fn update_cell(&mut self, row: usize, column: usize, value: CellValue) -> bool {
        if !supported(&value) || self.edit.has_pending_work() {
            return false;
        }
        let Ok((binding, table)) = self.binding(row, column) else {
            return false;
        };
        if matches!(value, CellValue::Null) && !table.metadata.columns[binding.column].2 {
            return false;
        }
        let selected = &self.edit.rows[row];
        if selected.current.get(column) == Some(&value) {
            return true;
        }
        let aliases = self
            .metadata
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, source)| (*source == Some(binding)).then_some(i))
            .collect::<Vec<_>>();
        let mut positions = Vec::new();
        for (i, other) in self.edit.rows.iter().enumerate() {
            if table
                .key_columns
                .iter()
                .all(|&key| other.original.get(key) == selected.original.get(key))
            {
                for &j in &aliases {
                    if other.original.get(j) != selected.original.get(column)
                        || other.current.get(j) != selected.current.get(column)
                    {
                        return false;
                    }
                    positions.push((i, j));
                }
            }
        }
        if !self.edit.update_linked_cells(&positions, value) {
            return false;
        }
        self.groups.insert(positions[0], positions);
        true
    }

    pub fn undo(&mut self) -> bool {
        self.edit.mode == RelationGridMode::Browse && self.edit.undo()
    }

    pub fn redo(&mut self) -> bool {
        self.edit.mode == RelationGridMode::Browse && self.edit.redo()
    }

    fn changed_groups(&self) -> impl Iterator<Item = (&Position, &Vec<Position>)> {
        self.groups.iter().filter(|&(&(row, column), _)| {
            matches!(self.edit.rows.get(row).map(|record| &record.state),
                Some(EditableRowState::Updated { changed_columns }) if changed_columns.contains(&column))
        })
    }

    pub fn change_count(&self) -> usize {
        self.changed_groups().count()
    }

    /// Both the preview and the executor use this exact set of typed updates.
    fn changes(&self) -> Result<Vec<Change<'_>>, String> {
        let mut changes = Vec::new();
        let mut positions = 0;
        for (&(row, column), group) in self.changed_groups() {
            let (binding, table) = self.binding(row, column)?;
            let source = &self.edit.rows[row];
            let original = &source.original[column];
            let current = &source.current[column];
            if !supported(current)
                || group.iter().any(|&(i, j)| {
                    self.edit.rows.get(i).is_none_or(|candidate| {
                        candidate.original.get(j) != Some(original)
                            || candidate.current.get(j) != Some(current)
                    })
                })
            {
                return Err("Conflicting edits to a shared field. Run the query again".into());
            }
            let mut columns = Vec::new();
            let mut values = Vec::new();
            for &key in &table.key_columns {
                columns.push(self.metadata.columns[key].ok_or(INVALID_KEY)?.column);
                values.push(source.original[key].clone());
            }
            positions += group.len();
            changes.push(Change {
                table,
                row_id: source.id,
                update: UpdateCellMutation {
                    row: RowLocator { columns, values },
                    column: binding.column,
                    original: original.clone(),
                    value: if matches!(current, CellValue::Null) {
                        InputValue::Null
                    } else {
                        InputValue::Value(current.clone())
                    },
                },
                occurrences: group.len(),
            });
        }
        // A relation-only action must never silently save a partial draft.
        for row in &self.edit.rows {
            match &row.state {
                EditableRowState::Clean => (),
                EditableRowState::Updated { changed_columns } => {
                    positions = positions
                        .checked_sub(changed_columns.len())
                        .ok_or(INVALID_RESULT)?
                }
                _ => return Err(INVALID_RESULT.into()),
            }
        }
        if positions != 0 {
            return Err(INVALID_RESULT.into());
        }
        Ok(changes)
    }

    pub fn requests(
        &self,
        tab_id: Uuid,
        tab_generation: u64,
        edit_generation: u64,
        connection: ConnectionIdentity,
        target: &ExecutionTarget,
        scope: &CatalogScope,
    ) -> Result<Vec<RelationMutationRequest>, String> {
        self.changes()?
            .into_iter()
            .map(|change| {
                let relation = &change.table.relation;
                let [database, schema, _, _] = relation.native_path.as_slice() else {
                    return Err(INVALID_RESULT.into());
                };
                if connection.profile_id != target.profile_id
                    || connection.profile_id != relation.profile_id()
                    || database != &target.database
                    || !scope.allows_schema(database, schema)
                {
                    return Err(
                        "The original table is outside the current connection or catalog scope"
                            .into(),
                    );
                }
                Ok(RelationMutationRequest {
                    tab_id,
                    tab_generation,
                    edit_generation,
                    row_id: change.row_id,
                    connection,
                    target: target.clone(),
                    relation: relation.clone(),
                    relation_key: RelationKey {
                        profile_id: connection.profile_id,
                        object_id: relation.clone(),
                    },
                    scope: scope.clone(),
                    metadata: change.table.metadata.clone(),
                    operation: RelationMutation::UpdateCell(change.update),
                })
            })
            .collect()
    }

    pub(crate) fn review_summary(&self) -> Result<Vec<String>, String> {
        // Count the physical updates after coalescing aliases and JOIN rows.
        let changes = self.changes()?;
        let mut tables = std::collections::BTreeMap::new();
        for change in &changes {
            let [_, schema, name, _] = change.table.relation.native_path.as_slice() else {
                return Err(INVALID_RESULT.into());
            };
            let key = change.table.metadata.primary_key.join(", ");
            *tables
                .entry(format!("{schema}.{name} (key: {key})"))
                .or_insert(0usize) += 1;
        }
        Ok(tables
            .into_iter()
            .map(|(table, count)| format!("{count} updates · {table}"))
            .collect())
    }

    pub fn review_sql(&self) -> Result<String, String> {
        let kind = Some(DatabaseKind::Postgres);
        let mut statements = Vec::new();
        for change in self.changes()? {
            let [_, schema, name, _] = change.table.relation.native_path.as_slice() else {
                return Err(INVALID_RESULT.into());
            };
            let table = quote_qualified_parts(&[schema, name], kind);
            let field =
                |index: usize| quote_identifier(&change.table.metadata.columns[index].0, kind);
            let update = change.update;
            let column = field(update.column);
            let value = match update.value {
                InputValue::Null => "NULL".to_owned(),
                InputValue::Value(value) => literal(&value),
                InputValue::Default => return Err(INVALID_RESULT.into()),
            };
            // The PostgreSQL backend compares JSON and JSONB using the exact
            // returned text, preserving e.g. duplicate keys in a JSON document.
            let native = &change.table.metadata.columns[update.column].1;
            let (assignment, comparison) = match native.to_ascii_lowercase().as_str() {
                "json" => ("::text::json", "::text"),
                "jsonb" => ("::text::jsonb", "::text"),
                _ => ("", ""),
            };
            let predicate = update
                .row
                .columns
                .iter()
                .zip(&update.row.values)
                .map(|(&key, value)| format!("{} = {}", field(key), literal(value)))
                .collect::<Vec<_>>()
                .join(" AND ");
            if change.occurrences > 1 {
                statements.push(format!(
                    "-- Shared field shown in {} result cells",
                    change.occurrences
                ));
            }
            let original = literal(&update.original);
            statements.push(format!(
                "UPDATE {table} SET {column} = {value}{assignment} WHERE {predicate} \
                 AND {column}{comparison} IS NOT DISTINCT FROM {original}{comparison};"
            ));
        }
        Ok(statements.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{catalog::CatalogId, mutation::MetadataFingerprint, query::ColumnMeta};
    use CellValue::{Boolean, Integer, Null, Text};

    fn fixture() -> QueryResultEditSession {
        let table =
            |name: &str, oid: &str, columns: &[&str], keys: &[&str], key_columns| QueryEditTable {
                relation: CatalogId::new(
                    Uuid::nil(),
                    CatalogKind::Table,
                    ["db", "tools", name, oid],
                ),
                metadata: MetadataFingerprint {
                    relation: name.to_owned(),
                    columns: columns
                        .iter()
                        .map(|name| (name.to_string(), "text".into(), true))
                        .collect(),
                    primary_key: keys.iter().map(|name| name.to_string()).collect(),
                },
                key_columns,
            };
        let col = |table, column, editable| {
            Some(QueryEditColumn {
                table,
                column,
                editable,
            })
        };
        let metadata = QueryEditMetadata {
            tables: vec![
                table("jobs", "11", &["id", "name"], &["id"], vec![0]),
                table(
                    "config",
                    "12",
                    &["sql", "tenant", "id", "extra"],
                    &["tenant", "id"],
                    vec![4, 3],
                ),
            ],
            columns: vec![
                col(0, 0, false),
                col(1, 0, true),
                col(1, 0, true),
                col(1, 2, false),
                col(1, 1, false),
                col(0, 1, true),
                None,
            ],
        };
        let row = |job, tenant| {
            vec![
                Integer(job),
                Text("old".into()),
                Text("old".into()),
                Integer(1),
                Integer(tenant),
                Text("label".into()),
                Boolean(true),
            ]
        };
        let result = ResultSet {
            columns: [
                "job_id",
                "s",
                "s_again",
                "config_id",
                "scope",
                "label",
                "exists",
            ]
            .map(|name| ColumnMeta {
                name: name.to_owned(),
                type_name: "text".into(),
            })
            .into(),
            rows: vec![row(15, 10), row(16, 10), row(17, 11)],
            affected_rows: 0,
        };
        QueryResultEditSession::new(&result, metadata)
    }

    fn requests(
        session: &QueryResultEditSession,
        schema: &str,
    ) -> Result<Vec<RelationMutationRequest>, String> {
        let connection = ConnectionIdentity {
            profile_id: Uuid::nil(),
            generation: 4,
        };
        let target = ExecutionTarget {
            profile_id: connection.profile_id,
            database: "db".into(),
            schema: Some(schema.to_owned()),
        };
        let scope = CatalogScope::for_profile(DatabaseKind::Postgres, "db", Some(schema));
        session.requests(Uuid::nil(), 5, 6, connection, &target, &scope)
    }

    #[test]
    fn joined_rows_and_aliases_share_a_single_edit_and_history_step() {
        let mut session = fixture();
        assert!(session.update_cell(1, 2, Text("changed".into())));
        assert!(session.update_cell(0, 1, Text("changed".into())));
        assert_eq!(session.edit.undo_depth, 1);
        assert_eq!(session.change_count(), 1);
        for row in &session.edit.rows[..2] {
            for col in [1, 2] {
                assert!(std::ptr::eq(
                    &row.current[col],
                    &session.edit.rows[0].current[1]
                ));
                assert_eq!(row.current[col], Text("changed".into()));
            }
        }
        assert_eq!(session.edit.rows[2].current[1], Text("old".into()));
        assert!(session.update_cell(1, 5, Null));
        assert!(session.update_cell(0, 1, Text("old".into())));
        assert_eq!(session.change_count(), 1);
        assert!(session.undo());
        assert_eq!(session.change_count(), 2);
        assert_eq!(requests(&session, "tools").unwrap().len(), 2);
        assert!(session.undo());
        assert!(session.undo());
        assert!(!session.edit.has_dirty_rows());
        assert!(session.redo());
        assert!(session.redo());
        assert_eq!(requests(&session, "tools").unwrap().len(), 2);
        assert!(session.redo());
        assert_eq!(session.change_count(), 1);
        assert_eq!(session.edit.rows[1].current[2], Text("old".into()));
        assert_eq!(session.edit.rows[1].current[5], Null);
    }

    #[test]
    fn review_and_requests_target_real_columns_and_ordered_original_keys() {
        let mut session = fixture();
        assert!(session.update_cell(1, 2, Text("O'Brien".into())));
        assert!(session.update_cell(1, 5, Null));
        let review = session.review_sql().unwrap();
        assert_eq!(review.matches("UPDATE ").count(), 2);
        assert!(review.contains("Shared field shown in 4 result cells"));
        assert!(review.contains(r#"UPDATE "tools"."config" SET "sql" = 'O''Brien' WHERE "tenant" = 10 AND "id" = 1 AND "sql" IS NOT DISTINCT FROM 'old'"#));
        assert!(review.contains(r#"UPDATE "tools"."jobs" SET "name" = NULL WHERE "id" = 16"#));
        let requests = requests(&session, "tools").unwrap();
        assert_eq!(requests.len(), 2);
        let RelationMutation::UpdateCell(change) = &requests[0].operation else {
            panic!()
        };
        assert_eq!(requests[0].relation, session.metadata.tables[1].relation);
        assert_eq!(change.column, 0);
        assert_eq!(change.row.columns, [1, 2]);
        assert_eq!(change.row.values, [Integer(10), Integer(1)]);
        assert_eq!(change.original, Text("old".into()));
        assert_eq!(change.value, InputValue::Value(Text("O'Brien".into())));
        let RelationMutation::UpdateCell(change) = &requests[1].operation else {
            panic!()
        };
        assert_eq!(change.value, InputValue::Null);
        assert_eq!(change.row.values, [Integer(16)]);
    }

    #[test]
    fn review_compares_json_as_text_like_the_write_backend() {
        let mut session = fixture();
        session.metadata.tables[0].metadata.columns[1].1 = "jsonb".into();
        session.edit.rows[0].current = vec![
            Integer(15),
            Null,
            Null,
            Integer(1),
            Integer(10),
            Text("{}".into()),
            Boolean(true),
        ]
        .into();
        session.edit.rows[0].original = session.edit.rows[0].current.clone();
        assert!(session.update_cell(0, 5, Text("[]".into())));
        let sql = session.review_sql().unwrap();
        assert!(sql.contains(r#""name" = '[]'::text::jsonb"#));
        assert!(sql.contains(r#""name"::text IS NOT DISTINCT FROM '{}'::text"#));
    }

    #[test]
    fn invalid_keys_computed_columns_and_out_of_scope_writes_are_refused() {
        let mut session = fixture();
        session.metadata.tables[0].metadata.columns[1].2 = false;
        assert!(!session.update_cell(0, 5, Null));
        for col in [0, 3, 4, 6, 7] {
            assert!(session.editable_cell(0, col).is_err());
            assert!(!session.update_cell(0, col, Null));
        }
        assert!(session.update_cell(0, 1, Null));
        assert!(requests(&session, "other").is_err());
        session.metadata.tables[1].key_columns = vec![4, 0];
        assert!(requests(&session, "tools").is_err());
        session.metadata.tables[1].key_columns = vec![4];
        assert!(session.editable_cell(0, 1).is_err());
        assert!(session.editable_cell(0, 5).is_ok());
        let mut session = fixture();
        session.edit.rows[0].original = vec![Null, Null, Null, Null, Null, Null, Null].into();
        assert!(session.editable_cell(0, 1).is_err());
        assert!(session.editable_cell(0, 5).is_err());
    }

    #[test]
    fn conflicting_shared_values_and_unmapped_edits_cannot_be_saved() {
        let mut session = fixture();
        assert!(session.update_cell(0, 2, Text("one".into())));
        session.edit.rows[1].update_cell(2, Text("two".into()));
        assert!(session.review_sql().is_err());
        assert!(requests(&session, "tools").is_err());
        session.edit.discard_changes();
        session.edit.update_cell(0, 6, Null);
        assert!(requests(&session, "tools").is_err());
    }
}
