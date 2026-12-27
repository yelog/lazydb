use super::*;
use crate::{
    db::mutation::{MutationResult, RelationMutationRequest},
    model::{
        query_result_edit::QueryResultEditSession, session::SessionStatus, tab::ResultWrite,
        transaction_review::TransactionReviewState,
    },
};

const NOT_EDITABLE: &str =
    "Read-only result. Select direct PostgreSQL table columns and include the complete primary key";
const STALE: &str = "The result's connection or target changed. Run the query again before editing";

impl ConsoleTab {
    /// The first manual SELECT captures the idle generation before BEGIN.
    /// Its transaction owns both the base page and any filtered pages.
    pub(super) fn result_transaction_matches(&self) -> bool {
        let Some(last) = &self.last_execution else {
            return false;
        };
        let draft = &last.draft;
        if self.transaction_mode != draft.transaction_mode {
            return false;
        }
        match self.transaction_mode {
            TransactionMode::Auto => self.transaction_state == TransactionState::Idle,
            TransactionMode::Manual => {
                let expected = if draft.transaction_state == TransactionState::Idle {
                    draft.transaction_generation.saturating_add(1)
                } else {
                    draft.transaction_generation
                };
                self.transaction_state == TransactionState::Active
                    && self.transaction_generation == expected
            }
        }
    }

    pub(crate) fn result_source_column(&self, column: usize) -> Option<&(String, String, bool)> {
        let metadata = self.result_edit.as_ref()?.metadata();
        let binding = metadata.columns.get(column)?.as_ref()?;
        metadata
            .tables
            .get(binding.table)?
            .metadata
            .columns
            .get(binding.column)
    }

    fn write_matches(&self, generation: u64, connection: ConnectionIdentity) -> bool {
        self.result_write.is_some()
            && self.transaction_generation == generation
            && self
                .last_execution
                .as_ref()
                .is_some_and(|last| last.draft.connection == connection)
    }

    /// A returned UPDATE row belongs to just one base table. Re-evaluate the
    /// original SELECT to restore aliases, derived values, sorting and joins.
    pub(super) fn reload_result_page(&mut self, clear_filter: bool) -> Vec<Command> {
        let Some(last) = self.last_execution.as_ref() else {
            return Vec::new();
        };
        let history_mode = last.draft.history_mode;
        let connection = last.draft.connection;
        let target = last.draft.target.clone();
        let source_sql = last.draft.sql.clone();
        let dialect = last.draft.dialect;
        self.generation += 1;
        self.result_edit = None;
        self.outcome = None;
        self.short_page_offsets = Default::default();
        let base = if clear_filter {
            PageRequest::first(
                self.derived
                    .as_ref()
                    .map_or(self.pagination.page_size, |d| d.pagination.page_size),
            )
        } else {
            PageRequest::at(self.pagination.page_size, self.pagination.offset)
        };
        self.pagination = ResultPagination::from_page(base, 0);
        if !clear_filter && self.derived.is_some() {
            let derived_generation = self.next_derived_generation();
            let derived = self.derived.as_mut().expect("derived page");
            let page = PageRequest::at(derived.pagination.page_size, derived.pagination.offset);
            derived.generation = derived_generation;
            derived.outcome = None;
            derived.error = None;
            derived.running = true;
            derived.pagination = ResultPagination::from_page(page, 0);
            derived.short_page_offsets = Default::default();
            return vec![Command::RunDerivedQueryPage {
                connection,
                target,
                tab_id: self.id,
                console_id: self.id,
                source_generation: self.generation,
                derived_generation,
                source_sql,
                where_clause: derived.query.where_clause.clone().unwrap_or_default(),
                order_by_clause: derived.query.order_by_clause.clone().unwrap_or_default(),
                dialect,
                page,
            }];
        }
        self.query_status = QueryStatus::Running;
        vec![Command::RunQueryPage {
            history_mode,
            connection,
            target,
            tab_id: self.id,
            console_id: self.id,
            generation: self.generation,
            source_sql,
            dialect,
            page: base,
        }]
    }
}

impl App {
    /// A cached target can still be live while a different target is active.
    /// Never redirect a write to the globally selected connection.
    fn result_profile(&self, tab: &ConsoleTab) -> Result<&ConnectionProfile, &'static str> {
        let last = tab.last_execution.as_ref().ok_or(NOT_EDITABLE)?;
        let draft = &last.draft;
        if tab.transaction_mode != TransactionMode::Auto
            || draft.transaction_mode != TransactionMode::Auto
            || tab.transaction_state != TransactionState::Idle
        {
            return Err("Result editing requires a query executed in TX AUTO");
        }
        if tab.query_status != QueryStatus::Idle
            || last.result != ExecutionResult::Succeeded
            || draft.statement_count != 1
            || draft.risks != [sql::SqlRisk::ReadOnly]
            || draft.dialect != SqlDialect::Postgres
            || tab.derived.as_ref().is_some_and(|page| {
                page.running
                    || page.error.is_some()
                    || page.outcome.is_none()
                    || page.source != *last
            })
        {
            return Err(NOT_EDITABLE);
        }
        if tab.execution_connection != Some(draft.connection)
            || tab.execution_target.as_ref() != Some(&draft.target)
            || self.sessions.get(&draft.target).is_none_or(|session| {
                session.identity != draft.connection || session.status != SessionStatus::Connected
            })
        {
            return Err(STALE);
        }
        let profile = self
            .profiles
            .iter()
            .find(|p| {
                p.id == draft.connection.profile_id
                    && p.id == draft.target.profile_id
                    && p.kind == DatabaseKind::Postgres
            })
            .ok_or(NOT_EDITABLE)?;
        if profile.read_only {
            return Err("This connection is read-only");
        }
        Ok(profile)
    }

    pub(crate) fn result_edit_available(&self, tab: &ConsoleTab) -> bool {
        tab.result_edit.is_some() && self.result_profile(tab).is_ok()
    }

    pub(super) fn reset_result_edit(&mut self, tab_id: Uuid) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id() == tab_id) else {
            return;
        };
        let Some(tab) = self.tabs[index].as_console() else {
            return;
        };
        if tab.has_result_changes() {
            return;
        }
        let session = (|| {
            let (outcome, _) = tab.displayed_result_page()?;
            let metadata = outcome.stats.edit.as_ref()?;
            let [result] = outcome.result_sets.as_slice() else {
                return None;
            };
            if result.rows.is_empty()
                || metadata.columns.len() != result.columns.len()
                || outcome.stats.response_error.is_some()
            {
                return None;
            }
            let profile = self.result_profile(tab).ok()?;
            let target = tab.execution_target.as_ref()?;
            for table in &metadata.tables {
                let [database, schema, _, _] = table.relation.native_path.as_slice() else {
                    return None;
                };
                if table.relation.profile_id() != profile.id
                    || table.relation.kind != CatalogKind::Table
                    || database != &target.database
                    || !profile.catalog_scope.allows_schema(database, schema)
                {
                    return None;
                }
            }
            Some(Box::new(QueryResultEditSession::new(
                result,
                (**metadata).clone(),
            )))
        })();
        self.tabs[index].as_console_mut().unwrap().result_edit = session;
    }

    pub(super) fn query_cell_available(&self, tab: &ConsoleTab) -> Result<(), String> {
        if tab.result_view != ResultView::Data
            || tab.query.focus.is_some()
            || tab.result_write.is_some()
        {
            return Err("Finish the current operation before editing".into());
        }
        self.result_profile(tab)?;
        let session = tab.result_edit.as_ref().ok_or(NOT_EDITABLE)?;
        if !matches!(session.edit.mode, RelationGridMode::Browse) {
            return Err("Finish the current cell edit first".into());
        }
        session.editable_cell(tab.grid.selected_row, tab.grid.selected_column)
    }

    pub(super) fn guard_active_result_changes(&mut self) -> bool {
        self.active_console_opt()
            .map(|tab| tab.id)
            .is_some_and(|id| self.guard_result_changes(id))
    }

    // On a filtered save the base cache is invalidated. Keep the refreshed
    // projection on screen until an explicit submission can fetch the base.
    pub(super) fn restore_cached_result(&mut self) {
        let Some(tab) = self.active_console_opt_mut() else {
            return;
        };
        if tab.has_result_changes() || tab.outcome.is_none() || tab.derived.take().is_none() {
            return;
        }
        tab.grid.selection_anchor = None;
        tab.grid.selected_row = 0;
        tab.grid.row_offset = 0;
        let id = tab.id;
        self.reset_result_edit(id);
    }

    pub(super) fn result_page_connection(&self, tab: &ConsoleTab) -> Option<ConnectionIdentity> {
        let last = tab.last_execution.as_ref()?;
        // A transaction-scoped SELECT cannot be paged or filtered through the
        // auto-commit pool after COMMIT, ROLLBACK, or a mode change.
        if !tab.result_transaction_matches() {
            return None;
        }
        // A different workspace may now be active. The page must still be
        // read from the session that produced the displayed result.
        if self.profile_operation_blocks_database_commands() {
            return None;
        }
        let target = tab.execution_target.as_ref()?;
        let identity = if let Some(session) = self.sessions.get(target) {
            if session.status != SessionStatus::Connected {
                return None;
            }
            session.identity
        } else {
            self.database_command_identity()
                .filter(|id| id.profile_id == target.profile_id)?
        };
        if last.draft.connection != identity
            || &last.draft.target != target
            || tab
                .execution_connection
                .is_some_and(|bound| bound != identity)
        {
            return None;
        }
        Some(identity)
    }

    pub(super) fn guard_result_changes(&mut self, id: Uuid) -> bool {
        let blocked = self
            .tabs
            .iter()
            .find(|tab| tab.id() == id)
            .and_then(WorkspaceTab::as_console)
            .is_some_and(ConsoleTab::has_result_changes);
        if blocked {
            self.notify_warning(
                "Result set",
                "Finish editing and review result changes with Ctrl-S first",
            );
        }
        blocked
    }

    pub(super) fn open_result_review(&mut self, id: Uuid, intent: DeferredIntent) -> Vec<Command> {
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == id)
            .and_then(WorkspaceTab::as_console)
        else {
            return Vec::new();
        };
        let Some(session) = tab.result_edit.as_ref() else {
            return Vec::new();
        };
        if !matches!(session.edit.mode, RelationGridMode::Browse) || !session.edit.has_dirty_rows()
        {
            return Vec::new();
        }
        let review = TransactionReviewState {
            target: self.review_target(id),
            summary: session.review_summary().unwrap_or_default(),
            tab_id: id,
            prompt: (intent != DeferredIntent::Stay).then_some(DeferredTransactionPrompt {
                target: DeferredTransactionTarget::Relation(id),
                transaction_generation: tab.transaction_generation,
                intent,
            }),
            focus: Default::default(),
            editor_session_id: Uuid::new_v4(),
            dialect: SqlDialect::Postgres,
            sql: session
                .review_sql()
                .unwrap_or_else(|e| format!("Cannot prepare updates: {e}")),
            edit_snapshot: Some(session.edit.review_snapshot()),
            transaction_generation: tab.transaction_generation,
        };
        self.editor
            .open_read_only(review.editor_session_id, &review.sql);
        self.overlay = Some(Overlay::RelationTransactionConfirm(review));
        Vec::new()
    }

    pub(super) fn resolve_result_review(
        &mut self,
        review: TransactionReviewState,
        choice: TransactionExitChoice,
    ) -> Vec<Command> {
        let id = review.tab_id;
        let Some(index) = self.tabs.iter().position(|tab| tab.id() == id) else {
            return Vec::new();
        };
        let Some(tab) = self.tabs[index].as_console() else {
            return Vec::new();
        };
        if choice == TransactionExitChoice::Cancel {
            if let Some(prompt) = review.prompt {
                self.cancel_deferred(prompt.intent);
            }
            return Vec::new();
        }
        let Some(session) = tab.result_edit.as_ref() else {
            return Vec::new();
        };
        if tab.transaction_generation != review.transaction_generation
            || tab.result_write.is_some()
            || !matches!(session.edit.mode, RelationGridMode::Browse)
            || Some(session.edit.review_snapshot()) != review.edit_snapshot
        {
            self.notify_warning("Result set", "The result changed. Review the changes again");
            return Vec::new();
        }
        if choice == TransactionExitChoice::Rollback {
            self.tabs[index]
                .as_console_mut()
                .unwrap()
                .result_edit
                .as_mut()
                .unwrap()
                .edit
                .discard_changes();
            return review
                .prompt
                .map(|prompt| self.continue_deferred(prompt.intent))
                .unwrap_or_default();
        }
        if choice != TransactionExitChoice::Commit
            || self.profile_operation_blocks_database_commands()
            || self.resolving_deferred.is_some()
        {
            return Vec::new();
        }
        let requests = (|| {
            let profile = self.result_profile(tab)?;
            let draft = &tab.last_execution.as_ref().ok_or(STALE)?.draft;
            if tab
                .displayed_result_page()
                .and_then(|(page, _)| page.stats.edit.as_deref())
                != Some(session.metadata())
                || session.review_sql()? != review.sql
            {
                return Err(STALE.to_owned());
            }
            session.requests(
                id,
                tab.generation,
                tab.transaction_generation + 1,
                draft.connection,
                &draft.target,
                &profile.catalog_scope,
            )
        })();
        let requests = match requests {
            Ok(requests) => requests,
            Err(reason) => {
                self.notify_warning("Result set", reason);
                return Vec::new();
            }
        };
        let Some(first) = requests.first().cloned() else {
            return Vec::new();
        };
        let tab = self.tabs[index].as_console_mut().unwrap();
        tab.transaction_generation += 1;
        tab.result_write = Some(ResultWrite::Updating);
        let edit = &mut tab.result_edit.as_mut().unwrap().edit;
        edit.mode = RelationGridMode::Busy;
        edit.pending_save = requests.into();
        self.resolving_deferred = review.prompt;
        vec![Command::RelationMutation { request: first }]
    }

    pub(super) fn result_mutation_finished(
        &mut self,
        request: RelationMutationRequest,
        result: Result<MutationResult, String>,
    ) -> Vec<Command> {
        let tab_id = request.tab_id;
        let generation = request.edit_generation;
        let connection = request.connection;
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console_mut)
        else {
            return Vec::new();
        };
        if !tab.write_matches(generation, connection)
            || tab.generation != request.tab_generation
            || tab.result_write != Some(ResultWrite::Updating)
        {
            return Vec::new();
        }
        let Some(session) = tab.result_edit.as_mut() else {
            return Vec::new();
        };
        let queue = &mut session.edit.pending_save;
        if queue.front() != Some(&request) {
            return Vec::new();
        }
        if !matches!(result, Ok(MutationResult::Updated { .. })) {
            queue.clear();
            tab.result_write = Some(ResultWrite::RollingBack);
            self.notify_error(
                "Result set",
                result
                    .err()
                    .unwrap_or_else(|| "Unexpected update result".into()),
            );
            return vec![Command::RelationRollback {
                tab_id,
                generation,
                connection,
            }];
        }
        // Never overwrite a projected row with the full RETURNING * record.
        queue.pop_front();
        if let Some(next) = queue.front() {
            return vec![Command::RelationMutation {
                request: next.clone(),
            }];
        }
        tab.result_write = Some(ResultWrite::Committing);
        vec![Command::RelationCommit {
            tab_id,
            generation,
            connection,
        }]
    }

    pub(super) fn grid_transaction_finished(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        connection: ConnectionIdentity,
        phase: ResultWrite,
        error: Option<(String, bool)>,
    ) -> Vec<Command> {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.id() == tab_id)
            .and_then(WorkspaceTab::as_console_mut)
        else {
            return self.relation_transaction_finished(
                tab_id,
                generation,
                connection,
                error.is_none(),
                error,
            );
        };
        if !tab.write_matches(generation, connection) || tab.result_write != Some(phase) {
            return Vec::new();
        }
        tab.result_write = None;
        let deferred = self
            .resolving_deferred
            .take_if(|prompt| prompt.target == DeferredTransactionTarget::Relation(tab_id));
        if let Some(session) = tab.result_edit.as_mut() {
            session.edit.pending_save.clear();
            session.edit.mode = RelationGridMode::Browse;
        }
        if let Some((message, unknown)) = error {
            if unknown {
                tab.result_edit = None;
                tab.outcome = None;
                tab.grid.selection_anchor = None;
                tab.derived = None;
                tab.query_status = QueryStatus::OutcomeUnknown;
                tab.query.capability = unavailable_sql_filter_after_unsuccessful_execution();
                self.notify_error(
                    "Result set",
                    format!(
                        "Transaction outcome unknown. Reconnect and run the query again. {message}"
                    ),
                );
            } else {
                self.notify_error("Result set", message);
            }
            return Vec::new();
        }
        if phase != ResultWrite::Committing {
            return Vec::new();
        }
        tab.result_edit = None;
        tab.outcome = None;
        if let Some(prompt) = deferred {
            tab.grid.selection_anchor = None;
            tab.derived = None;
            self.notify_success("Result set", "Changes committed");
            return self.continue_deferred(prompt.intent);
        }
        let commands = tab.reload_result_page(false);
        self.notify_success("Result set", "Changes committed");
        commands
    }
}

#[cfg(test)]
mod tests;
