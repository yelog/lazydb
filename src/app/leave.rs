use super::*;

enum LeaveReview {
    Wait(&'static str),
    Relation(Uuid),
    ResultSet(Uuid),
    Console(Uuid),
    MongoConsole(Uuid),
    Redis(Uuid, crate::db::redis::types::RedisKeyId),
}

impl App {
    pub(super) fn request_close_tab(&mut self, id: Uuid) -> Vec<Command> {
        if self.review_before_leaving(DeferredIntent::CloseTab(id)) {
            return Vec::new();
        }
        if self.guard_memory_drafts(DeferredIntent::CloseTab(id)) {
            return Vec::new();
        }
        self.close_tab(id)
    }

    pub(super) fn request_close_other_tabs(&mut self, keep: Uuid) -> Vec<Command> {
        if !self.tabs.iter().any(|tab| tab.id() == keep)
            || self.review_before_leaving(DeferredIntent::CloseOtherTabs(keep))
        {
            return Vec::new();
        }
        if self.guard_memory_drafts(DeferredIntent::CloseOtherTabs(keep)) {
            return Vec::new();
        }
        self.close_other_tabs(keep)
    }

    pub(super) fn close_other_tabs(&mut self, keep: Uuid) -> Vec<Command> {
        let closing = self
            .tabs
            .iter()
            .map(WorkspaceTab::id)
            .filter(|id| *id != keep)
            .collect::<Vec<_>>();
        closing
            .into_iter()
            .flat_map(|id| self.close_tab(id))
            .collect()
    }

    pub(super) fn resume_redis_leave(&mut self, tab_id: Uuid) -> Vec<Command> {
        if self
            .pending_redis_leave
            .as_ref()
            .is_none_or(|(owner, _)| *owner != tab_id)
        {
            return Vec::new();
        }
        match self.pending_redis_leave.take() {
            Some((_, PendingRedisLeave::OpenKey { node })) => self.open_redis_key(tab_id, node),
            Some((_, PendingRedisLeave::Workspace(intent))) => self.replay_deferred(intent),
            None => Vec::new(),
        }
    }

    /// Resolve one owner at a time. Replaying the original intent scans again
    /// before it removes any tabs or disconnects any sessions.
    pub(super) fn review_before_leaving(&mut self, intent: DeferredIntent) -> bool {
        if self.resolving_deferred.is_some()
            || self.pending_redis_leave.is_some()
            || matches!(
                self.overlay,
                Some(
                    Overlay::TransactionExitConfirm { .. } | Overlay::RelationTransactionConfirm(_)
                )
            )
        {
            return true;
        }
        let affected = |tab: &WorkspaceTab| match intent {
            DeferredIntent::Quit | DeferredIntent::Restart => true,
            DeferredIntent::CloseTab(id) => tab.id() == id,
            DeferredIntent::CloseOtherTabs(keep) => tab.id() != keep,
            DeferredIntent::Disconnect { connection } => {
                self.tab_belongs_to_profile(tab, connection.profile_id)
            }
            _ => false,
        };
        let review = self
            .tabs
            .get(self.active_tab)
            .into_iter()
            .chain(
                self.tabs
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != self.active_tab)
                    .map(|(_, tab)| tab),
            )
            .filter(|tab| affected(tab))
            .find_map(|tab| self.leave_review(tab));

        match review {
            None => return false,
            Some(LeaveReview::Wait(message)) => self.notify_warning("Workspace", message),
            Some(LeaveReview::Relation(id)) => {
                if intent == DeferredIntent::Quit {
                    self.notify_warning(
                        "LazyDB",
                        "Commit or roll back relation edits before quitting",
                    );
                }
                self.open_relation_transaction_control(id, intent);
            }
            Some(LeaveReview::ResultSet(id)) => {
                self.open_result_review(id, intent);
            }
            Some(LeaveReview::Console(id)) => {
                self.defer_intent(intent, [id]);
            }
            Some(LeaveReview::MongoConsole(id)) => {
                self.defer_mongo_transaction(intent, id);
            }
            Some(LeaveReview::Redis(tab_id, key)) => {
                self.pending_redis_leave = Some((tab_id, PendingRedisLeave::Workspace(intent)));
                self.overlay = Some(Overlay::RedisUnsavedValueConfirm {
                    tab_id,
                    next_key: key,
                    focus: 2,
                });
            }
        }
        true
    }

    fn leave_review(&self, tab: &WorkspaceTab) -> Option<LeaveReview> {
        match tab {
            WorkspaceTab::Relation(tab) => {
                if tab.edit.as_ref().is_some_and(|edit| {
                    edit.has_unfinished_cell_edit() || edit.has_unfinished_document_edit()
                }) {
                    return Some(LeaveReview::Wait(
                        "Finish or cancel the open relation editor before leaving",
                    ));
                }
                if matches!(
                    tab.transaction_state,
                    TransactionState::Starting
                        | TransactionState::Committing
                        | TransactionState::RollingBack
                ) || tab
                    .edit
                    .as_ref()
                    .is_some_and(RelationEditSession::has_pending_work)
                {
                    return Some(LeaveReview::Wait(
                        "Wait for the relation write to finish before leaving",
                    ));
                }
                (tab.transaction_state != TransactionState::Idle
                    || tab
                        .edit
                        .as_ref()
                        .is_some_and(RelationEditSession::has_dirty_rows))
                .then_some(LeaveReview::Relation(tab.id))
            }
            WorkspaceTab::Sql(tab) if self.is_temporary_console(tab.id) && tab.query_running() => {
                Some(LeaveReview::Wait(
                    "Finish or cancel the running query before closing TEMP",
                ))
            }
            WorkspaceTab::Sql(tab) if tab.has_result_changes() => {
                if tab.result_write.is_some() {
                    Some(LeaveReview::Wait("Wait for the result changes to finish"))
                } else if tab
                    .result_edit
                    .as_ref()
                    .is_some_and(|session| session.edit.has_unfinished_cell_edit())
                {
                    Some(LeaveReview::Wait(
                        "Finish or cancel the open result editor before leaving",
                    ))
                } else {
                    Some(LeaveReview::ResultSet(tab.id))
                }
            }
            WorkspaceTab::Sql(tab) if tab.transaction_state != TransactionState::Idle => {
                Some(LeaveReview::Console(tab.id))
            }
            WorkspaceTab::MongoConsole(tab) if Self::mongo_transaction_needs_exit(tab) => {
                Some(LeaveReview::MongoConsole(tab.id))
            }
            WorkspaceTab::RedisBrowser(tab) => {
                if matches!(&self.overlay, Some(Overlay::RedisObjectEditor(editor)) if editor.tab_id == tab.id && editor.busy)
                    || matches!(&self.overlay, Some(Overlay::RedisTableEditor(editor)) if editor.tab_id == tab.id && editor.busy)
                {
                    return Some(LeaveReview::Wait(
                        "Wait for the Redis mutation to finish before leaving",
                    ));
                }
                let key = tab.opened_key.as_ref()?;
                self.editor
                    .text(tab.preview_editor_id)
                    .ok()
                    .filter(|text| tab.value_is_dirty(text))
                    .map(|_| LeaveReview::Redis(tab.id, key.clone()))
            }
            _ => None,
        }
    }
}
