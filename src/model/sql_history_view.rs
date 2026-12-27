use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::{
    sql_history::{ExecutionHistory, HistoryLanguage},
    text_input::TextInput,
    workspace::Focus,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HistoryRowKind {
    Single,
    Group {
        count: usize,
        expanded: bool,
        mixed_outcomes: bool,
    },
    Detail,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct HistoryRow {
    pub index: usize,
    pub kind: HistoryRowKind,
}

/// Which part of the SQL History overlay currently owns keyboard input.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqlHistoryMode {
    #[default]
    Browse,
    Search,
    Sql,
}

/// Loading identity for a history request.
///
/// The overlay instance is intentionally part of the identity. A response
/// from a closed overlay must not be allowed to update a newly opened one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqlHistoryRequest {
    pub overlay_id: Uuid,
    pub generation: u64,
    pub cursor: Option<crate::persistence::sql_history::HistoryCursor>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqlHistoryState {
    pub overlay_id: Uuid,
    pub origin_focus: Option<Focus>,
    /// Capture the target before moving focus to F7. No live session is required.
    pub origin_profile: Option<Uuid>,
    pub profile_filter: Option<Uuid>,
    pub cleanup_pending: bool,
    // Only the cleanup confirmation needs this plan. Keep it out of every
    // workspace overlay's inline storage.
    pub cleanup: Option<Box<crate::persistence::sql_history::CleanupPreview>>,
    pub mode: SqlHistoryMode,
    pub selected_execution: Option<Uuid>,
    /// A group and its newest statement share an execution id.
    pub selected_detail: bool,
    pub expanded_operations: HashSet<Uuid>,
    pub list_offset: usize,
    pub search: TextInput,
    pub status_filter: Option<crate::model::sql_history::HistoryExecutionStatus>,
    pub transaction_filter: Option<crate::model::sql_history::HistoryTransactionOutcome>,
    pub database_filter: Option<String>,
    pub query_generation: u64,
    pub items: Vec<ExecutionHistory>,
    pub loading: bool,
    pub next_cursor: Option<crate::persistence::sql_history::HistoryCursor>,
    pub in_flight: Option<SqlHistoryRequest>,
    pub error: Option<String>,
    pub editor_session_id: Uuid,
    pub loaded_execution_id: Option<Uuid>,
    pub sql_offset: usize,
    pub mongo_detail_text: Option<String>,
}

impl Default for SqlHistoryState {
    fn default() -> Self {
        Self::new()
    }
}

impl SqlHistoryState {
    pub fn new() -> Self {
        Self {
            overlay_id: Uuid::new_v4(),
            origin_focus: None,
            origin_profile: None,
            profile_filter: None,
            cleanup_pending: false,
            cleanup: None,
            mode: SqlHistoryMode::Browse,
            selected_execution: None,
            selected_detail: false,
            expanded_operations: HashSet::new(),
            list_offset: 0,
            search: TextInput::default(),
            status_filter: None,
            transaction_filter: None,
            database_filter: None,
            query_generation: 0,
            items: Vec::new(),
            loading: false,
            next_cursor: None,
            in_flight: None,
            error: None,
            editor_session_id: Uuid::new_v4(),
            loaded_execution_id: None,
            sql_offset: 0,
            mongo_detail_text: None,
        }
    }

    pub(crate) fn scope_target(&self) -> Option<Uuid> {
        self.profile_filter
            .or(self.origin_profile)
            .or_else(|| self.selected_item()?.profile_id)
    }

    pub(crate) fn has_filters(&self) -> bool {
        self.profile_filter.is_some()
            || self.database_filter.is_some()
            || self.status_filter.is_some()
            || self.transaction_filter.is_some()
            || !self.search.value().is_empty()
    }

    pub fn selected_item(&self) -> Option<&ExecutionHistory> {
        // A failed next page retains the earlier rows, but only the error is visible.
        if self.error.is_some() {
            return None;
        }
        let id = self.selected_execution?;
        self.items.iter().find(|item| item.execution_id == id)
    }

    /// Keep the store's cursor and ordering intact. Only loaded, matching SQL
    /// executions with a common operation and an explicit source can be folded.
    pub(crate) fn rows(&self) -> Vec<HistoryRow> {
        let mut groups: HashMap<Uuid, Vec<usize>> = HashMap::new();
        let group_id = |item: &ExecutionHistory| {
            (!item.operation_id.is_nil()
                && !item.metadata_only
                && item.language == HistoryLanguage::Sql
                && item
                    .source_sql
                    .as_deref()
                    .is_some_and(|sql| !sql.trim().is_empty()))
            .then_some(item.operation_id)
        };
        for (index, item) in self.items.iter().enumerate() {
            if let Some(id) = group_id(item) {
                groups.entry(id).or_default().push(index);
            }
        }
        groups.retain(|_, members| {
            let first = &self.items[members[0]];
            members.len() > 1
                && members[1..].iter().all(|&index| {
                    let item = &self.items[index];
                    item.profile_id == first.profile_id
                        && item.database == first.database
                        && item.schema == first.schema
                        && item.transaction_id == first.transaction_id
                        && item.source_sql == first.source_sql
                })
        });
        let mut rows = Vec::with_capacity(self.items.len());
        for (index, item) in self.items.iter().enumerate() {
            let Some(members) = group_id(item).and_then(|id| groups.get(&id)) else {
                rows.push(HistoryRow {
                    index,
                    kind: HistoryRowKind::Single,
                });
                continue;
            };
            if index != members[0] {
                continue;
            }
            // A last-page request runs COUNT before the page. The store breaks
            // timestamp ties by UUID, which does not encode execution order.
            let reordered;
            let members = match members.as_slice() {
                &[first, second]
                    if item.requested_at == self.items[second].requested_at
                        && item.is_count_step()
                        && self.items[second].is_page_step() =>
                {
                    reordered = [second, first];
                    &reordered[..]
                }
                members => members,
            };
            let index = members[0];
            let item = &self.items[index];
            let expanded = self.expanded_operations.contains(&item.operation_id);
            rows.push(HistoryRow {
                index,
                kind: HistoryRowKind::Group {
                    count: members.len(),
                    expanded,
                    mixed_outcomes: members[1..].iter().any(|&member| {
                        let step = &self.items[member];
                        step.status != item.status || step.certainty != item.certainty
                    }),
                },
            });
            if expanded {
                rows.extend(members.iter().map(|&index| HistoryRow {
                    index,
                    kind: HistoryRowKind::Detail,
                }));
            }
        }
        rows
    }

    pub fn visible_ids(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.rows()
            .into_iter()
            .map(|row| self.items[row.index].execution_id)
    }

    pub(crate) fn is_selected(&self, row: HistoryRow) -> bool {
        self.selected_execution == Some(self.items[row.index].execution_id)
            && self.selected_detail == (row.kind == HistoryRowKind::Detail)
    }

    pub fn select_index(&mut self, index: usize) -> bool {
        let Some(&row) = self.rows().get(index) else {
            return false;
        };
        self.select_row(row);
        true
    }

    fn select_row(&mut self, row: HistoryRow) {
        if !self.is_selected(row) {
            self.selected_execution = Some(self.items[row.index].execution_id);
            self.selected_detail = row.kind == HistoryRowKind::Detail;
            self.sql_offset = 0;
            self.loaded_execution_id = None;
            self.mongo_detail_text = None;
        }
    }

    pub(crate) fn toggle_group(&mut self, index: Option<usize>) {
        if self.error.is_some() || self.mode != SqlHistoryMode::Browse {
            return;
        }
        let rows = self.rows();
        let Some(row) = index.map_or_else(
            || rows.iter().find(|&&row| self.is_selected(row)),
            |index| rows.get(index),
        ) else {
            return;
        };
        if row.kind == HistoryRowKind::Single {
            return;
        }
        let operation = self.items[row.index].operation_id;
        let Some(&header) = rows.iter().find(|row| {
            matches!(row.kind, HistoryRowKind::Group { .. })
                && self.items[row.index].operation_id == operation
        }) else {
            return;
        };
        if !self.expanded_operations.remove(&operation) {
            self.expanded_operations.insert(operation);
        }
        self.select_row(header);
    }

    pub fn move_selection(&mut self, delta: isize) -> bool {
        let rows = self.rows();
        if rows.is_empty() {
            self.selected_execution = None;
            self.selected_detail = false;
            return false;
        }
        let current = rows
            .iter()
            .position(|&row| self.is_selected(row))
            .unwrap_or(0);
        let next = if delta == isize::MIN {
            0
        } else if delta == isize::MAX {
            rows.len() - 1
        } else {
            (current as isize + delta).rem_euclid(rows.len() as isize) as usize
        };
        self.select_row(rows[next]);
        true
    }

    pub fn reconcile_selection(&mut self) {
        let rows = self.rows();
        if rows.iter().any(|&row| self.is_selected(row)) {
            return;
        }
        // Appending the page step can turn a selected COUNT into a hidden member.
        if let Some(selected) = self.selected_item()
            && let Some(&header) = rows.iter().find(|row| {
                matches!(row.kind, HistoryRowKind::Group { .. })
                    && self.items[row.index].operation_id == selected.operation_id
            })
        {
            self.select_row(header);
            return;
        }
        self.selected_execution = rows.first().map(|row| self.items[row.index].execution_id);
        self.selected_detail = false;
        self.list_offset = 0;
        self.sql_offset = 0;
        self.loaded_execution_id = None;
        self.mongo_detail_text = None;
    }

    pub fn begin_query(&mut self) -> u64 {
        self.query_generation = self.query_generation.saturating_add(1);
        self.loading = true;
        self.error = None;
        self.next_cursor = None;
        self.in_flight = None;
        self.items.clear();
        self.selected_execution = None;
        self.selected_detail = false;
        self.expanded_operations.clear();
        self.list_offset = 0;
        self.sql_offset = 0;
        self.loaded_execution_id = None;
        self.mongo_detail_text = None;
        self.query_generation
    }

    pub fn request(
        &mut self,
        cursor: Option<crate::persistence::sql_history::HistoryCursor>,
    ) -> SqlHistoryRequest {
        let request = SqlHistoryRequest {
            overlay_id: self.overlay_id,
            generation: self.query_generation,
            cursor,
        };
        self.loading = true;
        self.in_flight = Some(request.clone());
        request
    }

    pub fn accepts(&self, request: &SqlHistoryRequest) -> bool {
        self.overlay_id == request.overlay_id
            && self.query_generation == request.generation
            && self.in_flight.as_ref() == Some(request)
    }

    pub fn complete(
        &mut self,
        request: &SqlHistoryRequest,
        items: Vec<ExecutionHistory>,
        next_cursor: Option<crate::persistence::sql_history::HistoryCursor>,
    ) -> bool {
        if !self.accepts(request) {
            return false;
        }
        let append = request.cursor.is_some();
        if append {
            for item in items {
                if !self
                    .items
                    .iter()
                    .any(|existing| existing.execution_id == item.execution_id)
                {
                    self.items.push(item);
                }
            }
        } else {
            self.items = items;
        }
        self.next_cursor = next_cursor;
        self.loading = false;
        self.error = None;
        self.in_flight = None;
        self.reconcile_selection();
        true
    }

    pub fn fail(&mut self, request: &SqlHistoryRequest, message: impl Into<String>) -> bool {
        if !self.accepts(request) {
            return false;
        }
        self.loading = false;
        self.in_flight = None;
        self.error = Some(message.into());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sql_history::{
        HistoryExecutionStatus, HistoryResultCertainty, HistoryTransactionOutcome,
    };

    fn item(id: Uuid, sql: &str) -> ExecutionHistory {
        ExecutionHistory {
            metadata_only: false,
            execution_id: id,
            operation_id: Uuid::new_v4(),
            transaction_id: None,
            sql: sql.into(),
            source_sql: None,
            error_category: None,
            status: HistoryExecutionStatus::Succeeded,
            certainty: HistoryResultCertainty::Confirmed,
            transaction_outcome: HistoryTransactionOutcome::AutoCommitted,
            affected_rows: None,
            returned_rows: None,
            requested_at: 0,
            elapsed_millis: None,
            profile_id: None,
            database: None,
            schema: None,
            language: crate::model::sql_history::HistoryLanguage::Sql,
            mongo_command: None,
        }
    }

    #[test]
    fn selection_is_reconciled_and_detail_offset_resets() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let mut state = SqlHistoryState::new();
        state.items = vec![item(first, "select 1"), item(second, "select 2")];

        assert!(state.select_index(1));
        state.sql_offset = 7;
        assert!(state.move_selection(-1));
        assert_eq!(state.selected_execution, Some(first));
        assert_eq!(state.sql_offset, 0);
        state.items.clear();
        state.reconcile_selection();
        assert_eq!(state.selected_execution, None);
    }

    #[test]
    fn stale_request_cannot_replace_new_query() {
        let id = Uuid::new_v4();
        let mut state = SqlHistoryState::new();
        state.begin_query();
        let old = state.request(None);
        state.begin_query();
        let current = state.request(None);

        assert!(!state.complete(&old, vec![item(id, "old")], None));
        assert!(state.items.is_empty());
        assert!(state.complete(&current, vec![item(id, "current")], None));
        assert_eq!(
            state.selected_item().map(|item| item.sql.as_str()),
            Some("current")
        );
    }

    #[test]
    fn append_deduplicates_and_preserves_selection() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let mut state = SqlHistoryState::new();
        state.begin_query();
        let initial = state.request(None);
        state.complete(
            &initial,
            vec![item(first, "one")],
            Some(crate::persistence::sql_history::HistoryCursor {
                requested_at: 1,
                execution_id: first,
            }),
        );
        state.select_index(0);
        let page = state.request(state.next_cursor.clone());
        assert!(state.complete(&page, vec![item(first, "one"), item(second, "two")], None));
        assert_eq!(state.items.len(), 2);
        assert_eq!(state.selected_execution, Some(first));
    }

    #[test]
    fn equal_timestamp_count_then_page_uses_the_page_as_the_latest_step() {
        use crate::persistence::sql_history::HistoryCursor;

        let mut count = item(Uuid::from_u128(3), "SELECT COUNT(*) FROM (SELECT 1)");
        count.source_sql = Some("SELECT 1".into());
        let mut page = count.clone();
        page.execution_id = Uuid::from_u128(2);
        page.sql = "SELECT * FROM (SELECT 1) LIMIT 10".into();
        let mut state = SqlHistoryState::new();
        state.items = vec![item(Uuid::from_u128(4), "SELECT 2"), count.clone()];
        state.select_index(1);
        let next = state.request(Some(HistoryCursor {
            requested_at: count.requested_at,
            execution_id: count.execution_id,
        }));
        assert!(state.complete(&next, vec![page.clone()], None));
        assert_eq!(state.selected_execution, Some(page.execution_id));
        assert_eq!(state.items[1].execution_id, count.execution_id);
        state.toggle_group(None);
        assert!(state.move_selection(1));
        assert_eq!(state.selected_item().unwrap().sql, page.sql);
        assert!(state.move_selection(1));
        assert_eq!(state.selected_item().unwrap().sql, count.sql);
    }

    #[test]
    fn generated_steps_fold_across_history_pages_without_merging_reruns() {
        use crate::persistence::sql_history::HistoryCursor;

        let mut page = item(Uuid::new_v4(), "SELECT * FROM (SELECT 1) LIMIT 10");
        page.source_sql = Some("SELECT 1".into());
        let mut count = item(Uuid::new_v4(), "SELECT COUNT(*) FROM (SELECT 1)");
        count.source_sql = page.source_sql.clone();
        count.operation_id = page.operation_id;
        let mut rerun = page.clone();
        rerun.execution_id = Uuid::new_v4();
        rerun.operation_id = Uuid::new_v4();
        let mut state = SqlHistoryState::new();
        state.begin_query();
        let first = state.request(None);
        let cursor = HistoryCursor {
            requested_at: 0,
            execution_id: rerun.execution_id,
        };
        state.complete(
            &first,
            vec![page.clone(), rerun.clone()],
            Some(cursor.clone()),
        );
        state.select_index(1);
        let next = state.request(Some(cursor));
        state.complete(&next, vec![count.clone()], None);
        assert_eq!(state.items.len(), 3);
        assert_eq!(
            state.visible_ids().collect::<Vec<_>>(),
            [page.execution_id, rerun.execution_id]
        );
        assert_eq!(state.selected_execution, Some(rerun.execution_id));
        state.toggle_group(Some(0));
        assert!(state.select_index(2));
        assert_eq!(state.selected_execution, Some(count.execution_id));
        assert!(state.selected_detail);
        state.toggle_group(None);
        assert_eq!(state.selected_execution, Some(page.execution_id));
        assert!(!state.selected_detail);
        state.toggle_group(None);
        state.begin_query();
        assert!(state.expanded_operations.is_empty());
    }

    #[test]
    fn ambiguous_old_redacted_and_non_sql_records_stay_separate() {
        let mut first = item(Uuid::new_v4(), "page");
        first.source_sql = Some("SELECT 1".into());
        let mut second = first.clone();
        second.execution_id = Uuid::new_v4();
        for edit in [
            (|row: &mut ExecutionHistory| row.profile_id = Some(Uuid::new_v4()))
                as fn(&mut ExecutionHistory),
            |row| row.source_sql = None,
            |row| row.source_sql = Some("SELECT 2".into()),
            |row| row.transaction_id = Some(Uuid::new_v4()),
            |row| row.metadata_only = true,
            |row| row.language = HistoryLanguage::Rest,
            |row| row.language = HistoryLanguage::Mongo,
        ] {
            let mut different = second.clone();
            edit(&mut different);
            let state = SqlHistoryState {
                items: vec![first.clone(), different],
                ..Default::default()
            };
            assert_eq!(state.visible_ids().count(), 2);
        }
        first.operation_id = Uuid::nil();
        second.operation_id = Uuid::nil();
        let state = SqlHistoryState {
            items: vec![first, second],
            ..Default::default()
        };
        assert_eq!(state.visible_ids().count(), 2);
    }
}
