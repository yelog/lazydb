use uuid::Uuid;

use crate::config::RecordViewMode;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordJsonPreview {
    pub session_id: Uuid,
    pub fingerprint: u64,
    pub formatted: bool,
    pub copy_text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecordViewState {
    pub selected_field: usize,
    pub field_offset: usize,
    pub visible_fields: usize,
    pub mode: RecordViewMode,
    pub json: Option<RecordJsonPreview>,
}

impl RecordViewState {
    pub fn move_fields(&mut self, delta: isize, field_count: usize, viewport_rows: usize) {
        if field_count == 0 {
            self.selected_field = 0;
            self.field_offset = 0;
            return;
        }
        if viewport_rows == 0 {
            return;
        }
        self.selected_field = if delta.is_negative() {
            self.selected_field.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected_field.saturating_add(delta as usize)
        }
        .min(field_count - 1);
        self.field_offset = self.visible_offset(field_count, viewport_rows);
    }

    pub fn jump_first(&mut self) {
        self.selected_field = 0;
        self.field_offset = 0;
    }

    pub fn jump_last(&mut self, field_count: usize, viewport_rows: usize) {
        if viewport_rows == 0 {
            return;
        }
        if field_count == 0 {
            self.jump_first();
            return;
        }
        self.selected_field = field_count - 1;
        self.field_offset = self.visible_offset(field_count, viewport_rows);
    }

    pub fn clamp(&mut self, field_count: usize, viewport_rows: usize) {
        self.visible_fields = viewport_rows;
        if field_count == 0 {
            self.jump_first();
            return;
        }
        self.selected_field = self.selected_field.min(field_count - 1);
        self.field_offset = self.visible_offset(field_count, viewport_rows);
    }

    /// The first frame after opening or resizing precedes the viewport update.
    pub(crate) fn visible_offset(&self, field_count: usize, viewport_rows: usize) -> usize {
        if viewport_rows == 0 {
            return self.field_offset;
        }
        let selected = self.selected_field.min(field_count.saturating_sub(1));
        let first = (selected + 1).saturating_sub(viewport_rows);
        let last = selected.min(field_count.saturating_sub(viewport_rows));
        self.field_offset.clamp(first, last)
    }
}

#[cfg(test)]
mod tests {
    use super::RecordViewState;

    #[test]
    fn field_navigation_selects_fields_and_keeps_them_visible() {
        let mut state = RecordViewState::default();
        state.move_fields(4, 10, 3);
        assert_eq!(state.selected_field, 4);
        assert_eq!(state.field_offset, 2);

        state.move_fields(20, 10, 3);
        assert_eq!(state.selected_field, 9);
        assert_eq!(state.field_offset, 7);

        state.move_fields(-20, 10, 3);
        assert_eq!(state.selected_field, 0);
        assert_eq!(state.field_offset, 0);
    }

    #[test]
    fn navigation_changes_selection_when_all_fields_are_visible() {
        let mut state = RecordViewState::default();
        state.move_fields(1, 3, 10);
        assert_eq!(state.selected_field, 1);
        assert_eq!(state.field_offset, 0);

        state.jump_last(3, 10);
        assert_eq!(state.selected_field, 2);
        assert_eq!(state.field_offset, 0);

        state.jump_first();
        assert_eq!(state.selected_field, 0);
        assert_eq!(state.field_offset, 0);
    }

    #[test]
    fn zero_capacity_is_safe_and_clamp_handles_fewer_fields() {
        let mut state = RecordViewState::default();
        state.move_fields(5, 10, 0);
        assert_eq!(state.selected_field, 0);
        assert_eq!(state.field_offset, 0);

        state.jump_last(10, 3);
        assert_eq!(state.selected_field, 9);
        assert_eq!(state.field_offset, 7);
        state.jump_last(10, 0);
        assert_eq!(state.field_offset, 7);
        state.clamp(2, 3);
        assert_eq!(state.selected_field, 1);
        assert_eq!(state.field_offset, 0);

        state.clamp(0, 3);
        assert_eq!(state.selected_field, 0);
        assert_eq!(state.field_offset, 0);
    }
}
