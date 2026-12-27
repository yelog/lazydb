use super::*;
use crate::commands::{CommandAvailability, CommandContext, CommandId};

const SELECT_CELL: &str = "Select a cell in Table Data or SQL Results";

impl App {
    pub(super) fn value_filter_availability(
        &self,
        id: CommandId,
        context: &CommandContext,
    ) -> Option<CommandAvailability> {
        (id == CommandId::FilterByCurrentValue).then(|| {
            match self.value_filter_cell(context.tab_id) {
                Ok(_) => CommandAvailability::Ready,
                Err(reason) => CommandAvailability::Disabled(reason),
            }
        })
    }

    fn value_filter_cell(
        &self,
        tab_id: Option<Uuid>,
    ) -> Result<(&DataQueryState, SqlDialect, &ColumnMeta, &CellValue), &'static str> {
        let tab = self.tabs.get(self.active_tab).ok_or(SELECT_CELL)?;
        if self.focus != Focus::Results || Some(tab.id()) != tab_id {
            return Err(SELECT_CELL);
        }
        let (query, dialect, grid, result) = match tab {
            WorkspaceTab::Relation(tab) if tab.view == RelationView::Data => {
                if !matches!(tab.query.capability, DataQueryCapability::Relation) {
                    return Err("This table does not support SQL filters");
                }
                if !matches!(tab.data, RelationLoad::Ready(_)) {
                    return Err("Load a table page before filtering");
                }
                if relation_page_blocked_by_edits(tab) {
                    return Err("Finish table edits and transactions before filtering");
                }
                let dialect = self
                    .profiles
                    .iter()
                    .find(|profile| profile.id == tab.descriptor.key.profile_id)
                    .and_then(|profile| SqlDialect::try_for_database_kind(profile.kind))
                    .ok_or("Select a table with a SQL connection")?;
                (&tab.query, dialect, &tab.grid, self.relation_result())
            }
            WorkspaceTab::Sql(tab) if tab.result_view == ResultView::Data => {
                if tab.query_running() || tab.has_result_changes() {
                    return Err("Finish the query and any pending edits before filtering");
                }
                let last = tab
                    .last_execution
                    .as_ref()
                    .filter(|last| {
                        last.result == ExecutionResult::Succeeded
                            && matches!(tab.query.capability, DataQueryCapability::Sql)
                            && tab.execution_target.as_ref() == Some(&last.draft.target)
                    })
                    .ok_or("Filtering requires one completed read-only SELECT query")?;
                (
                    &tab.query,
                    last.draft.dialect,
                    &tab.grid,
                    tab.displayed_result(),
                )
            }
            _ => return Err(SELECT_CELL),
        };
        let result = result.ok_or(SELECT_CELL)?;
        let column = result
            .columns
            .get(grid.selected_column)
            .ok_or(SELECT_CELL)?;
        // The grid keeps committed inserts, deletes and updates in its edit
        // session until refresh. The original snapshot can now point at a
        // different row, or contain the pre-commit value.
        let value = match tab.grid_edit() {
            Some(edit) => edit
                .rows
                .get(grid.selected_row)
                .and_then(|row| row.current.get(grid.selected_column)),
            None => result
                .rows
                .get(grid.selected_row)
                .and_then(|row| row.get(grid.selected_column)),
        }
        .ok_or(SELECT_CELL)?;
        if result.columns.iter().enumerate().any(|(i, other)| {
            i != grid.selected_column && other.name.eq_ignore_ascii_case(&column.name)
        }) {
            return Err("Use a unique column alias before filtering");
        }
        Ok((query, dialect, column, value))
    }

    pub(super) fn draft_current_value_filter(&mut self, tab_id: Uuid) -> Vec<Command> {
        // Recheck the origin at confirmation. Never put a cell value into an Omni item.
        let draft =
            self.value_filter_cell(Some(tab_id))
                .and_then(|(query, dialect, column, value)| {
                    sql::current_value_filter(query.where_input.value(), column, value, dialect)
                });
        match draft {
            Ok(predicate) => {
                if let Some(query) = self.active_data_query_mut() {
                    query.draft_value_filter(&predicate);
                }
            }
            Err(reason) => self.notify_warning("Filter by Current Value", reason),
        }
        Vec::new()
    }
}
