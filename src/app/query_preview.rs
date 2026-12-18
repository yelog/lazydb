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
            || tab.result_view != ResultView::Data
            || tab.transaction_mode != TransactionMode::Auto
        {
            return None;
        }
        let (generation, draft) = if let Some(derived) = tab.derived.as_ref().filter(|d| d.running)
        {
            (derived.generation, &derived.source.draft)
        } else {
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
        self.query_preview_result().or_else(|| {
            self.active_console_opt()?
                .displayed_result_page()?
                .0
                .result_sets
                .last()
        })
    }
}
