use std::collections::VecDeque;

use uuid::Uuid;

use crate::{model::execution_target::ExecutionTarget, model::tab::WorkspaceTab};

const HISTORY_LIMIT: usize = 100;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceLocation {
    pub profile_id: Option<Uuid>,
    pub tab_id: Uuid,
    pub target: Option<ExecutionTarget>,
    pub title: String,
    pub(crate) relation: Option<Box<RelationPosition>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RelationPosition {
    pub page: u64,
    pub revision: u64,
    pub edit_revision: u64,
    pub row: usize,
    pub column: String,
    pub row_offset: usize,
    pub column_offset: usize,
    pub fingerprint: u64,
}

impl WorkspaceLocation {
    pub fn from_tab(profile_id: Option<Uuid>, tab: &WorkspaceTab) -> Self {
        Self {
            profile_id,
            tab_id: tab.id(),
            target: tab
                .as_console()
                .and_then(|console| console.execution_target.clone()),
            title: tab.title().to_owned(),
            relation: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NavigationHistory {
    back: VecDeque<WorkspaceLocation>,
}

impl NavigationHistory {
    pub fn push(&mut self, location: WorkspaceLocation) {
        if let Some(previous) = self.back.back_mut()
            && previous.profile_id == location.profile_id
            && previous.tab_id == location.tab_id
        {
            *previous = location;
            return;
        }
        if self.back.len() == HISTORY_LIMIT {
            self.back.pop_front();
        }
        self.back.push_back(location);
    }

    pub(crate) fn forget(&mut self, id: Uuid) {
        self.back.retain(|location| location.tab_id != id);
    }

    pub fn pop(&mut self) -> Option<WorkspaceLocation> {
        self.back.pop_back()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &WorkspaceLocation> {
        self.back.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_deduplicates_current_location_and_is_bounded() {
        let mut history = NavigationHistory::default();
        let tab = crate::model::tab::WorkspaceTab::Sql(crate::model::tab::ConsoleTab::new("one"));
        let location = WorkspaceLocation::from_tab(None, &tab);
        history.push(location.clone());
        history.push(location.clone());
        assert_eq!(history.iter().count(), 1);
        for index in 0..HISTORY_LIMIT + 5 {
            let tab = crate::model::tab::WorkspaceTab::Sql(crate::model::tab::ConsoleTab::new(
                format!("console-{index}"),
            ));
            history.push(WorkspaceLocation::from_tab(None, &tab));
        }
        assert_eq!(history.iter().count(), HISTORY_LIMIT);
    }
}
