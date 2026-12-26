use super::*;

impl App {
    pub(super) fn transaction_needs_exit(&self, console_id: Uuid) -> bool {
        self.tabs
            .iter()
            .find(|tab| tab.id() == console_id)
            .and_then(WorkspaceTab::as_console)
            .is_some_and(|tab| tab.transaction_state != TransactionState::Idle)
    }

    pub(super) fn mongo_transaction_needs_exit(
        tab: &crate::model::mongodb_console::MongoConsoleTab,
    ) -> bool {
        matches!(
            tab.transaction,
            crate::model::mongodb_console::MongoConsoleTransactionState::Starting
                | crate::model::mongodb_console::MongoConsoleTransactionState::Active
                | crate::model::mongodb_console::MongoConsoleTransactionState::Committing
                | crate::model::mongodb_console::MongoConsoleTransactionState::Aborting
                | crate::model::mongodb_console::MongoConsoleTransactionState::OutcomeUnknown
        )
    }

    pub(super) fn profile_exit_check(&self, profile_id: Uuid) -> WorkspaceExitCheck {
        let profile_identities = self
            .sessions
            .identities_for_profile(profile_id)
            .into_iter()
            .collect::<HashSet<_>>();
        if self.tabs.iter().any(|tab| {
            tab.as_console().is_some_and(|tab| {
                (tab.execution_target
                    .as_ref()
                    .is_some_and(|target| target.profile_id == profile_id)
                    || tab.execution_connection.is_some_and(|identity| profile_identities.contains(&identity)))
                    && tab.query_status.is_running()
            }) || matches!(tab, WorkspaceTab::Relation(relation) if relation.descriptor.key.profile_id == profile_id
                && (matches!(relation.data, RelationLoad::Loading { .. })
                    || matches!(relation.ddl, RelationLoad::Loading { .. })))
        }) {
            return WorkspaceExitCheck::Running;
        }
        if self.tabs.iter().any(|tab| {
            matches!(tab, WorkspaceTab::Sql(console) if console.has_result_changes()
                && console.execution_target.as_ref().is_some_and(|target| target.profile_id == profile_id))
            || matches!(tab, WorkspaceTab::Relation(relation)
            if relation.descriptor.key.profile_id == profile_id
                && (relation.transaction_state != TransactionState::Idle
                    || relation.edit.as_ref().is_some_and(|edit| {
                        edit.rows.iter().any(|row| !matches!(
                            row.state,
                            crate::model::relation_edit::EditableRowState::Clean
                        ))
                    })))
        }) {
            return WorkspaceExitCheck::RelationTransaction;
        }
        let ids = self
            .tabs
            .iter()
            .filter(|tab| {
                tab.as_console().is_some_and(|console| {
                    console
                        .execution_target
                        .as_ref()
                        .is_some_and(|target| target.profile_id == profile_id)
                        && self.transaction_needs_exit(console.id)
                })
            })
            .map(WorkspaceTab::id)
            .collect::<Vec<_>>();
        if ids.is_empty() {
            WorkspaceExitCheck::Ready
        } else {
            WorkspaceExitCheck::ConsoleTransactions(ids)
        }
    }

    pub(super) fn profile_has_running_work(&self, profile_id: Uuid) -> bool {
        self.tabs.iter().any(|tab| {
            tab.as_console().is_some_and(|console| {
                console.query_status.is_running()
                    && console
                        .execution_target
                        .as_ref()
                        .is_some_and(|target| target.profile_id == profile_id)
            }) || matches!(tab, WorkspaceTab::Relation(relation)
                if relation.descriptor.key.profile_id == profile_id
                    && (matches!(relation.data, RelationLoad::Loading { .. })
                        || matches!(relation.ddl, RelationLoad::Loading { .. })))
        })
    }

    pub fn transaction_menu_availability(&self) -> [(bool, &'static str); 4] {
        let Some(tab) = self.active_console_opt() else {
            return [
                (false, " (no SQL console)"),
                (false, " (no SQL console)"),
                (false, " (no SQL console)"),
                (true, ""),
            ];
        };
        if tab.query_status.is_running() {
            return [
                (false, " (query running)"),
                (false, " (query running)"),
                (false, " (query running)"),
                (true, ""),
            ];
        }
        if self.is_tidb_target(tab.execution_target.as_ref()) {
            return [
                (true, ""),
                (false, " (TiDB manual transactions unavailable)"),
                (false, " (no active transaction)"),
                (true, ""),
            ];
        }
        match (tab.transaction_mode, tab.transaction_state) {
            (TransactionMode::Auto, TransactionState::Idle) => [
                (true, ""),
                (true, ""),
                (false, " (no active transaction)"),
                (true, ""),
            ],
            (TransactionMode::Manual, TransactionState::Idle) => [
                (true, ""),
                (true, ""),
                (false, " (no active transaction)"),
                (true, ""),
            ],
            (_, TransactionState::OutcomeUnknown) => [
                (false, " (outcome unknown)"),
                (false, " (outcome unknown)"),
                (true, ""),
                (true, ""),
            ],
            (TransactionMode::Manual, TransactionState::Aborted) => [
                (false, " (aborted transaction)"),
                (true, ""),
                (true, ""),
                (true, ""),
            ],
            (TransactionMode::Manual, _) => [(true, ""), (true, ""), (true, ""), (true, "")],
            (TransactionMode::Auto, _) => [
                (false, " (transaction active)"),
                (false, " (transaction active)"),
                (true, ""),
                (true, ""),
            ],
        }
    }

    pub(super) fn workspace_exit_check(&self) -> WorkspaceExitCheck {
        if self.catalog_editor.as_ref().is_some_and(|editor| {
            matches!(
                editor.operation,
                Some(crate::model::catalog_editor::CatalogEditorOperation::Applying { .. })
            )
        }) {
            return WorkspaceExitCheck::Running;
        }
        if self.tabs.iter().any(|tab| {
            tab.as_console()
                .is_some_and(|tab| tab.query_status.is_running())
                || matches!(tab, WorkspaceTab::Relation(relation) if matches!(
                    relation.data,
                    RelationLoad::Loading { .. }
                ) || matches!(relation.ddl, RelationLoad::Loading { .. }))
        }) {
            return WorkspaceExitCheck::Running;
        }
        if self.tabs.iter().any(|tab| {
            matches!(tab, WorkspaceTab::Relation(relation)
            if relation.transaction_state != TransactionState::Idle
                || relation.edit.as_ref().is_some_and(|edit| {
                    edit.rows.iter().any(|row| !matches!(
                        row.state,
                        crate::model::relation_edit::EditableRowState::Clean
                    ))
                }))
        }) {
            return WorkspaceExitCheck::RelationTransaction;
        }
        let ids = self
            .tabs
            .iter()
            .filter(|tab| {
                self.transaction_needs_exit(tab.id())
                    || matches!(tab, WorkspaceTab::MongoConsole(console) if Self::mongo_transaction_needs_exit(console))
            })
            .map(WorkspaceTab::id)
            .collect::<Vec<_>>();
        if ids.is_empty() {
            WorkspaceExitCheck::Ready
        } else {
            WorkspaceExitCheck::ConsoleTransactions(ids)
        }
    }

    pub(super) fn defer_intent<I>(&mut self, intent: DeferredIntent, console_ids: I) -> Vec<Command>
    where
        I: IntoIterator<Item = Uuid>,
    {
        for console_id in console_ids {
            let Some(tab) = self
                .tabs
                .iter()
                .find(|tab| tab.id() == console_id)
                .and_then(WorkspaceTab::as_console)
            else {
                continue;
            };
            self.deferred.push(DeferredTransactionPrompt {
                target: DeferredTransactionTarget::Console(console_id),
                transaction_generation: tab.transaction_generation,
                intent,
            });
        }
        self.show_next_deferred();
        Vec::new()
    }

    pub(super) fn defer_mongo_transaction(
        &mut self,
        intent: DeferredIntent,
        console_id: Uuid,
    ) -> Vec<Command> {
        let Some(WorkspaceTab::MongoConsole(tab)) =
            self.tabs.iter().find(|tab| tab.id() == console_id)
        else {
            return Vec::new();
        };
        let prompt = DeferredTransactionPrompt {
            target: DeferredTransactionTarget::MongoConsole(console_id),
            transaction_generation: tab.transaction_generation,
            intent,
        };
        if self.overlay.is_some() || self.resolving_deferred.is_some() {
            self.deferred.push(prompt);
        } else {
            self.overlay = Some(Overlay::TransactionExitConfirm {
                prompt,
                choice: if tab.transaction
                    == crate::model::mongodb_console::MongoConsoleTransactionState::OutcomeUnknown
                {
                    TransactionExitChoice::Abandon
                } else {
                    TransactionExitChoice::Commit
                },
            });
        }
        Vec::new()
    }

    pub(super) fn open_transaction_control(&mut self) -> Vec<Command> {
        if let Some(tab_id) = self.tabs.get(self.active_tab).map(WorkspaceTab::id)
            && matches!(
                self.tabs.get(self.active_tab),
                Some(WorkspaceTab::Relation(_))
            )
        {
            return self.open_relation_transaction_control(tab_id, DeferredIntent::Stay);
        }
        if let Some(tab) = self.active_console_opt() {
            if tab.has_result_changes() {
                return self.open_result_review(tab.id, DeferredIntent::Stay);
            }
            if self.focus == Focus::Results
                && tab.result_view == ResultView::Data
                && tab.result_edit.is_some()
            {
                self.notify_info("Result set", "No pending changes");
                return Vec::new();
            }
        }
        self.open_console_transaction_control()
    }

    fn open_console_transaction_control(&mut self) -> Vec<Command> {
        let Some(tab) = self.active_console_opt() else {
            return Vec::new();
        };
        if tab.transaction_mode != TransactionMode::Manual
            || tab.transaction_state == TransactionState::Idle
        {
            self.notify_warning("Transaction", "No active manual transaction");
            return Vec::new();
        }
        if tab.query_status.is_running() {
            self.notify_warning(
                "Transaction",
                "Wait for the query to finish or cancel it before resolving",
            );
            return Vec::new();
        }
        self.defer_intent(DeferredIntent::Stay, [tab.id])
    }

    pub(super) fn open_relation_transaction_control(
        &mut self,
        tab_id: Uuid,
        _intent: DeferredIntent,
    ) -> Vec<Command> {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.iter().find(|tab| tab.id() == tab_id)
        else {
            return Vec::new();
        };
        if tab
            .edit
            .as_ref()
            .is_some_and(|edit| edit.pending_mongodb_delete.is_some())
        {
            self.notify_warning("Relation", "Wait for the document deletion to finish");
            return Vec::new();
        }
        let has_dirty_rows = tab.edit.as_ref().is_some_and(|edit| {
            edit.rows.iter().any(|row| {
                !matches!(
                    row.state,
                    crate::model::relation_edit::EditableRowState::Clean
                )
            })
        });
        if tab.transaction_state == TransactionState::Idle && !has_dirty_rows {
            return Vec::new();
        }
        let is_mongodb = self.profiles.iter().any(|profile| {
            profile.id == tab.descriptor.key.profile_id && profile.kind == DatabaseKind::MongoDb
        });
        let sql = if is_mongodb {
            self.plan_mongo_document_deletions(tab)
                .and_then(|deletions| {
                    let Some(deletions) = deletions else {
                        return Ok(String::new());
                    };
                    let command = crate::db::mongodb::mutation::delete_documents_command(
                        deletions
                            .namespace
                            .collection
                            .as_deref()
                            .unwrap_or_default(),
                        &deletions.documents,
                    )
                    .map_err(|error| error.message)?;
                    serde_json::to_string_pretty(
                        &mongodb::bson::Bson::Document(command).into_canonical_extjson(),
                    )
                    .map_err(|error| error.to_string())
                })
                .unwrap_or_else(|message| format!("Cannot prepare MongoDB deletion: {message}"))
        } else if tab.transaction_state == TransactionState::Idle {
            let snapshot = match &tab.data {
                RelationLoad::Ready(snapshot) => Some(snapshot),
                RelationLoad::Loading { previous, .. }
                | RelationLoad::Failed { previous, .. }
                | RelationLoad::Cancelled { previous } => previous.as_ref(),
                RelationLoad::Empty => None,
            };
            snapshot
                .and_then(|snapshot| snapshot.value.result.result_sets.last())
                .zip(tab.edit.as_ref())
                .map(|(result, edit)| {
                    let columns = result
                        .columns
                        .iter()
                        .map(|column| column.name.clone())
                        .collect::<Vec<_>>();
                    let primary_key_columns = match &tab.ddl {
                        RelationLoad::Ready(ddl) => {
                            crate::db::mutation::metadata_fingerprint(&ddl.value).primary_key
                        }
                        _ => Vec::new(),
                    };
                    crate::model::relation_review::preview_sql_for_relation(
                        edit,
                        &tab.descriptor.qualified_name,
                        self.profiles
                            .iter()
                            .find(|profile| profile.id == tab.descriptor.key.profile_id)
                            .map(|profile| profile.kind)
                            .unwrap_or(DatabaseKind::Sqlite),
                        &columns,
                        &primary_key_columns,
                    )
                })
                .unwrap_or_default()
        } else {
            tab.transaction_review_sql.clone().unwrap_or_default()
        };
        let review = crate::model::transaction_review::TransactionReviewState {
            target: self.review_target(tab_id),
            summary: self.relation_review_summary(tab),
            tab_id,
            prompt: (_intent != DeferredIntent::Stay).then_some(DeferredTransactionPrompt {
                target: DeferredTransactionTarget::Relation(tab_id),
                transaction_generation: tab.transaction_generation,
                intent: _intent,
            }),
            focus: Default::default(),
            editor_session_id: Uuid::new_v4(),
            dialect: self
                .profiles
                .iter()
                .find(|profile| profile.id == tab.descriptor.key.profile_id)
                .map(|profile| match profile.kind {
                    DatabaseKind::Postgres | DatabaseKind::CockroachDb => SqlDialect::Postgres,
                    DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb => {
                        SqlDialect::MySql
                    }
                    DatabaseKind::Sqlite => SqlDialect::Sqlite,
                    DatabaseKind::SqlServer => SqlDialect::SqlServer,
                    _ => SqlDialect::Generic,
                })
                .unwrap_or(SqlDialect::Generic),
            sql,
            edit_snapshot: tab.edit.as_ref().map(RelationEditSession::review_snapshot),
            transaction_generation: tab.transaction_generation,
        };
        self.editor
            .open_read_only(review.editor_session_id, &review.sql);
        self.overlay = Some(Overlay::RelationTransactionConfirm(review));
        Vec::new()
    }

    pub fn review_preview_session_id(&self) -> Option<Uuid> {
        match &self.overlay {
            Some(Overlay::RelationTransactionConfirm(review)) => Some(review.editor_session_id),
            _ => None,
        }
    }

    pub fn review_preview_has_pending_interaction(&self) -> bool {
        self.review_preview_session_id()
            .is_some_and(|id| self.editor.has_pending_interaction(id))
    }

    pub(super) fn change_transaction_review_focus(&mut self, previous: bool) {
        let Some(Overlay::RelationTransactionConfirm(review)) = self.overlay.as_mut() else {
            return;
        };
        review.focus = if previous {
            review.focus.previous()
        } else {
            review.focus.next()
        };
        if review.focus != crate::model::transaction_review::TransactionReviewFocus::SqlPreview {
            let _ = self.editor.reset_interaction(review.editor_session_id);
        }
    }

    pub(super) fn move_transaction_review_button(&mut self, delta: isize) {
        let Some(Overlay::RelationTransactionConfirm(review)) = self.overlay.as_mut() else {
            return;
        };
        if review.focus == crate::model::transaction_review::TransactionReviewFocus::SqlPreview {
            return;
        }
        review.focus = match (review.focus, delta.signum()) {
            (crate::model::transaction_review::TransactionReviewFocus::Commit, -1) => {
                crate::model::transaction_review::TransactionReviewFocus::Cancel
            }
            (crate::model::transaction_review::TransactionReviewFocus::Rollback, -1) => {
                crate::model::transaction_review::TransactionReviewFocus::Commit
            }
            (crate::model::transaction_review::TransactionReviewFocus::Cancel, -1) => {
                crate::model::transaction_review::TransactionReviewFocus::Rollback
            }
            (crate::model::transaction_review::TransactionReviewFocus::Commit, 1) => {
                crate::model::transaction_review::TransactionReviewFocus::Rollback
            }
            (crate::model::transaction_review::TransactionReviewFocus::Rollback, 1) => {
                crate::model::transaction_review::TransactionReviewFocus::Cancel
            }
            (crate::model::transaction_review::TransactionReviewFocus::Cancel, 1) => {
                crate::model::transaction_review::TransactionReviewFocus::Commit
            }
            (focus, _) => focus,
        };
    }

    pub fn transaction_review_snapshot(
        &self,
        viewport: EditorViewport,
    ) -> Result<EditorRenderSnapshot, EditorError> {
        let Some(Overlay::RelationTransactionConfirm(review)) = &self.overlay else {
            return Err(EditorError::MissingSession(Uuid::nil()));
        };
        self.editor.render_snapshot_with_dialect_and_statement(
            review.editor_session_id,
            viewport,
            review.dialect,
            None,
        )
    }

    pub(super) fn review_target(
        &self,
        id: Uuid,
    ) -> Option<Box<crate::model::transaction_review::ReviewTarget>> {
        let owner = self.tabs.iter().find(|tab| tab.id() == id)?;
        let (target, connection, generation, relation, metadata) = match owner {
            WorkspaceTab::Sql(tab) => (
                tab.execution_target.clone()?,
                tab.execution_connection,
                tab.generation,
                None,
                None,
            ),
            WorkspaceTab::Relation(tab) => {
                let profile = self
                    .profiles
                    .iter()
                    .find(|p| p.id == tab.descriptor.key.profile_id)?;
                let connection = crate::model::relation::relation_snapshot(&tab.data)
                    .map(|s| s.attribution.connection);
                let target = relation_execution_target(tab, profile)
                    .unwrap_or_else(|| ExecutionTarget::from_profile(profile));
                let metadata = match &tab.ddl {
                    RelationLoad::Ready(ddl) => {
                        let fingerprint = crate::db::mutation::metadata_fingerprint(&ddl.value);
                        let columns = fingerprint
                            .columns
                            .iter()
                            .map(|c| c.0.clone())
                            .collect::<Vec<_>>();
                        let generated = crate::db::relation_plan::generated_columns(
                            &ddl.value,
                            profile.kind,
                            &columns,
                        );
                        Some((fingerprint, generated))
                    }
                    _ => None,
                };
                (
                    target,
                    connection,
                    tab.generation,
                    Some(tab.descriptor.key.clone()),
                    metadata,
                )
            }
            _ => return None,
        };
        let profile = self.profiles.iter().find(|p| p.id == target.profile_id)?;
        Some(Box::new(crate::model::transaction_review::ReviewTarget {
            target,
            connection,
            generation,
            relation,
            metadata,
            environment: profile.environment,
            read_only: profile.read_only,
            kind: profile.kind,
        }))
    }

    fn relation_review_summary(&self, tab: &RelationTab) -> Vec<String> {
        use crate::model::relation_edit::EditableRowState;
        let Some(edit) = tab.edit.as_ref() else {
            return vec![];
        };
        let (mut inserts, mut updates, mut deletes, mut conflicts) = (0, 0, 0, 0);
        for row in &edit.rows {
            match row.state {
                EditableRowState::Updated { .. } => updates += 1,
                EditableRowState::InsertDraft | EditableRowState::Inserted => inserts += 1,
                EditableRowState::Deleted => deletes += 1,
                EditableRowState::Conflict { .. } => conflicts += 1,
                EditableRowState::Clean => {}
            }
        }
        let mut plan = format!("Plan  +{inserts}  ~{updates}  -{deletes}");
        if conflicts > 0 {
            plan.push_str(&format!("  {conflicts} conflicts"));
        }
        let mut warnings = vec![];
        if let RelationLoad::Ready(ddl) = &tab.ddl {
            let keys = crate::db::mutation::metadata_fingerprint(&ddl.value).primary_key;
            if !keys.is_empty() {
                plan.push_str(&format!(" · Key: {}", keys.join(", ")));
            }
            if let Some(set) = crate::model::relation::relation_snapshot(&tab.data)
                .and_then(|s| s.value.result.result_sets.last())
                && let Some(profile) = self
                    .profiles
                    .iter()
                    .find(|p| p.id == tab.descriptor.key.profile_id)
            {
                let names = set
                    .columns
                    .iter()
                    .map(|c| c.name.clone())
                    .collect::<Vec<_>>();
                warnings = crate::model::relation_review::insert_warnings(
                    edit,
                    &ddl.value,
                    profile.kind,
                    &names,
                );
            }
        } else if updates + deletes > 0 {
            plan.push_str(" · Key not loaded");
        }
        let mut summary = vec![plan];
        summary.extend(warnings);
        summary
    }

    pub(super) fn resolve_relation_review(
        &mut self,
        choice: TransactionExitChoice,
    ) -> Vec<Command> {
        let Some(Overlay::RelationTransactionConfirm(review)) = self.overlay.take() else {
            return Vec::new();
        };
        self.editor.close_console(review.editor_session_id);
        if choice == TransactionExitChoice::Commit
            && (review.target != self.review_target(review.tab_id)
                || review
                    .target
                    .as_ref()
                    .is_some_and(|target| target.read_only))
        {
            if let Some(prompt) = review.prompt {
                self.cancel_deferred(prompt.intent);
            }
            self.notify_warning("Transaction review", "Write blocked. The target, schema or permissions changed, or the connection is read-only. Review again.");
            return Vec::new();
        }
        if self
            .tabs
            .iter()
            .any(|tab| matches!(tab, WorkspaceTab::Sql(tab) if tab.id == review.tab_id))
        {
            return self.resolve_result_review(review, choice);
        }
        let current = self.tabs.iter().find_map(|tab| match tab {
            WorkspaceTab::Relation(tab) if tab.id == review.tab_id => Some(tab),
            _ => None,
        });
        if choice != TransactionExitChoice::Cancel
            && current.is_none_or(|tab| {
                tab.transaction_generation != review.transaction_generation
                    || (choice == TransactionExitChoice::Commit
                        && tab.edit.as_ref().map(RelationEditSession::review_snapshot)
                            != review.edit_snapshot)
            })
        {
            if let Some(prompt) = review.prompt {
                self.cancel_deferred(prompt.intent);
            }
            self.notify_warning(
                "Relation",
                "The reviewed edits changed; review the changes again before committing",
            );
            return Vec::new();
        }
        if current.is_some_and(|tab| tab.transaction_state == TransactionState::OutcomeUnknown) {
            // The second action explicitly abandons local state. A rollback can
            // no longer establish what the server did.
            if choice == TransactionExitChoice::Rollback || choice == TransactionExitChoice::Abandon
            {
                if let Some(WorkspaceTab::Relation(tab)) =
                    self.tabs.iter_mut().find(|tab| tab.id() == review.tab_id)
                {
                    tab.transaction_state = TransactionState::Idle;
                    tab.transaction_snapshot = None;
                    tab.transaction_review_sql = None;
                    tab.transaction_generation = tab.transaction_generation.saturating_add(1);
                    if let Some(edit) = tab.edit.as_mut() {
                        edit.discard_changes();
                    }
                    tab.stale_native_identity = true;
                }
                return review
                    .prompt
                    .map(|prompt| self.continue_deferred(prompt.intent))
                    .unwrap_or_default();
            }
            return Vec::new();
        }
        let commands = match choice {
            TransactionExitChoice::Commit => {
                self.relation_commit_for_tab(true, Some(review.tab_id))
            }
            TransactionExitChoice::Rollback => {
                self.relation_commit_for_tab(false, Some(review.tab_id))
            }
            _ => Vec::new(),
        };
        self.finish_relation_deferred(review.prompt, choice, commands)
    }

    fn show_next_deferred(&mut self) {
        if self.overlay.is_some() {
            return;
        }
        let Some(prompt) = self.deferred.pop() else {
            return;
        };
        let choice = match prompt.target {
            DeferredTransactionTarget::Console(console_id) => self
                .tabs
                .iter()
                .find(|tab| tab.id() == console_id)
                .and_then(WorkspaceTab::as_console)
                .filter(|tab| tab.transaction_state == TransactionState::OutcomeUnknown)
                .map_or(TransactionExitChoice::Rollback, |_| {
                    TransactionExitChoice::Abandon
                }),
                DeferredTransactionTarget::MongoConsole(console_id) => {
                    if self.tabs.iter().find(|tab| tab.id() == console_id).is_some_and(
                        |tab| matches!(tab, WorkspaceTab::MongoConsole(tab) if tab.transaction == crate::model::mongodb_console::MongoConsoleTransactionState::OutcomeUnknown),
                    ) {
                        TransactionExitChoice::Abandon
                    } else {
                        TransactionExitChoice::Commit
                    }
                }
            DeferredTransactionTarget::Relation(_) => TransactionExitChoice::Cancel,
        };
        self.overlay = Some(Overlay::TransactionExitConfirm { prompt, choice });
    }

    pub(super) fn resolve_transaction_exit(
        &mut self,
        choice: TransactionExitChoice,
    ) -> Vec<Command> {
        let Some(Overlay::TransactionExitConfirm { prompt, .. }) = self.overlay.take() else {
            return Vec::new();
        };
        if let DeferredTransactionTarget::MongoConsole(console_id) = prompt.target {
            return self.resolve_mongo_transaction_exit(prompt, console_id, choice);
        }
        let DeferredTransactionTarget::Console(console_id) = prompt.target else {
            self.overlay = Some(Overlay::TransactionExitConfirm { prompt, choice });
            return Vec::new();
        };
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == console_id)
            .and_then(WorkspaceTab::as_console)
        else {
            self.show_next_deferred();
            return self.replay_deferred(prompt.intent);
        };
        if tab.transaction_generation != prompt.transaction_generation {
            self.notify_info("Transaction", "Stale transaction exit prompt discarded");
            self.show_next_deferred();
            return Vec::new();
        }
        if choice == TransactionExitChoice::Cancel {
            let intent = prompt.intent;
            self.deferred
                .prompts
                .retain(|queued| queued.intent != intent);
            if let DeferredIntent::DeleteConsole {
                id,
                return_to_manager: true,
            } = intent
            {
                self.overlay = Some(Overlay::SqlEditorList(
                    crate::model::sql_editor_list::SqlEditorListState::new(Some(id)),
                ));
            }
            return Vec::new();
        }
        if tab.query_status.is_running() {
            self.overlay = Some(Overlay::TransactionExitConfirm {
                prompt,
                choice: TransactionExitChoice::Rollback,
            });
            self.notify_warning(
                "Transaction",
                "Wait for the query to finish or cancel it before resolving",
            );
            return Vec::new();
        }
        if tab.transaction_state == TransactionState::OutcomeUnknown {
            if let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|tab| tab.id() == console_id)
                .and_then(WorkspaceTab::as_console_mut)
            {
                tab.transaction_state = TransactionState::Idle;
                tab.transaction_generation = tab.transaction_generation.saturating_add(1);
                append_console_output_to_editor(
                    &mut self.editor,
                    tab,
                    OutputEntry::plain(
                        OutputKind::Info,
                        "Transaction outcome is unknown; local state abandoned",
                    ),
                );
            }
            return self.replay_deferred(prompt.intent);
        }
        if choice == TransactionExitChoice::Commit
            && tab.transaction_state == TransactionState::Aborted
        {
            self.overlay = Some(Overlay::TransactionExitConfirm {
                prompt,
                choice: TransactionExitChoice::Rollback,
            });
            self.notify_warning(
                "Transaction",
                "COMMIT is unavailable for an aborted transaction",
            );
            return Vec::new();
        }
        let commit = choice == TransactionExitChoice::Commit;
        let connection = match tab.execution_connection {
            Some(owner) => self.session_is_connected(owner).then_some(owner),
            None => self.database_command_identity().filter(|owner| {
                tab.execution_target
                    .as_ref()
                    .is_none_or(|target| target.profile_id == owner.profile_id)
            }),
        };
        let Some(connection) = connection else {
            self.overlay = Some(Overlay::TransactionExitConfirm { prompt, choice });
            return Vec::new();
        };
        let tab = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == console_id)
            .and_then(WorkspaceTab::as_console_mut)
            .unwrap();
        let event = if commit {
            TransactionEvent::Commit
        } else {
            TransactionEvent::Rollback
        };
        let Ok(next) = transaction::transition(tab_snapshot(tab), event) else {
            self.overlay = Some(Overlay::TransactionExitConfirm { prompt, choice });
            return Vec::new();
        };
        tab.generation = tab.generation.saturating_add(1);
        let query_generation = tab.generation;
        let transaction_generation = tab.transaction_generation;
        apply_transaction_snapshot(tab, next);
        if let Some(label) = tab.execution_target.as_ref().map(console_target_label) {
            let statement = if commit { "commit;" } else { "rollback;" };
            let timestamp = now_timestamp();
            append_console_output_to_editor(
                &mut self.editor,
                tab,
                format_sql_output_entry(OutputKind::Success, &timestamp, &label, statement),
            );
        }
        tab.result_view = ResultView::Output;
        self.transaction_op_started_at = Some((console_id, Instant::now()));
        self.resolving_deferred = Some(prompt);
        if commit {
            vec![Command::ManualCommit {
                connection,
                tab_id: console_id,
                query_generation,
                transaction_generation,
            }]
        } else {
            vec![Command::ManualRollback {
                connection,
                tab_id: console_id,
                query_generation,
                transaction_generation,
            }]
        }
    }

    fn resolve_mongo_transaction_exit(
        &mut self,
        prompt: DeferredTransactionPrompt,
        console_id: Uuid,
        choice: TransactionExitChoice,
    ) -> Vec<Command> {
        let Some(WorkspaceTab::MongoConsole(tab)) =
            self.tabs.iter().find(|tab| tab.id() == console_id)
        else {
            self.show_next_deferred();
            return self.replay_deferred(prompt.intent);
        };
        if tab.transaction_generation != prompt.transaction_generation {
            self.notify_info(
                "Mongo transaction",
                "Stale transaction exit prompt discarded",
            );
            self.show_next_deferred();
            return Vec::new();
        }
        if choice == TransactionExitChoice::Cancel {
            self.overlay = None;
            return Vec::new();
        }
        let choice = if choice == TransactionExitChoice::Commit {
            TransactionExitChoice::Rollback
        } else {
            choice
        };
        if choice == TransactionExitChoice::Commit {
            let state = tab.transaction;
            if matches!(
                state,
                crate::model::mongodb_console::MongoConsoleTransactionState::Active
                    | crate::model::mongodb_console::MongoConsoleTransactionState::Aborted
            ) {
                let generation = prompt.transaction_generation;
                if let Some(WorkspaceTab::MongoConsole(tab)) =
                    self.tabs.iter_mut().find(|tab| tab.id() == console_id)
                {
                    tab.transaction =
                        crate::model::mongodb_console::MongoConsoleTransactionState::Aborting;
                }
                self.resolving_deferred = Some(prompt);
                return vec![Command::MongoTransactionAbort {
                    tab_id: console_id,
                    generation,
                }];
            }
        }
        if choice == TransactionExitChoice::Abandon
            && tab.transaction
                != crate::model::mongodb_console::MongoConsoleTransactionState::OutcomeUnknown
        {
            self.overlay = Some(Overlay::TransactionExitConfirm {
                prompt,
                choice: TransactionExitChoice::Rollback,
            });
            return Vec::new();
        }
        let state = tab.transaction;
        if state == crate::model::mongodb_console::MongoConsoleTransactionState::OutcomeUnknown {
            if choice != TransactionExitChoice::Abandon {
                self.overlay = Some(Overlay::TransactionExitConfirm {
                    prompt,
                    choice: TransactionExitChoice::Abandon,
                });
                return Vec::new();
            }
            if let Some(WorkspaceTab::MongoConsole(tab)) =
                self.tabs.iter_mut().find(|tab| tab.id() == console_id)
            {
                tab.transaction = crate::model::mongodb_console::MongoConsoleTransactionState::Idle;
                tab.transaction_generation = tab.transaction_generation.saturating_add(1);
            }
            return self.replay_deferred(prompt.intent);
        }
        if matches!(
            state,
            crate::model::mongodb_console::MongoConsoleTransactionState::Starting
                | crate::model::mongodb_console::MongoConsoleTransactionState::Committing
                | crate::model::mongodb_console::MongoConsoleTransactionState::Aborting
        ) {
            self.overlay = Some(Overlay::TransactionExitConfirm {
                prompt,
                choice: TransactionExitChoice::Rollback,
            });
            self.notify_warning(
                "Mongo transaction",
                "Wait for the in-flight transaction action to finish",
            );
            return Vec::new();
        }
        if !matches!(
            choice,
            TransactionExitChoice::Commit | TransactionExitChoice::Rollback
        ) {
            self.overlay = Some(Overlay::TransactionExitConfirm {
                prompt,
                choice: TransactionExitChoice::Rollback,
            });
            return Vec::new();
        }
        let generation = prompt.transaction_generation;
        let commit = choice == TransactionExitChoice::Commit
            && state != crate::model::mongodb_console::MongoConsoleTransactionState::Aborted;
        let Some(WorkspaceTab::MongoConsole(tab)) =
            self.tabs.iter_mut().find(|tab| tab.id() == console_id)
        else {
            return Vec::new();
        };
        tab.transaction = if commit {
            crate::model::mongodb_console::MongoConsoleTransactionState::Committing
        } else {
            crate::model::mongodb_console::MongoConsoleTransactionState::Aborting
        };
        self.resolving_deferred = Some(prompt);
        if commit {
            vec![Command::MongoTransactionCommit {
                tab_id: console_id,
                generation,
            }]
        } else {
            vec![Command::MongoTransactionAbort {
                tab_id: console_id,
                generation,
            }]
        }
    }

    pub(super) fn finish_deferred(&mut self, console_id: Uuid) -> Vec<Command> {
        let Some(prompt) = self.resolving_deferred else {
            return Vec::new();
        };
        if prompt.target != DeferredTransactionTarget::Console(console_id)
            && prompt.target != DeferredTransactionTarget::MongoConsole(console_id)
        {
            return Vec::new();
        }
        let prompt = self.resolving_deferred.take().expect("checked above");
        if self
            .deferred
            .prompts
            .front()
            .is_some_and(|next| next.intent == prompt.intent)
        {
            self.show_next_deferred();
            return Vec::new();
        }
        self.replay_deferred(prompt.intent)
    }

    fn finish_relation_deferred(
        &mut self,
        prompt: Option<DeferredTransactionPrompt>,
        choice: TransactionExitChoice,
        commands: Vec<Command>,
    ) -> Vec<Command> {
        let Some(prompt) = prompt else {
            return commands;
        };
        if choice == TransactionExitChoice::Cancel {
            self.cancel_deferred(prompt.intent);
        } else if commands.is_empty() {
            let local_rollback_finished = choice == TransactionExitChoice::Rollback
                && matches!(prompt.target, DeferredTransactionTarget::Relation(_))
                && self.tabs.iter().any(|tab| {
                    matches!(tab, WorkspaceTab::Relation(relation) if Some(relation.id) == match prompt.target {
                        DeferredTransactionTarget::Relation(tab_id) => Some(tab_id),
                        _ => None,
                    }
                    && relation.transaction_state == TransactionState::Idle
                    && relation.edit.as_ref().is_none_or(|edit| {
                        edit.rows.iter().all(|row| matches!(
                            row.state,
                            crate::model::relation_edit::EditableRowState::Clean
                        ))
                    }))
                });
            if local_rollback_finished {
                return self.continue_deferred(prompt.intent);
            }
            let awaiting_metadata = self.tabs.iter().any(|tab| matches!(tab, WorkspaceTab::Relation(r)
                if prompt.target == DeferredTransactionTarget::Relation(r.id) && r.edit.as_ref().is_some_and(|e| e.save_after_metadata_load.is_some())));
            self.resolving_deferred = awaiting_metadata.then_some(prompt);
        } else {
            self.resolving_deferred = Some(prompt);
        }
        commands
    }

    pub(super) fn cancel_deferred(&mut self, intent: DeferredIntent) {
        self.deferred
            .prompts
            .retain(|prompt| prompt.intent != intent);
        if self
            .resolving_deferred
            .is_some_and(|prompt| prompt.intent == intent)
        {
            self.resolving_deferred = None;
        }
    }

    pub(super) fn continue_deferred(&mut self, intent: DeferredIntent) -> Vec<Command> {
        match intent {
            DeferredIntent::Quit => self.update(Action::Quit),
            DeferredIntent::ActivateTab(index) => self.update(Action::ActivateTab(index)),
            DeferredIntent::Stay => Vec::new(),
            _ => self.replay_deferred(intent),
        }
    }

    pub(super) fn retain_failed_deferred(&mut self) {
        if let Some(prompt) = self.resolving_deferred.take() {
            self.deferred.prompts.push_front(prompt);
            self.show_next_deferred();
        }
    }

    pub(super) fn replay_deferred(&mut self, intent: DeferredIntent) -> Vec<Command> {
        match intent {
            DeferredIntent::Stay => Vec::new(),
            DeferredIntent::DeleteConsole {
                id,
                return_to_manager,
            } => {
                self.overlay = if return_to_manager {
                    Some(Overlay::SqlEditorList(
                        crate::model::sql_editor_list::SqlEditorListState {
                            selected_id: Some(id),
                            mode: crate::model::sql_editor_list::SqlEditorListMode::DeleteConfirm {
                                console_id: id,
                            },
                            ..Default::default()
                        },
                    ))
                } else {
                    Some(Overlay::DeleteConsole {
                        console_id: id,
                        focus: crate::model::workspace::DeleteConsoleFocus::Cancel,
                    })
                };
                Vec::new()
            }
            DeferredIntent::CloseConsole => {
                let Some(id) = self.active_console_opt().map(|tab| tab.id) else {
                    return Vec::new();
                };
                self.close_console(id)
            }
            DeferredIntent::CloseTab(id) => self.request_close_tab(id),
            DeferredIntent::CloseOtherTabs(keep) => self.request_close_other_tabs(keep),
            DeferredIntent::SetMode(TransactionMode::Auto) => {
                self.set_transaction_mode(TransactionMode::Auto)
            }
            DeferredIntent::SwitchConnection { profile_id } => {
                self.reconnect_saved_profile(profile_id)
            }
            DeferredIntent::DeleteProfile {
                profile_id,
                request_id,
            } => vec![Command::DeleteProfile {
                request_id,
                profile_id,
            }],
            DeferredIntent::Disconnect { connection } => {
                if self.connection_identity_is_live(connection) {
                    self.request_profile_disconnect(connection.profile_id)
                } else {
                    Vec::new()
                }
            }
            DeferredIntent::Quit => self.update(Action::Quit),
            DeferredIntent::Restart => self.update(Action::RestartForUpdate),
            DeferredIntent::SetMode(TransactionMode::Manual) => {
                self.set_transaction_mode(TransactionMode::Manual)
            }
            DeferredIntent::ActivateTab(index) => self.update(Action::ActivateTab(index)),
        }
    }

    pub(super) fn is_tidb_target(&self, target: Option<&ExecutionTarget>) -> bool {
        target.is_some_and(|target| {
            self.profiles.iter().any(|profile| {
                profile.id == target.profile_id && profile.kind == DatabaseKind::TiDb
            })
        })
    }

    pub(super) fn normalize_tidb_console_mode(&mut self, console_id: Uuid) {
        let reset = self
            .tabs
            .iter()
            .find(|tab| tab.id() == console_id)
            .and_then(WorkspaceTab::as_console)
            .is_some_and(|tab| {
                tab.transaction_state == TransactionState::Idle
                    && tab.transaction_mode == TransactionMode::Manual
                    && self.is_tidb_target(tab.execution_target.as_ref())
            });
        if !reset {
            return;
        }
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == console_id)
            .and_then(WorkspaceTab::as_console_mut)
        {
            tab.transaction_mode = TransactionMode::Auto;
        }
        if let Some(record) = self
            .sql_editors
            .iter_mut()
            .find(|record| record.id == console_id)
        {
            record.transaction_mode = TransactionMode::Auto;
        }
        self.sync_cached_console_state(console_id);
    }

    pub(super) fn set_transaction_mode(&mut self, mode: TransactionMode) -> Vec<Command> {
        if mode == TransactionMode::Manual && self.active_console_is_search_rest() {
            let product = self.search_rest_product(
                self.active_console()
                    .execution_target
                    .as_ref()
                    .unwrap()
                    .profile_id,
            );
            self.notify_warning(
                product,
                format!("{product} does not support manual transactions"),
            );
            return Vec::new();
        }
        if mode == TransactionMode::Manual
            && self
                .active_console_opt()
                .and_then(|tab| tab.execution_target.as_ref())
                .and_then(|target| {
                    self.profiles
                        .iter()
                        .find(|profile| profile.id == target.profile_id)
                })
                .or_else(|| self.active_profile())
                .is_some_and(|profile| profile.kind == DatabaseKind::TiDb)
        {
            self.notify_warning(
                "Transaction",
                "TiDB manual transactions are not implemented",
            );
            return Vec::new();
        }
        let Some(tab) = self.active_console_opt() else {
            return Vec::new();
        };
        if tab.transaction_mode == mode {
            return Vec::new();
        }
        let console_id = tab.id;
        if self.guard_result_changes(console_id) {
            return Vec::new();
        }
        let tab = self.active_console();
        let event = match mode {
            TransactionMode::Manual => TransactionEvent::EnterManual,
            TransactionMode::Auto => TransactionEvent::SetAuto,
        };
        if let Ok(next) = transaction::transition(tab_snapshot(tab), event)
            && let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|tab| tab.id() == console_id)
                .and_then(WorkspaceTab::as_console_mut)
        {
            tab.result_edit = None;
            apply_transaction_snapshot(tab, next);
            append_transaction_mode_notice(&mut self.editor, tab, mode);
            tab.result_view = ResultView::Output;
        }
        Vec::new()
    }

    pub(super) fn take_transaction_op_elapsed(
        &mut self,
        tab_id: Uuid,
        now: Instant,
    ) -> Option<std::time::Duration> {
        self.transaction_op_started_at
            .take()
            .filter(|(id, _)| *id == tab_id)
            .map(|(_, started)| now.duration_since(started))
    }

    pub(super) fn clear_transaction_op_timing(&mut self, tab_id: Uuid) {
        if self
            .transaction_op_started_at
            .as_ref()
            .is_some_and(|(id, _)| *id == tab_id)
        {
            self.transaction_op_started_at = None;
        }
    }

    pub(super) fn transaction_control_for_tab(
        &mut self,
        tab_id: Uuid,
        commit: bool,
    ) -> Vec<Command> {
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console)
        else {
            return Vec::new();
        };
        if tab.transaction_mode != TransactionMode::Manual {
            return Vec::new();
        }
        let event = if commit {
            TransactionEvent::Commit
        } else {
            TransactionEvent::Rollback
        };
        let Ok(next) = transaction::transition(tab_snapshot(tab), event) else {
            return Vec::new();
        };
        let id = tab_id;
        let query_generation = tab.generation.saturating_add(1);
        let transaction_generation = tab.transaction_generation;
        let target_label = tab.execution_target.as_ref().map(console_target_label);
        let connection = tab
            .execution_connection
            .or_else(|| self.database_command_identity());
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == id)
            .and_then(WorkspaceTab::as_console_mut)
        {
            tab.generation = query_generation;
            apply_transaction_snapshot(tab, next);
            if let Some(label) = target_label {
                let statement = if commit { "commit;" } else { "rollback;" };
                let timestamp = now_timestamp();
                append_console_output_to_editor(
                    &mut self.editor,
                    tab,
                    format_sql_output_entry(OutputKind::Success, &timestamp, &label, statement),
                );
            }
            tab.result_view = ResultView::Output;
        }
        self.transaction_op_started_at = Some((id, Instant::now()));
        let Some(connection) = connection else {
            return Vec::new();
        };
        if commit {
            vec![Command::ManualCommit {
                connection,
                tab_id: id,
                query_generation,
                transaction_generation,
            }]
        } else {
            vec![Command::ManualRollback {
                connection,
                tab_id: id,
                query_generation,
                transaction_generation,
            }]
        }
    }

    // The worker only acknowledges cancellation after cancel_and_rollback
    // succeeds. A lost reply must not be treated as a rollback.
    pub(super) fn finish_manual_interruption(
        &mut self,
        tab_id: Uuid,
        interruption: transaction::ManualInterruption,
    ) -> Option<Vec<Command>> {
        let tab = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)?
            .as_console_mut()?;
        let (final_event, status, result, text) = match interruption {
            transaction::ManualInterruption::RolledBack => (
                TransactionEvent::RolledBack,
                QueryStatus::Cancelled,
                ExecutionResult::Cancelled,
                "Query cancelled. Transaction rolled back",
            ),
            transaction::ManualInterruption::OutcomeUnknown => (
                TransactionEvent::OutcomeUnknown,
                QueryStatus::OutcomeUnknown,
                ExecutionResult::OutcomeUnknown,
                "Transaction outcome unknown. Verify before retrying",
            ),
        };
        let rolling_back =
            transaction::transition(tab_snapshot(tab), TransactionEvent::Rollback).ok()?;
        let next = transaction::transition(rolling_back, final_event).ok()?;
        apply_transaction_snapshot(tab, next);
        tab.query_status = status;
        if let Some(last) = tab.last_execution.as_mut() {
            last.result = result;
        }
        let impact = std::mem::replace(
            &mut tab.pending_catalog_change_impact,
            sql::CatalogChangeImpact::None,
        );
        self.append_console_output(
            tab_id,
            OutputEntry::plain(
                if status == QueryStatus::Cancelled {
                    OutputKind::Cancelled
                } else {
                    OutputKind::Error
                },
                text,
            ),
        );
        Some(if status == QueryStatus::OutcomeUnknown {
            self.reconcile_catalog_change(tab_id, impact)
        } else {
            Vec::new()
        })
    }

    pub(super) fn aborts_on_statement_error(&self, connection: ConnectionIdentity) -> bool {
        self.profiles.iter().any(|profile| {
            profile.id == connection.profile_id
                && matches!(
                    profile.kind,
                    DatabaseKind::Postgres | DatabaseKind::CockroachDb
                )
        })
    }

    pub(super) fn manual_matches(
        &self,
        tab_id: Uuid,
        query_generation: u64,
        transaction_generation: u64,
        connection: ConnectionIdentity,
        state: TransactionState,
    ) -> bool {
        self.connection_identity_is_live(connection)
            && self
                .tabs
                .iter()
                .find(|tab| tab.id() == tab_id)
                .and_then(WorkspaceTab::as_console)
                .is_some_and(|tab| {
                    tab.generation == query_generation
                        && tab.transaction_generation == transaction_generation
                        && tab.transaction_state == state
                })
    }
}
