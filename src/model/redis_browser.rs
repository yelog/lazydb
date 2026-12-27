use crate::model::text_input::TextInput;
use uuid::Uuid;

use crate::db::redis::read::RedisValuePage;
use crate::db::redis::types::{RedisKeyId, RedisTarget};

use super::redis_key_tree::{KeyTreeNodeId, VisibleKeyTreeRow};
use super::{keyspace::KeyspaceState, redis_key_tree::KeyTreeState};

use crate::model::tab::DataGridState;
use crate::value_preview::PreviewFormat;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RedisPreviewState {
    Empty,
    Loading { key: RedisKeyId },
    Ready { key: RedisKeyId, content: String },
    Failed { key: RedisKeyId, message: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RedisValuePageState {
    Empty,
    Loading { key: RedisKeyId },
    Ready(RedisValuePage),
    Failed { key: RedisKeyId, message: String },
}

/// Unified value state used by the Redis preview renderer. The legacy
/// `preview` field remains during migration so older runtime events can be
/// accepted without allowing them to replace a newer typed page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RedisPreviewContentState {
    Empty,
    Loading {
        key: RedisKeyId,
    },
    Ready {
        key: RedisKeyId,
        page: RedisValuePage,
        format: PreviewFormat,
    },
    Failed {
        key: RedisKeyId,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RedisBrowserFocus {
    Keys,
    Preview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RedisBrowserPane {
    Keys,
    Preview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RedisFindPhase {
    Editing,
    Confirmed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedisKeyFindState {
    pub phase: RedisFindPhase,
    pub query: TextInput,
    pub rows: Vec<VisibleKeyTreeRow>,
    pub filtered_rows: Vec<VisibleKeyTreeRow>,
    pub matches: Vec<KeyTreeNodeId>,
    pub current: usize,
    pub original_selected: Option<super::redis_key_tree::KeyTreeNodeId>,
    pub original_scroll: usize,
    pub expanded: std::collections::HashSet<KeyTreeNodeId>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RedisValueFilterState {
    pub draft: TextInput,
    pub applied: String,
    pub editing: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedisBrowserTab {
    pub id: Uuid,
    pub preview_editor_id: Uuid,
    pub preview_wrap: bool,
    pub target: RedisTarget,
    pub keyspace: KeyspaceState,
    pub tree: KeyTreeState,
    pub preview: RedisPreviewState,
    pub value_page: RedisValuePageState,
    pub content: RedisPreviewContentState,
    pub format: crate::model::redis_preview::RedisPreviewFormatState,
    /// The key whose value is currently shown in the preview pane.
    ///
    /// This is deliberately separate from `tree.selected`: moving the cursor
    /// through the key tree must not change the value preview.
    pub opened_key: Option<RedisKeyId>,
    pub preview_generation: u64,
    pub focus: RedisBrowserFocus,
    pub find: Option<RedisKeyFindState>,
    pub scroll: usize,
    pub viewport_rows: usize,
    pub preview_scroll: usize,
    pub preview_viewport_rows: usize,
    pub preview_content_rows: usize,
    pub preview_grid: DataGridState,
    pub value_page_loading: bool,
    pub value_filter: RedisValueFilterState,
    /// Text captured when the current value was loaded.  The editor itself
    /// owns the mutable buffer; this baseline is used by the app to avoid
    /// treating cursor movement as a value change.
    pub value_edit_baseline: Option<String>,
    pub value_edit_revision: u64,
}

impl RedisBrowserTab {
    pub fn new(id: Uuid, target: RedisTarget) -> Self {
        Self {
            id,
            preview_editor_id: Uuid::new_v4(),
            preview_wrap: true,
            keyspace: KeyspaceState::new(id, target.clone(), b"*".to_vec()),
            target,
            tree: KeyTreeState::default(),
            preview: RedisPreviewState::Empty,
            value_page: RedisValuePageState::Empty,
            content: RedisPreviewContentState::Empty,
            format: Default::default(),
            opened_key: None,
            preview_generation: 0,
            focus: RedisBrowserFocus::Keys,
            find: None,
            scroll: 0,
            viewport_rows: 0,
            preview_scroll: 0,
            preview_viewport_rows: 0,
            preview_content_rows: 0,
            preview_grid: DataGridState::default(),
            value_page_loading: false,
            value_filter: RedisValueFilterState::default(),
            value_edit_baseline: None,
            value_edit_revision: 0,
        }
    }

    pub fn reset_preview_grid(&mut self) {
        self.preview_grid = DataGridState::default();
    }

    pub fn preview_table(&self) -> Option<crate::value_preview::table::RedisTable> {
        let RedisValuePageState::Ready(page) = &self.value_page else {
            return None;
        };
        Some(
            crate::value_preview::table::from_page(&page.value)
                .filtered(&self.value_filter.applied),
        )
    }

    pub(crate) fn selected_preview_row(
        &self,
    ) -> Option<crate::value_preview::table::RedisTableRow> {
        self.preview_table()?
            .rows
            .into_iter()
            .nth(self.preview_grid.selected_row)
    }

    pub(crate) fn preview_grid_dimensions(&self) -> (usize, usize) {
        use crate::db::redis::read::RedisPageValue;

        let RedisValuePageState::Ready(page) = &self.value_page else {
            return (0, 0);
        };
        // Navigation normally needs only lengths, not any formatted cell text.
        if !self.value_filter.applied.is_empty() {
            let table = crate::value_preview::table::from_page(&page.value)
                .filtered(&self.value_filter.applied);
            return (table.rows.len(), table.columns.len());
        }
        match &page.value {
            RedisPageValue::String(_) => (1, 1),
            RedisPageValue::Hash(rows) | RedisPageValue::SortedSet(rows) => (rows.len(), 2),
            RedisPageValue::List(rows) => (rows.len(), 2),
            RedisPageValue::Set(rows) => (rows.len(), 1),
            RedisPageValue::Stream(rows) => (rows.len(), 2),
        }
    }

    pub fn begin_value_filter(&mut self) {
        self.value_filter
            .draft
            .set(self.value_filter.applied.clone());
        self.value_filter.editing = true;
    }

    pub fn cancel_value_filter(&mut self) {
        self.value_filter
            .draft
            .set(self.value_filter.applied.clone());
        self.value_filter.editing = false;
    }

    pub fn submit_value_filter(&mut self) {
        self.value_filter.applied = self.value_filter.draft.value().to_owned();
        self.value_filter.editing = false;
        self.preview_grid.selected_row = 0;
        self.preview_grid.row_offset = 0;
        let (rows, columns) = self.preview_grid_dimensions();
        self.clamp_preview_grid(rows, columns);
    }

    pub fn clamp_preview_grid(&mut self, row_count: usize, column_count: usize) {
        self.preview_grid.selected_row = self
            .preview_grid
            .selected_row
            .min(row_count.saturating_sub(1));
        self.preview_grid.selected_column = self
            .preview_grid
            .selected_column
            .min(column_count.saturating_sub(1));
        self.preview_grid.row_offset = self
            .preview_grid
            .row_offset
            .min(row_count.saturating_sub(self.preview_grid.viewport_rows.max(1)));
        self.preview_grid.column_offset = self
            .preview_grid
            .column_offset
            .min(column_count.saturating_sub(1));
        self.preview_grid.column_widths.truncate(column_count);
    }

    pub fn rebuild_tree(&mut self) {
        self.tree.rebuild(&self.keyspace.keys);
        self.refresh_find_rows();
    }

    pub fn insert_tree_keys(&mut self) {
        self.tree.insert_keys(&self.keyspace.keys);
        self.refresh_find_rows();
    }

    pub fn visible_rows(&self) -> Vec<VisibleKeyTreeRow> {
        self.find.as_ref().map_or_else(
            || self.tree.visible_rows(),
            |find| match find.phase {
                RedisFindPhase::Editing => self.tree.visible_rows(),
                RedisFindPhase::Confirmed => find.filtered_rows.clone(),
            },
        )
    }

    pub fn visible_ids(&self) -> Vec<KeyTreeNodeId> {
        self.visible_rows().into_iter().map(|row| row.id).collect()
    }

    pub(crate) fn confirmed_find(&self) -> Option<&RedisKeyFindState> {
        self.find
            .as_ref()
            .filter(|find| find.phase == RedisFindPhase::Confirmed)
    }

    pub(crate) fn ensure_selection_visible(&mut self) {
        let Some(find) = self.confirmed_find() else {
            self.tree
                .ensure_selected_visible(&mut self.scroll, self.viewport_rows);
            return;
        };
        let index = find
            .filtered_rows
            .iter()
            .position(|row| Some(&row.id) == self.tree.selected.as_ref());
        self.scroll = self
            .scroll
            .min(find.filtered_rows.len().saturating_sub(self.viewport_rows));
        if let Some(index) = index {
            if index < self.scroll {
                self.scroll = index;
            } else if self.viewport_rows > 0
                && index >= self.scroll.saturating_add(self.viewport_rows)
            {
                self.scroll = index + 1 - self.viewport_rows;
            }
        }
    }

    /// Select the first top-level node after the initial tree population.
    ///
    /// Incremental scan batches must not move an existing selection, so this
    /// is intentionally a no-op once a valid selection exists.
    pub fn select_first_root_if_empty(&mut self) -> Option<super::redis_key_tree::KeyTreeNodeId> {
        if self.tree.selected.is_some() || self.confirmed_find().is_some() {
            return None;
        }
        let first = self.tree.nodes.first()?.id.clone();
        self.tree.select(Some(first.clone()));
        Some(first)
    }

    pub fn select(&mut self, node: Option<super::redis_key_tree::KeyTreeNodeId>) {
        self.tree.select(node);
    }

    /// Open a leaf key in the value pane.
    ///
    /// Selection and opening are intentionally separate operations. Callers
    /// should use this only for explicit actions such as Enter or a double
    /// click, not for cursor movement.
    pub fn open_key(&mut self, key: RedisKeyId) {
        let different_key = self.opened_key.as_ref() != Some(&key);
        if different_key {
            self.format.reset_auto();
            self.value_filter = RedisValueFilterState::default();
            self.reset_preview_grid();
        }
        // A text edit baseline belongs to this preview generation and must
        // never be compared with the next key's read-only content.
        self.value_edit_baseline = None;
        self.value_edit_revision = 0;
        self.opened_key = Some(key.clone());
        self.preview_generation = self.preview_generation.saturating_add(1);
        self.preview = RedisPreviewState::Loading { key: key.clone() };
        self.value_page = RedisValuePageState::Loading { key: key.clone() };
        self.content = RedisPreviewContentState::Loading { key };
        self.preview_scroll = 0;
        self.value_page_loading = false;
    }

    /// Clear the explicitly opened value, invalidating any in-flight result.
    pub fn clear_opened_key(&mut self) {
        self.opened_key = None;
        self.preview_generation = self.preview_generation.saturating_add(1);
        self.preview = RedisPreviewState::Empty;
        self.value_page = RedisValuePageState::Empty;
        self.content = RedisPreviewContentState::Empty;
        self.preview_scroll = 0;
        self.value_page_loading = false;
        self.value_filter = RedisValueFilterState::default();
        self.reset_preview_grid();
        self.value_edit_baseline = None;
        self.value_edit_revision = 0;
    }

    pub fn mark_value_saved(&mut self, text: String, revision: u64) {
        self.value_edit_baseline = Some(text);
        self.value_edit_revision = revision;
    }

    pub fn value_is_dirty(&self, current: &str) -> bool {
        self.value_edit_baseline
            .as_deref()
            .is_some_and(|baseline| baseline != current)
    }

    pub fn can_replace_open_key(&self, current: &str, next: &RedisKeyId) -> bool {
        self.opened_key.as_ref() != Some(next) || !self.value_is_dirty(current)
    }

    pub fn preview_generation(&self) -> Option<u64> {
        (!matches!(self.preview, RedisPreviewState::Empty)).then_some(self.preview_generation)
    }

    pub fn scroll_pane(&mut self, pane: RedisBrowserPane, delta: isize, content_rows: usize) {
        let (scroll, viewport) = match pane {
            RedisBrowserPane::Keys => (&mut self.scroll, self.viewport_rows),
            RedisBrowserPane::Preview => (&mut self.preview_scroll, self.preview_viewport_rows),
        };
        let max = content_rows.saturating_sub(viewport.max(1));
        *scroll = scroll.saturating_add_signed(delta).min(max);
    }

    pub fn append_value_page(&mut self, next: RedisValuePage) {
        let RedisValuePageState::Ready(current) = &mut self.value_page else {
            self.value_page = RedisValuePageState::Ready(next);
            return;
        };
        if current.metadata.key != next.metadata.key {
            return;
        }
        match (&mut current.value, next.value) {
            (
                crate::db::redis::read::RedisPageValue::String(left),
                crate::db::redis::read::RedisPageValue::String(right),
            ) => left.extend(right),
            (
                crate::db::redis::read::RedisPageValue::Hash(left),
                crate::db::redis::read::RedisPageValue::Hash(right),
            ) => merge_pairs(left, right, |(field, _)| field),
            (
                crate::db::redis::read::RedisPageValue::List(left),
                crate::db::redis::read::RedisPageValue::List(right),
            ) => merge_list(left, right),
            (
                crate::db::redis::read::RedisPageValue::Set(left),
                crate::db::redis::read::RedisPageValue::Set(right),
            ) => merge_values(left, right),
            (
                crate::db::redis::read::RedisPageValue::SortedSet(left),
                crate::db::redis::read::RedisPageValue::SortedSet(right),
            ) => merge_pairs(left, right, |(member, _)| member),
            (
                crate::db::redis::read::RedisPageValue::Stream(left),
                crate::db::redis::read::RedisPageValue::Stream(right),
            ) => merge_streams(left, right),
            _ => return,
        }
        current.position = next.position;
        current.complete = next.complete;
        current.truncated = next.truncated;
        current.raw_bytes = current.raw_bytes.saturating_add(next.raw_bytes);
        current.formatted_bytes = current.formatted_bytes.saturating_add(next.formatted_bytes);
        self.content = RedisPreviewContentState::Ready {
            key: current.metadata.key.clone(),
            page: current.clone(),
            format: self.format.selected,
        };
    }

    pub fn set_pane_viewport(
        &mut self,
        pane: RedisBrowserPane,
        viewport_rows: usize,
        content_rows: usize,
    ) {
        let (scroll, viewport) = match pane {
            RedisBrowserPane::Keys => (&mut self.scroll, &mut self.viewport_rows),
            RedisBrowserPane::Preview => {
                (&mut self.preview_scroll, &mut self.preview_viewport_rows)
            }
        };
        *viewport = viewport_rows;
        *scroll = (*scroll).min(content_rows.saturating_sub(viewport_rows.max(1)));
    }

    pub fn toggle_prefix(&mut self, node: &super::redis_key_tree::KeyTreeNodeId) -> bool {
        if !matches!(node, super::redis_key_tree::KeyTreeNodeId::Prefix(_))
            || !self.tree.contains(node)
        {
            return false;
        }
        if let Some(find) = self.find.as_mut() {
            if !find.expanded.insert(node.clone()) {
                find.expanded.remove(node);
            }
            self.rebuild_filtered_rows();
        } else if !self.tree.expanded.insert(node.clone()) {
            self.tree.expanded.remove(node);
        }
        true
    }

    pub fn open_find(&mut self) {
        if self.find.is_some() {
            return;
        }
        let rows = self.tree.visible_rows();
        self.find = Some(RedisKeyFindState {
            phase: RedisFindPhase::Editing,
            query: TextInput::default(),
            rows,
            filtered_rows: Vec::new(),
            matches: Vec::new(),
            current: 0,
            original_selected: self.tree.selected.clone(),
            original_scroll: self.scroll,
            expanded: self.tree.expanded.clone(),
        });
    }

    pub fn refresh_find_rows(&mut self) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        if find.phase != RedisFindPhase::Confirmed {
            return;
        }
        let mut projection = KeyTreeState::default();
        projection.rebuild(&self.keyspace.keys);
        for key in &self.keyspace.keys {
            let mut prefix = Vec::new();
            let parts = key.key.split(|byte| *byte == b':').collect::<Vec<_>>();
            for part in parts.iter().take(parts.len().saturating_sub(1)) {
                prefix.extend_from_slice(part);
                prefix.push(b':');
                projection
                    .expanded
                    .insert(KeyTreeNodeId::Prefix(prefix.clone()));
            }
        }
        let rows = projection.visible_rows();
        // Keep manually closed folders, while revealing matches in prefixes
        // discovered by a later scan batch.
        if !find.filtered_rows.is_empty() {
            for previous in &find.rows {
                if previous.expandable && !find.expanded.contains(&previous.id) {
                    projection.expanded.remove(&previous.id);
                }
            }
        }
        find.expanded = projection.expanded;
        find.rows = rows;
        self.update_find();
    }

    fn rebuild_filtered_rows(&mut self) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        let mut included: std::collections::HashSet<&KeyTreeNodeId> =
            if find.query.value().trim().is_empty() {
                find.rows.iter().map(|row| &row.id).collect()
            } else {
                find.matches.iter().collect()
            };
        // Children follow their parents. One reverse pass includes each
        // ancestor without rescanning all keys for every local match.
        for row in find.rows.iter().rev() {
            if let Some(parent) = &row.parent
                && included.contains(&row.id)
            {
                included.insert(parent);
            }
        }
        let mut visible = std::collections::HashSet::new();
        find.filtered_rows = find
            .rows
            .iter()
            .filter_map(|row| {
                if !included.contains(&row.id)
                    || row.parent.as_ref().is_some_and(|parent| {
                        !visible.contains(parent) || !find.expanded.contains(parent)
                    })
                {
                    return None;
                }
                let mut row = row.clone();
                row.expanded = find.expanded.contains(&row.id);
                visible.insert(row.id.clone());
                Some(row)
            })
            .collect();
    }

    pub fn update_find(&mut self) {
        let preserve_selection = {
            let Some(find) = self.find.as_mut() else {
                return;
            };
            if find.phase != RedisFindPhase::Confirmed {
                return;
            }
            let query = find.query.value().trim();
            find.matches = if query.is_empty() {
                Vec::new()
            } else {
                find.rows
                    .iter()
                    .filter(|row| {
                        matches!(&row.id, KeyTreeNodeId::Key(_))
                            && crate::db::catalog::search_text_matches(
                                &match &row.id {
                                    KeyTreeNodeId::Key(bytes) => {
                                        crate::model::redis_key_text::display_bytes(bytes)
                                    }
                                    KeyTreeNodeId::Prefix(_) => String::new(),
                                },
                                query,
                            )
                    })
                    .map(|row| row.id.clone())
                    .collect()
            };
            !find.filtered_rows.is_empty()
        };
        self.rebuild_filtered_rows();
        if let Some(find) = self.find.as_mut() {
            // A local miss must never leave a hidden key selected for open,
            // copy or delete. A closed folder can be the only visible result.
            let selected = find
                .filtered_rows
                .iter()
                .find(|row| preserve_selection && self.tree.selected.as_ref() == Some(&row.id))
                .or_else(|| find.filtered_rows.iter().find(|row| row.is_key))
                .or_else(|| find.filtered_rows.first())
                .map(|row| row.id.clone());
            find.current = find
                .matches
                .iter()
                .position(|id| Some(id) == selected.as_ref())
                .unwrap_or(0);
            self.tree.select(selected);
        }
        self.ensure_selection_visible();
    }

    pub fn move_find(&mut self, delta: isize) {
        let Some(find) = self
            .find
            .as_mut()
            .filter(|find| find.phase == RedisFindPhase::Confirmed)
        else {
            return;
        };
        if find.matches.is_empty() {
            return;
        }
        // Arrow keys, scrolling and mouse selection also move the cursor.
        let current = find
            .matches
            .iter()
            .position(|id| self.tree.selected.as_ref() == Some(id))
            .map_or(if delta < 0 { 0 } else { -1 }, |index| index as isize);
        find.current = (current + delta).rem_euclid(find.matches.len() as isize) as usize;
        let selected = find.matches[find.current].clone();
        if !find.filtered_rows.iter().any(|row| row.id == selected) {
            let mut parent = self.tree.parent_of(&selected);
            while let Some(id) = parent {
                parent = self.tree.parent_of(&id);
                find.expanded.insert(id);
            }
            self.rebuild_filtered_rows();
        }
        self.tree.select(Some(selected));
        self.ensure_selection_visible();
    }

    pub fn confirm_find(&mut self) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        if find.query.value().trim().is_empty() {
            return;
        }
        find.phase = RedisFindPhase::Confirmed;
        self.refresh_find_rows();
    }

    pub fn close_find(&mut self, cancel: bool) {
        let Some(find) = self.find.take() else {
            return;
        };
        if cancel && (find.phase == RedisFindPhase::Editing || self.tree.selected.is_none()) {
            self.tree.select(find.original_selected);
            self.scroll = find.original_scroll;
            if find.phase == RedisFindPhase::Editing {
                return;
            }
        }
        if let Some(selected) = &self.tree.selected {
            let mut parent = self.tree.parent_of(selected);
            while let Some(id) = parent {
                parent = self.tree.parent_of(&id);
                self.tree.expanded.insert(id);
            }
        }
        self.select_first_root_if_empty();
        self.ensure_selection_visible();
    }
}

fn merge_pairs<T, F>(current: &mut Vec<T>, incoming: Vec<T>, key: F)
where
    F: Fn(&T) -> &[u8],
{
    for item in incoming {
        if let Some(existing) = current
            .iter_mut()
            .find(|existing| key(existing) == key(&item))
        {
            *existing = item;
        } else {
            current.push(item);
        }
    }
}

fn merge_list(current: &mut Vec<(u64, Vec<u8>)>, incoming: Vec<(u64, Vec<u8>)>) {
    for item in incoming {
        if let Some(existing) = current.iter_mut().find(|existing| existing.0 == item.0) {
            *existing = item;
        } else {
            current.push(item);
        }
    }
}

fn merge_values(current: &mut Vec<Vec<u8>>, incoming: Vec<Vec<u8>>) {
    for item in incoming {
        if !current.iter().any(|existing| existing == &item) {
            current.push(item);
        }
    }
}

fn merge_streams(
    current: &mut Vec<crate::db::redis::read::RedisStreamEntry>,
    incoming: Vec<crate::db::redis::read::RedisStreamEntry>,
) {
    for item in incoming {
        if let Some(existing) = current.iter_mut().find(|existing| existing.0 == item.0) {
            *existing = item;
        } else {
            current.push(item);
        }
    }
}
