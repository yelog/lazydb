//! A transient view for the foreground console. Completed results stay in the
//! tab so cancellation and errors expose the last successful page unchanged.
use super::*;
use crate::db::query::{QueryStream, ResultSet};

pub(super) struct QueryPreview {
    key: (Uuid, u64, ConnectionIdentity),
    result: ResultSet,
    grid: DataGridState,
}

impl App {
    pub(crate) fn preview_query_key(&self) -> Option<(Uuid, u64, ConnectionIdentity)> {
        let tab = self.active_console_opt()?;
        if !tab.query_running()
            || tab.query_status == QueryStatus::CancelRequested
            || tab.result_view != ResultView::Data
            || tab.transaction_mode != TransactionMode::Auto
        {
            return None;
        }
        let (generation, draft) = if let Some(derived) = tab.derived.as_ref().filter(|d| d.running)
        {
            // A partial replacement has different filter/sort semantics from the
            // page whose count, selection and sort indicators are still visible.
            if derived.query != tab.query.submitted && tab.displayed_result_page().is_some() {
                return None;
            }
            (derived.generation, &derived.source.draft)
        } else {
            if tab.derived.is_some() {
                // The base is being reloaded to clear an applied filter.
                // Its partial rows cannot share the filtered grid's metadata.
                return None;
            }
            (tab.generation, &tab.last_execution.as_ref()?.draft)
        };
        if draft.statement_count != 1
            || draft.risks.as_slice() != [sql::SqlRisk::ReadOnly]
            || tab.execution_target.as_ref() != Some(&draft.target)
            || tab.execution_connection != Some(draft.connection)
            || !self.connection_identity_is_live(draft.connection)
        {
            return None;
        }
        Some((tab.id, generation, draft.connection))
    }

    pub(crate) fn update_query_preview(
        &mut self,
        key: (Uuid, u64, ConnectionIdentity),
        stream: &QueryStream,
    ) -> bool {
        if self.preview_query_key() != Some(key) {
            return false;
        }
        let changed = if let Some(preview) = &mut self.query_preview
            && preview.key == key
        {
            stream.read_into(&mut preview.result)
        } else {
            let mut result = ResultSet::default();
            if !stream.read_into(&mut result) {
                return false;
            }
            let mut grid = self.active_console().grid.clone();
            // The previous selection belongs to the completed page. Keep it
            // there for cancellation, never project it onto streamed rows.
            grid.selection_anchor = None;
            grid.clamp(result.rows.len(), result.columns.len());
            grid.ensure_row_visible(result.rows.len());
            self.query_preview = Some(Box::new(QueryPreview { key, result, grid }));
            true
        };
        if changed {
            self.sync_record_view_json_preview();
        }
        changed
    }

    pub(super) fn discard_stale_preview(&mut self) {
        if self.query_preview.is_some() && self.query_preview_result().is_none() {
            self.query_preview = None;
        }
    }

    fn active_query_preview(&self) -> Option<&QueryPreview> {
        self.query_preview
            .as_deref()
            .filter(|preview| self.preview_query_key() == Some(preview.key))
    }

    pub(crate) fn query_preview_result(&self) -> Option<&ResultSet> {
        self.active_query_preview().map(|preview| &preview.result)
    }

    pub(crate) fn active_sql_grid(&self) -> Option<&DataGridState> {
        self.active_query_preview()
            .map(|preview| &preview.grid)
            .or_else(|| self.active_console_opt().map(|tab| &tab.grid))
    }

    pub(super) fn preview_grid_mut(&mut self) -> Option<&mut DataGridState> {
        let key = self.preview_query_key()?;
        self.query_preview
            .as_deref_mut()
            .filter(|preview| preview.key == key)
            .map(|preview| &mut preview.grid)
    }

    /// The grid, selection, record view, and clipboard must agree about which
    /// row is on screen even while the old result is retained for recovery.
    pub(crate) fn active_sql_result(&self) -> Option<&ResultSet> {
        self.query_preview_result()
            .or_else(|| self.active_console_opt()?.displayed_result())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::tests::connected_query_app,
        db::query::{QueryOutcome, QueryStats},
        help::{HelpShortcutId, ShortcutContext, shortcut_capabilities, shortcuts},
    };
    use std::time::Duration;

    #[test]
    fn batch_results_survive_cancel_and_failure_until_replaced_by_success() {
        let (mut app, tab_id, generation) = connected_query_app("SELECT id FROM t");
        let connection = app.connection.active_identity().unwrap();
        let outcome = |names: &[&str]| QueryOutcome {
            result_sets: names
                .iter()
                .map(|name| ResultSet {
                    columns: vec![ColumnMeta {
                        name: (*name).into(),
                        type_name: "INT".into(),
                    }],
                    rows: vec![vec![CellValue::Integer(1)], vec![CellValue::Integer(2)]],
                    affected_rows: 0,
                })
                .collect(),
            stats: QueryStats::new(Duration::ZERO, Duration::ZERO, names.len() * 2),
        };
        let help_has = |app: &App, id| {
            shortcuts(ShortcutContext::SqlResultsData, shortcut_capabilities(app))
                .iter()
                .any(|row| row.id == id)
        };
        app.update(Action::QueryFinished {
            tab_id,
            generation,
            connection,
            outcome: outcome(&["first", "second"]),
        });
        assert!(help_has(&app, HelpShortcutId::ResultsNextSet));
        assert!(!help_has(&app, HelpShortcutId::ResultsPageSize));
        // Even a single parsed SELECT must not be rerun to sort a multi-set response.
        assert!(!matches!(
            app.active_console().query.capability,
            DataQueryCapability::Sql
        ));
        assert!(app.update(Action::CycleDataColumnSort(0)).is_empty());
        assert!(app.update(Action::MoveResultSet(-1)).is_empty());
        let second_grid = DataGridState {
            selected_row: 1,
            row_offset: 1,
            viewport_rows: 1,
            column_widths: vec![Some(24)],
            ..Default::default()
        };
        app.active_console_mut().grid = second_grid.clone();
        assert!(app.update(Action::MoveResultSet(1)).is_empty());
        assert_eq!(app.active_console().grid.selected_row, 0);
        assert!(app.active_console().grid.column_widths.is_empty());
        assert!(app.update(Action::MoveResultSet(1)).is_empty());
        assert_eq!(app.active_console().grid, second_grid);
        for cancel in [true, false] {
            app.update(Action::RunActiveSql);
            assert!(app.active_console().query_running());
            assert!(!help_has(&app, HelpShortcutId::ResultsNextSet));
            assert!(!help_has(&app, HelpShortcutId::ResultsPageSize));
            assert!(app.update(Action::MoveResultSet(1)).is_empty());
            let generation = app.active_console().generation;
            app.update(if cancel {
                Action::CancelActiveQuery
            } else {
                Action::QueryFailed {
                    tab_id,
                    generation,
                    connection,
                    message: "failed".into(),
                }
            });
            if cancel {
                assert_eq!(
                    app.active_console().query_status,
                    QueryStatus::CancelRequested
                );
                assert!(!help_has(&app, HelpShortcutId::ResultsNextSet));
                app.update(Action::QueryCancellationCompleted {
                    tab_id,
                    generation,
                    connection,
                    resolution: crate::model::workspace::QueryInterruption::OutcomeUnknown,
                    message: "Driver stopped waiting".into(),
                });
            }
            app.update(Action::SetResultView(ResultView::Data));
            assert!(help_has(&app, HelpShortcutId::ResultsNextSet));
            assert!(!help_has(&app, HelpShortcutId::ResultsPageSize));
            assert_eq!(app.active_console().grid, second_grid);
            assert_eq!(app.active_sql_result().unwrap().columns[0].name, "second");
        }
        app.update(Action::MoveResultSet(-1));
        app.update(Action::RunActiveSql);
        app.update(Action::QueryFinished {
            tab_id,
            generation: app.active_console().generation,
            connection,
            outcome: outcome(&["new first", "new second"]),
        });
        app.update(Action::MoveResultSet(1));
        assert_eq!(
            app.active_sql_result().unwrap().columns[0].name,
            "new second"
        );
        assert_eq!(app.active_console().grid, DataGridState::default());
        app.update(Action::RunActiveSql);
        app.update(Action::QueryFinished {
            tab_id,
            generation: app.active_console().generation,
            connection,
            outcome: outcome(&["replacement"]),
        });
        assert_eq!(app.active_console().grid.selected_row, 0);
        assert_eq!(
            app.active_sql_result().unwrap().columns[0].name,
            "replacement"
        );
        assert!(!help_has(&app, HelpShortcutId::ResultsNextSet));
        assert!(help_has(&app, HelpShortcutId::ResultsPageSize));
        // The pagination controls exposed again after a batch must actually
        // dispatch when selected in Help, just like their keyboard shortcuts.
        app.focus = Focus::Results;
        app.update(Action::ShowHelp);
        app.update(Action::HelpPaste("change data page size".into()));
        assert_eq!(
            app.help_selected_id(),
            Some(HelpShortcutId::ResultsPageSize)
        );
        app.update(Action::ExecuteHelpShortcut(HelpShortcutId::ResultsPageSize));
        assert!(matches!(
            app.overlay,
            Some(Overlay::PageSizeSelector {
                relation: false,
                ..
            })
        ));
    }
}
