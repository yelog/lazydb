use super::*;
use crate::model::workspace::{ExecutionConfirmation, ExecutionContext};

impl App {
    pub(super) fn run_active_sql(&mut self, full_buffer: bool) -> Vec<Command> {
        let Some(tab_id) = self.active_console_opt().map(|tab| tab.id) else {
            self.notify_warning("Query", "No active SQL console");
            return Vec::new();
        };
        if self.guard_result_changes(tab_id) {
            return Vec::new();
        }
        let history_mode = if self.is_temporary_console(tab_id) {
            crate::config::SqlHistoryMode::Off
        } else {
            self.sql_history.mode
        };
        self.normalize_console_transaction_mode(tab_id);
        let target = self
            .active_console_opt()
            .and_then(|tab| tab.execution_target.clone());
        let sql = self.editor_text(tab_id).unwrap_or_default();
        let dialect = target
            .as_ref()
            .and_then(|target| {
                self.profiles
                    .iter()
                    .find(|profile| profile.id == target.profile_id)
            })
            .map(|profile| SqlDialect::for_database_kind(profile.kind))
            .unwrap_or(SqlDialect::Generic);
        let native_rest = target.as_ref().is_some_and(|target| {
            self.profiles
                .iter()
                .any(|profile| profile.id == target.profile_id && profile.kind.is_search_rest())
        });
        let scope = if full_buffer || native_rest {
            (!sql.trim().is_empty()).then(|| sql::ResolvedScope {
                kind: sql::ScopeKind::FullBuffer,
                source: ScopeSource::Contiguous(sql::TextRange::new(0, sql.len())),
                sql: sql.clone(),
            })
        } else {
            self.editor.current_scope(tab_id, dialect).ok().flatten()
        };
        let Some(scope) = scope else {
            self.notify_warning("Query", "No SQL scope at cursor");
            return Vec::new();
        };
        let Some(target) = target else {
            self.next_pending_execution_id = self.next_pending_execution_id.saturating_add(1);
            let pending = PendingExecution {
                history_mode,
                request_id: self.next_pending_execution_id,
                console_id: tab_id,
                target: None,
                document_revision: self.editor.revision(tab_id).unwrap_or_default(),
                scope: scope.kind,
                source: scope.source,
                sql: scope.sql,
                dialect: SqlDialect::Generic,
                transaction_generation: self.active_console().transaction_generation,
                transaction_mode: self.active_console().transaction_mode,
                transaction_state: self.active_console().transaction_state,
            };
            let candidates = std::iter::once(TargetSelectorCandidate::None)
                .chain(
                    self.execution_target_candidates_all_profiles()
                        .into_iter()
                        .map(TargetSelectorCandidate::Target),
                )
                .collect();
            self.overlay = Some(Overlay::TargetSelector {
                candidates,
                selected: 0,
                console_id: Some(tab_id),
                execution: Some(pending),
            });
            return Vec::new();
        };
        let connection = self.database_command_identity();
        let console_connection = self.active_console_opt().and_then(|tab| {
            tab.execution_connection.or_else(|| {
                self.connection.active_identity().filter(|identity| {
                    tab.execution_target
                        .as_ref()
                        .is_some_and(|tab_target| tab_target.profile_id == identity.profile_id)
                })
            })
        });
        if let Some(session) = self
            .sessions
            .get(&target)
            .filter(|session| session.status == crate::model::session::SessionStatus::Connected)
        {
            return self.run_console_sql_on_session(
                tab_id,
                target,
                session.identity,
                history_mode,
                scope,
                dialect,
            );
        }
        if self
            .active_console_opt()
            .is_some_and(|_| console_connection != connection)
            || self.connection.target.as_ref() != Some(&target)
        {
            if self.connection.pending_generation.is_some()
                && self.connection.pending_target.as_ref() != Some(&target)
            {
                self.notify_target_mismatch(&target);
                return Vec::new();
            }
            self.next_pending_execution_id = self.next_pending_execution_id.saturating_add(1);
            return self.connect_for_execution(PendingExecution {
                history_mode,
                request_id: self.next_pending_execution_id,
                console_id: tab_id,
                target: Some(target),
                document_revision: self.editor.revision(tab_id).unwrap_or_default(),
                scope: scope.kind,
                source: scope.source,
                sql: scope.sql,
                dialect,
                transaction_generation: self.active_console().transaction_generation,
                transaction_mode: self.active_console().transaction_mode,
                transaction_state: self.active_console().transaction_state,
            });
        }
        let Some(connection) = connection else {
            self.notify_warning("Query", "No active database connection");
            return Vec::new();
        };
        self.run_console_sql_on_session(tab_id, target, connection, history_mode, scope, dialect)
    }

    pub(super) fn run_console_sql_on_session(
        &mut self,
        tab_id: Uuid,
        target: ExecutionTarget,
        connection: ConnectionIdentity,
        history_mode: crate::config::SqlHistoryMode,
        scope: sql::ResolvedScope,
        dialect: SqlDialect,
    ) -> Vec<Command> {
        if self.guard_result_changes(tab_id) {
            return Vec::new();
        }
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.id == target.profile_id)
        else {
            self.notify_warning("Query", "Connection is no longer available");
            return Vec::new();
        };
        if profile.kind.is_search_rest() {
            return self.run_search_rest_request(tab_id, target, connection, scope);
        }
        if SqlDialect::try_for_database_kind(profile.kind) != Some(dialect)
            || connection.profile_id != profile.id
        {
            self.notify_warning("Query", "Execution target or SQL dialect changed");
            return Vec::new();
        }
        if profile.kind == DatabaseKind::BigQuery
            && let Err(error) =
                crate::db::bigquery::authorize_statement(&scope.sql, profile.read_only)
        {
            self.notify_warning("BigQuery", error.message);
            return Vec::new();
        }
        if dialect == SqlDialect::SqlServer
            && let Err(error) = sql::split_sql_server_batches(&scope.sql)
        {
            self.notify_warning("SQL Server", error.to_string());
            return Vec::new();
        }
        if dialect == SqlDialect::ClickHouse
            && let Err(error) = crate::db::clickhouse::prepare_statement(&scope.sql)
        {
            self.notify_warning("ClickHouse", error.message);
            return Vec::new();
        }
        let read_only = profile.read_only;
        let manual_supported =
            crate::db::capabilities::DatabaseCapabilities::for_kind(profile.kind)
                .manual_transactions;
        self.normalize_console_transaction_mode(tab_id);
        match sql::classify_transaction_sql(&scope.sql, dialect) {
            sql::TransactionSqlClassification::Control(control) => {
                if read_only {
                    self.notify_warning(
                        "Transaction",
                        "This connection is read-only. Transaction control is disabled",
                    );
                    return Vec::new();
                }
                if !manual_supported {
                    self.notify_warning(
                        "Transaction",
                        "This driver does not support manual transactions",
                    );
                    return Vec::new();
                }
                // Savepoint controls forward the original text to the driver.
                // A lexical control prefix alone cannot authorize that text.
                if matches!(
                    control,
                    sql::TransactionControl::Savepoint(_)
                        | sql::TransactionControl::ReleaseSavepoint(_)
                        | sql::TransactionControl::RollbackToSavepoint(_)
                ) && sql::classify_sql(&scope.sql, dialect).risks
                    != [sql::SqlRisk::TransactionControl]
                {
                    self.notify_warning("Transaction", "Cannot verify a single savepoint command");
                    return Vec::new();
                }
                return self.dispatch_transaction_sql(
                    tab_id,
                    connection,
                    history_mode,
                    control,
                    scope.sql,
                );
            }
            sql::TransactionSqlClassification::Unsupported(
                sql::TransactionSqlError::MixedControlAndData,
            ) => {
                self.notify_warning(
                    "Query",
                    "Mixed transaction-control and data SQL is rejected",
                );
                return Vec::new();
            }
            _ => {}
        }
        if dialect == SqlDialect::Oracle
            && let Err(error) = sql::oracle::prepare_oracle_statement(&scope.sql)
        {
            self.notify_warning("Oracle", error.to_string());
            return Vec::new();
        }
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console)
        else {
            return Vec::new();
        };
        if tab.query_running() {
            return Vec::new();
        }
        if tab.transaction_mode == TransactionMode::Manual && !manual_supported {
            self.notify_warning("Transaction", "This driver requires auto-commit mode");
            return Vec::new();
        }
        if !matches!(
            tab.transaction_state,
            TransactionState::Idle | TransactionState::Active
        ) {
            self.notify_warning(
                "Transaction",
                "Check the current transaction state before running SQL",
            );
            return Vec::new();
        }
        let mut draft = sql::ExecutionDraft::new(
            tab_id,
            tab.generation,
            connection,
            target,
            tab.transaction_generation,
            self.editor.revision(tab_id).unwrap_or_default(),
            scope.kind,
            scope.source,
            scope.sql,
            dialect,
            tab.transaction_mode,
            tab.transaction_state,
        );
        draft.history_mode = history_mode;
        if draft.has_transaction_control() {
            self.notify_warning(
                "Query",
                if draft.has_mixed_transaction_control() {
                    "Mixed transaction-control and data SQL is rejected"
                } else {
                    "Run one supported transaction-control statement at a time"
                },
            );
            return Vec::new();
        }
        if read_only
            && (draft.statement_count == 0
                || draft
                    .risks
                    .iter()
                    .any(|risk| *risk != sql::SqlRisk::ReadOnly))
        {
            let reason = draft.highest_risk().map_or_else(
                || "Impact unknown".to_owned(),
                |statement| format!("#{} {}", statement.number, statement.main_reason().message),
            );
            self.notify_warning(
                "Query",
                format!("This connection is read-only. {reason}. SQL was not sent"),
            );
            return Vec::new();
        }
        if draft.requires_confirmation(self.confirmation_policy == ConfirmationPolicy::Always) {
            return self.review_execution(draft);
        }
        self.dispatch_draft(draft)
    }

    fn run_search_rest_request(
        &mut self,
        tab_id: Uuid,
        target: ExecutionTarget,
        connection: ConnectionIdentity,
        scope: sql::ResolvedScope,
    ) -> Vec<Command> {
        let product = self.search_rest_product(target.profile_id);
        let request = match crate::db::elasticsearch::ElasticsearchRequest::parse(&scope.sql) {
            Ok(request) => request,
            Err(error) => {
                self.notify_error(product, error.message);
                return Vec::new();
            }
        };
        let read_only = request.is_read_only();
        if !read_only
            && self
                .profiles
                .iter()
                .any(|profile| profile.id == target.profile_id && profile.read_only)
        {
            self.notify_warning(
                product,
                "This connection is read-only; the REST request was not sent",
            );
            return Vec::new();
        }
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console)
        else {
            return Vec::new();
        };
        if tab.query_running() {
            return Vec::new();
        }
        if tab.transaction_mode != TransactionMode::Auto {
            self.notify_warning(
                product,
                format!("{product} requires auto-commit mode and does not support transactions"),
            );
            return Vec::new();
        }
        let draft = sql::ExecutionDraft {
            history_mode: if self.is_temporary_console(tab_id) {
                crate::config::SqlHistoryMode::Off
            } else {
                crate::config::SqlHistoryMode::Full
            },
            console_id: tab_id,
            query_generation: tab.generation,
            connection,
            target,
            transaction_generation: tab.transaction_generation,
            document_revision: self.editor.revision(tab_id).unwrap_or_default(),
            scope: scope.kind,
            source: scope.source,
            sql: scope.sql,
            dialect: SqlDialect::Generic,
            statement_count: 1,
            statements: Vec::new(),
            risks: vec![if read_only {
                sql::SqlRisk::ReadOnly
            } else {
                sql::SqlRisk::Unknown
            }],
            transaction_mode: tab.transaction_mode,
            transaction_state: tab.transaction_state,
            catalog_change_impact: sql::CatalogChangeImpact::None,
        };
        if !read_only || self.confirmation_policy == ConfirmationPolicy::Always {
            return self.review_execution(draft);
        }
        self.dispatch_draft(draft)
    }

    fn dispatch_transaction_sql(
        &mut self,
        tab_id: Uuid,
        connection: ConnectionIdentity,
        history_mode: crate::config::SqlHistoryMode,
        control: sql::TransactionControl,
        sql: String,
    ) -> Vec<Command> {
        use sql::TransactionControl;
        let Some(tab) = self
            .active_console_opt()
            .filter(|tab| tab.id == tab_id && !tab.query_running())
        else {
            self.notify_warning(
                "Transaction",
                "Return to the original idle console to run transaction control",
            );
            return Vec::new();
        };
        let console_id = tab.id;
        let Some(target) = tab.execution_target.clone() else {
            self.notify_warning("Query", "Select an execution target before running SQL");
            return Vec::new();
        };
        match control {
            TransactionControl::Begin(_)
                if tab.transaction_mode == TransactionMode::Auto
                    && tab.transaction_state == TransactionState::Idle =>
            {
                let next =
                    transaction::transition(tab_snapshot(tab), TransactionEvent::EnterManual)
                        .and_then(|s| transaction::transition(s, TransactionEvent::Start));
                let Ok(next) = next else { return Vec::new() };
                let query_generation = tab.generation.saturating_add(1);
                let transaction_generation = next.generation;
                let target_label = tab.execution_target.as_ref().map(console_target_label);
                if let Some(tab) = self
                    .tabs
                    .iter_mut()
                    .find(|tab| tab.id() == tab_id)
                    .and_then(WorkspaceTab::as_console_mut)
                {
                    tab.generation = query_generation;
                    apply_transaction_snapshot(tab, next);
                    append_transaction_mode_notice(&mut self.editor, tab, TransactionMode::Manual);
                    tab.result_view = ResultView::Output;
                    if let Some(label) = target_label {
                        let timestamp = now_timestamp();
                        append_console_output_to_editor(
                            &mut self.editor,
                            tab,
                            format_sql_output_entry(
                                OutputKind::Success,
                                &timestamp,
                                &label,
                                "begin;",
                            ),
                        );
                    }
                }
                self.transaction_op_started_at = Some((tab_id, Instant::now()));
                vec![Command::ManualBegin {
                    connection,
                    target,
                    tab_id,
                    console_id,
                    query_generation,
                    transaction_generation,
                }]
            }
            TransactionControl::Commit => self.transaction_control_for_tab(tab_id, true),
            TransactionControl::Rollback => self.transaction_control_for_tab(tab_id, false),
            TransactionControl::Savepoint(_)
            | TransactionControl::ReleaseSavepoint(_)
            | TransactionControl::RollbackToSavepoint(_)
                if tab.transaction_mode == TransactionMode::Manual
                    && tab.transaction_state == TransactionState::Active =>
            {
                self.dispatch_manual_sql(tab_id, connection, history_mode, sql)
            }
            _ => {
                self.notify_warning(
                    "Query",
                    "Transaction control is unavailable in the current transaction state",
                );
                Vec::new()
            }
        }
    }

    fn dispatch_manual_sql(
        &mut self,
        tab_id: Uuid,
        connection: ConnectionIdentity,
        history_mode: crate::config::SqlHistoryMode,
        sql: String,
    ) -> Vec<Command> {
        let tab = self.active_console();
        let console_id = tab.id;
        let Some(target) = tab.execution_target.clone() else {
            self.notify_warning("Query", "Select an execution target before running SQL");
            return Vec::new();
        };
        if tab.transaction_state != TransactionState::Idle
            && tab.transaction_state != TransactionState::Active
        {
            return Vec::new();
        }
        let mut next = tab_snapshot(tab);
        let starting = next.state == TransactionState::Idle;
        if starting {
            next = match transaction::transition(next, TransactionEvent::Start) {
                Ok(next) => next,
                Err(_) => return Vec::new(),
            };
        }
        let query_generation = tab.generation.saturating_add(1);
        let transaction_generation = next.generation;
        let tab = self.active_console_mut();
        tab.generation = query_generation;
        apply_transaction_snapshot(tab, next);
        vec![Command::ManualExecute {
            history_mode,
            connection,
            target,
            tab_id,
            console_id,
            query_generation,
            transaction_generation,
            sql,
            source_sql: None,
        }]
    }

    pub(super) fn confirmation_word(
        &self,
        execution: &ExecutionTarget,
        cross_database: bool,
    ) -> String {
        let database = &execution.database;
        let duplicate = |target: &ExecutionTarget| {
            target.profile_id != execution.profile_id
                && target.database.eq_ignore_ascii_case(database)
        };
        let ambiguous = self
            .profiles
            .iter()
            .any(|other| duplicate(&ExecutionTarget::from_profile(other)))
            || self
                .sessions
                .iter()
                .any(|session| duplicate(&session.target))
            || self.recent_targets.iter().any(duplicate)
            || self
                .tabs
                .iter()
                .filter_map(WorkspaceTab::as_console)
                .filter_map(|tab| tab.execution_target.as_ref())
                .any(duplicate);
        let short = !database.is_empty()
            && unicode_width::UnicodeWidthStr::width(database.as_str()) <= 16
            && database
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.'));
        if ambiguous || cross_database || !short {
            execution.connection_label(&self.profiles)
        } else {
            database.clone()
        }
    }

    pub(super) fn execution_context(
        &self,
        draft: &sql::ExecutionDraft,
    ) -> Option<ExecutionContext> {
        let profile = self
            .profiles
            .iter()
            .find(|profile| profile.id == draft.target.profile_id)?;
        let tab = self
            .tabs
            .iter()
            .find(|tab| tab.id() == draft.console_id)?
            .as_console()?;
        let connection_label = draft.target.connection_label(&self.profiles);
        let word = if profile.environment == crate::profile::Environment::Production
            && !profile.kind.is_search_rest()
            && draft
                .highest_risk()
                .is_none_or(sql::StatementRisk::high_risk)
        {
            let database = &draft.target.database;
            let cross_database = draft
                .statements
                .iter()
                .flat_map(|statement| &statement.databases)
                .any(|name| name != database);
            Some(self.confirmation_word(&draft.target, cross_database))
        } else {
            None
        };
        Some(ExecutionContext {
            kind: profile.kind,
            environment: profile.environment,
            read_only: profile.read_only,
            connection_label,
            word,
            bound_connection: tab.execution_connection,
        })
    }

    fn review_execution(&mut self, draft: sql::ExecutionDraft) -> Vec<Command> {
        let Some(context) = self.execution_context(&draft) else {
            self.notify_warning("Query", "Connection or console is no longer available");
            return Vec::new();
        };
        self.overlay = Some(Overlay::ExecutionConfirm {
            draft,
            focus: ExecutionConfirmFocus::Cancel,
            preview_offset: 0,
            confirmation: Box::new(ExecutionConfirmation {
                context,
                input: Default::default(),
            }),
        });
        Vec::new()
    }

    pub(super) fn scope_matches(&self, draft: &sql::ExecutionDraft) -> bool {
        if draft.scope == sql::ScopeKind::FullBuffer {
            return draft.source
                == ScopeSource::Contiguous(sql::TextRange::new(0, draft.sql.len()))
                && self
                    .editor_text(draft.console_id)
                    .is_ok_and(|text| text == draft.sql);
        }
        self.editor
            .current_scope(draft.console_id, draft.dialect)
            .ok()
            .flatten()
            .is_some_and(|current| {
                current.kind == draft.scope
                    && current.source == draft.source
                    && current.sql == draft.sql
            })
    }

    pub(super) fn confirm_execution(&mut self) -> Vec<Command> {
        let Some(Overlay::ExecutionConfirm {
            focus,
            confirmation,
            ..
        }) = &self.overlay
        else {
            return Vec::new();
        };
        if *focus != ExecutionConfirmFocus::Cancel && !confirmation.enabled() {
            self.notify_warning("Query", "Enter the exact target shown to execute once");
            return Vec::new();
        }
        let Some(Overlay::ExecutionConfirm {
            draft,
            focus,
            confirmation,
            ..
        }) = self.overlay.take()
        else {
            return Vec::new();
        };
        if focus == ExecutionConfirmFocus::Cancel {
            self.record_confirmation_outcome(
                &draft,
                ExecutionResult::Cancelled,
                OutputKind::Cancelled,
                "Query execution cancelled; SQL was not sent to the database",
            );
            return Vec::new();
        }
        if self
            .active_console_opt()
            .is_none_or(|tab| tab.id != draft.console_id)
            || self.execution_context(&draft).as_ref() != Some(&confirmation.context)
            || !self.scope_matches(&draft)
        {
            let message = "Execution draft is stale. Target, permissions or SQL selection changed. SQL was not sent";
            self.append_console_output(
                draft.console_id,
                OutputEntry::plain(OutputKind::Error, message),
            );
            self.notify_error("Query", message);
            return Vec::new();
        }
        self.dispatch_draft(draft)
    }

    pub(super) fn cancel_execution(&mut self) -> Vec<Command> {
        let Some(Overlay::ExecutionConfirm { draft, .. }) = self.overlay.take() else {
            return Vec::new();
        };
        self.record_confirmation_outcome(
            &draft,
            ExecutionResult::Cancelled,
            OutputKind::Cancelled,
            "Query execution cancelled; SQL was not sent to the database",
        );
        Vec::new()
    }

    pub(super) fn record_confirmation_outcome(
        &mut self,
        draft: &sql::ExecutionDraft,
        result: ExecutionResult,
        kind: OutputKind,
        message: &str,
    ) {
        self.append_console_output(draft.console_id, OutputEntry::plain(kind, message));
        self.retain_execution(draft.clone(), result);
    }

    pub(super) fn validate_draft(&self, draft: &sql::ExecutionDraft) -> Result<(), String> {
        let Some(tab) = self
            .tabs
            .iter()
            .find(|tab| tab.id() == draft.console_id)
            .and_then(WorkspaceTab::as_console)
        else {
            return Err("Console no longer exists".to_owned());
        };
        if tab.generation != draft.query_generation {
            return Err("Execution draft is stale: query generation changed".to_owned());
        }
        if self.active_editor_revision_for(draft.console_id) != draft.document_revision {
            return Err("Execution draft is stale: document changed".to_owned());
        }
        let session_matches = self.sessions.get(&draft.target).map_or_else(
            || self.connection.active_identity() == Some(draft.connection),
            |session| {
                session.identity == draft.connection
                    && session.status == crate::model::session::SessionStatus::Connected
            },
        );
        if !session_matches
            || self.sessions.is_retired(draft.connection)
            || self.sessions.iter().any(|session| {
                session.target == draft.target
                    && session.status == crate::model::session::SessionStatus::Connecting
            })
            || (self.connection.target.as_ref() == Some(&draft.target)
                && self.connection.active_identity() != Some(draft.connection))
        {
            return Err("Execution draft is stale: connection changed".to_owned());
        }
        if self.connection.active_identity() == Some(draft.connection)
            && (self.connection.target.as_ref() != Some(&draft.target)
                || matches!(
                    self.connection.status,
                    ConnectionStatus::Disconnected | ConnectionStatus::Failed
                ))
        {
            return Err("Execution draft is stale: active target changed".to_owned());
        }
        if tab.execution_target.as_ref() != Some(&draft.target) {
            return Err("Execution draft is stale: console target changed".to_owned());
        }
        if tab.transaction_generation != draft.transaction_generation
            || tab.transaction_mode != draft.transaction_mode
            || tab.transaction_state != draft.transaction_state
        {
            return Err("Execution draft is stale: transaction state changed".to_owned());
        }
        if tab.query_running() {
            return Err("A query is already running in this console".to_owned());
        }
        Ok(())
    }

    fn notify_target_mismatch(&mut self, target: &ExecutionTarget) {
        let active = self
            .connection
            .target
            .as_ref()
            .map(format_execution_target)
            .unwrap_or_else(|| "none".to_owned());
        self.notify_warning(
            "Query",
            format!(
                "SQL was not executed: console target {} does not match active connection {}. Use Space d to reconnect the console target, then run SQL again.",
                format_execution_target(target),
                active
            ),
        );
    }

    fn dispatch_draft(&mut self, draft: sql::ExecutionDraft) -> Vec<Command> {
        if self.guard_result_changes(draft.console_id) {
            return Vec::new();
        }
        if let Err(message) = self.validate_draft(&draft) {
            self.append_console_output(
                draft.console_id,
                OutputEntry::plain(
                    OutputKind::Error,
                    format!("Execution rejected: {message}. SQL was not sent"),
                ),
            );
            self.notify_error("Query", &message);
            return Vec::new();
        }
        if let Some(profile) = self.profiles.iter().find(|profile| {
            profile.id == draft.target.profile_id && profile.kind == DatabaseKind::BigQuery
        }) && let Err(error) =
            crate::db::bigquery::authorize_statement(&draft.sql, profile.read_only)
        {
            self.notify_warning("BigQuery", error.message);
            return Vec::new();
        }
        let native_rest = self
            .profiles
            .iter()
            .any(|profile| profile.id == draft.target.profile_id && profile.kind.is_search_rest());
        if native_rest {
            let product = self.search_rest_product(draft.target.profile_id);
            let request = match crate::db::elasticsearch::ElasticsearchRequest::parse(&draft.sql) {
                Ok(request) => request,
                Err(error) => {
                    self.notify_error(product, error.message);
                    return Vec::new();
                }
            };
            if !request.is_read_only()
                && self
                    .profiles
                    .iter()
                    .any(|profile| profile.id == draft.target.profile_id && profile.read_only)
            {
                self.notify_warning(
                    product,
                    "This connection is read-only; the REST request was not sent",
                );
                return Vec::new();
            }
        }
        let tab = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == draft.console_id);
        let Some(tab) = tab.and_then(WorkspaceTab::as_console_mut) else {
            return Vec::new();
        };
        let console_id = tab.id;
        let history_mode = draft.history_mode;
        tab.execution_connection = Some(draft.connection);
        if draft.transaction_mode == TransactionMode::Manual {
            let connection = draft.connection;
            let target = draft.target.clone();
            let tab_id = draft.console_id;
            let page = crate::model::pagination::PageRequest::first(tab.pagination.page_size);
            let (sql, source_sql) =
                match sql::build_paginated_query(&draft.sql, draft.dialect, page) {
                    Ok(query) => (query.page_sql, Some(draft.sql.clone())),
                    Err(_) => (draft.sql.clone(), None),
                };
            let mode_state = tab.transaction_state;
            if mode_state == TransactionState::Idle || mode_state == TransactionState::Active {
                let mut snapshot = tab_snapshot(tab);
                if mode_state == TransactionState::Idle {
                    snapshot = match transaction::transition(snapshot, TransactionEvent::Start) {
                        Ok(snapshot) => snapshot,
                        Err(_) => return Vec::new(),
                    };
                }
                tab.generation += 1;
                let query_generation = tab.generation;
                apply_transaction_snapshot(tab, snapshot);
                Self::reset_sql_filter_for_base_execution(tab);
                tab.query_status = QueryStatus::Running;
                tab.last_execution = Some(LastExecution {
                    draft,
                    result: ExecutionResult::Dispatched,
                });
                return vec![Command::ManualExecute {
                    history_mode,
                    connection,
                    target,
                    tab_id,
                    console_id,
                    query_generation,
                    transaction_generation: tab.transaction_generation,
                    sql,
                    source_sql,
                }];
            }
            return Vec::new();
        }
        tab.generation += 1;
        let generation = tab.generation;
        Self::reset_sql_filter_for_base_execution(tab);
        tab.query_status = QueryStatus::Running;
        tab.last_execution = Some(LastExecution {
            draft: draft.clone(),
            result: ExecutionResult::Dispatched,
        });
        if !native_rest && sql::derived_query_capable(&draft.sql, draft.dialect) {
            vec![Command::RunQueryPage {
                history_mode,
                connection: draft.connection,
                target: draft.target,
                tab_id: draft.console_id,
                generation,
                console_id: draft.console_id,
                source_sql: draft.sql,
                dialect: draft.dialect,
                page: crate::model::pagination::PageRequest::first(tab.pagination.page_size),
            }]
        } else {
            vec![Command::RunQuery {
                history_mode,
                connection: draft.connection,
                target: draft.target,
                tab_id: draft.console_id,
                generation,
                console_id: draft.console_id,
                sql: draft.sql,
            }]
        }
    }

    pub(super) fn result_page(&mut self, action: Action) -> Vec<Command> {
        if self.guard_active_result_changes() {
            return Vec::new();
        }
        let Some(WorkspaceTab::Sql(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        if tab.query_running() || tab.has_multiple_results() {
            return Vec::new();
        }
        let Some(last) = tab
            .last_execution
            .as_ref()
            .filter(|last| last.result == ExecutionResult::Succeeded)
        else {
            return Vec::new();
        };
        let Some(connection) = self.result_page_connection(tab) else {
            return Vec::new();
        };
        let (pagination, offsets) = match tab.derived.as_ref() {
            Some(derived) if derived.outcome.is_some() => {
                (derived.pagination, &derived.short_page_offsets)
            }
            Some(_) => return Vec::new(),
            None => (tab.pagination, &tab.short_page_offsets),
        };
        let page = match action {
            Action::ResultFirstPage => pagination.first_request(),
            Action::ResultPreviousPage => offsets.previous(pagination),
            Action::ResultNextPage => pagination.next_request(),
            Action::ResultLastPage => pagination.last_request(),
            Action::SetResultPageSize(size) => Some(PageRequest::first(size)),
            _ => None,
        };
        let Some(page) = page else { return Vec::new() };
        let target = last.draft.target.clone();
        let tab_id = tab.id;
        if let Some(derived) = tab.derived.as_ref() {
            let source_generation = tab.generation;
            let source_sql = derived.source.draft.sql.clone();
            let dialect = derived.source.draft.dialect;
            let where_clause = derived.query.where_clause.clone().unwrap_or_default();
            let order_by_clause = derived.query.order_by_clause.clone().unwrap_or_default();
            let manual = if tab.transaction_mode == TransactionMode::Manual {
                let Ok(query) = sql::build_derived_paginated_query(
                    &source_sql,
                    &where_clause,
                    &order_by_clause,
                    dialect,
                    page,
                ) else {
                    return Vec::new();
                };
                Some(query.count_sql)
            } else {
                None
            };
            let tab = self.active_console_mut();
            tab.result_edit = None;
            let derived_generation = tab.next_derived_generation();
            let derived = tab.derived.as_mut().unwrap();
            derived.generation = derived_generation;
            derived.running = true;
            if let Some(count_sql) = manual {
                return vec![tab.start_manual_page(page, count_sql)];
            }
            return vec![Command::RunDerivedQueryPage {
                connection,
                target,
                tab_id,
                console_id: tab_id,
                source_generation,
                derived_generation,
                source_sql,
                where_clause,
                order_by_clause,
                dialect,
                page,
            }];
        }
        if tab.transaction_mode == TransactionMode::Manual {
            let Ok(query) = sql::build_paginated_query(&last.draft.sql, last.draft.dialect, page)
            else {
                return Vec::new();
            };
            return vec![
                self.active_console_mut()
                    .start_manual_page(page, query.count_sql),
            ];
        }
        let generation = tab.generation.saturating_add(1);
        let history_mode = last.draft.history_mode;
        let source_sql = last.draft.sql.clone();
        let dialect = last.draft.dialect;
        let Some(tab) = self
            .tabs
            .get_mut(self.active_tab)
            .and_then(WorkspaceTab::as_console_mut)
        else {
            return Vec::new();
        };
        tab.generation = generation;
        tab.result_edit = None;
        tab.query_status = QueryStatus::Running;
        vec![Command::RunQueryPage {
            history_mode,
            connection,
            target,
            tab_id,
            generation,
            console_id: tab_id,
            source_sql,
            dialect,
            page,
        }]
    }

    fn reset_sql_filter_for_base_execution(tab: &mut ConsoleTab) {
        tab.result_edit = None;
        tab.query = DataQueryState::default();
        if tab.derived.take().is_some() {
            tab.grid.selection_anchor = None;
        }
        tab.pagination = crate::model::pagination::ResultPagination::from_page(
            crate::model::pagination::PageRequest::first(tab.pagination.page_size),
            0,
        );
        tab.pagination.total = crate::model::pagination::TotalRows::LowerBound(0);
        if !tab.has_multiple_results() {
            tab.grid.selected_row = 0;
            tab.grid.row_offset = 0;
        }
    }

    fn retain_execution(&mut self, draft: sql::ExecutionDraft, result: ExecutionResult) {
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == draft.console_id)
            .and_then(WorkspaceTab::as_console_mut)
        {
            tab.last_execution = Some(LastExecution { draft, result });
        }
    }

    fn active_editor_revision_for(&self, id: Uuid) -> u64 {
        self.editor.revision(id).unwrap_or_default()
    }

    pub(super) fn finish_query(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        outcome: crate::db::query::QueryOutcome,
        _manual: bool,
    ) {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console_mut)
        else {
            return;
        };
        if tab.query_status == QueryStatus::CancelRequested
            && outcome.stats.response_error.is_none()
        {
            append_console_output_to_editor(
                &mut self.editor,
                tab,
                OutputEntry::plain(
                    OutputKind::Info,
                    "Query completed before cancellation was confirmed",
                ),
            );
        }
        let rows = outcome.stats.row_count;
        let total_ms = outcome.stats.total().as_millis();
        let response_failed = outcome.stats.response_error.is_some();
        let (is_query, execution_log) = tab
            .last_execution
            .as_ref()
            .filter(|last| last.draft.query_generation + 1 == generation)
            .map(|last| {
                (
                    last.draft.statement_count == 1
                        && last.draft.risks.len() == 1
                        && last.draft.risks[0] == sql::SqlRisk::ReadOnly,
                    format_execution_log(last, &outcome),
                )
            })
            .unwrap_or((true, None));
        if let Some(last) = tab.last_execution.as_mut()
            && last.draft.query_generation + 1 == generation
        {
            last.result = if response_failed {
                ExecutionResult::Failed
            } else {
                ExecutionResult::Succeeded
            };
        }
        tab.query_status = if response_failed {
            QueryStatus::Failed
        } else {
            QueryStatus::Idle
        };
        if let Some((context, summary)) = execution_log {
            append_console_output_to_editor(&mut self.editor, tab, context);
            append_console_output_to_editor(&mut self.editor, tab, summary);
        } else {
            append_console_output_to_editor(
                &mut self.editor,
                tab,
                OutputEntry::plain(
                    if response_failed {
                        OutputKind::Error
                    } else {
                        OutputKind::Success
                    },
                    outcome
                        .stats
                        .response_error
                        .clone()
                        .unwrap_or_else(|| format!("{rows} row(s) retrieved in {total_ms} ms")),
                ),
            );
        }
        // A new SQL execution clears derived state at dispatch. Only clearing
        // a filter without a cached base keeps the previous page until here.
        if tab.derived.take().is_some() {
            tab.query.submitted = DataQueryOptions::default();
        }
        tab.query.error = None;
        let multiple = outcome.result_sets.len() > 1;
        let first_table = outcome
            .result_sets
            .iter()
            .position(|set| !set.columns.is_empty());
        if multiple || tab.has_multiple_results() {
            tab.reset_result_navigation(first_table.unwrap_or(0));
        }
        tab.grid.selection_anchor = None;
        tab.result_revision = tab.result_revision.wrapping_add(1);
        tab.completed_source = tab
            .last_execution
            .as_ref()
            .map(|last| Box::new(last.draft.clone()));
        tab.outcome = Some(outcome);
        tab.result_view = if !response_failed && (is_query || (multiple && first_table.is_some())) {
            ResultView::Data
        } else {
            ResultView::Output
        };
        tab.query.capability = match tab.last_execution.as_ref() {
            Some(last)
                if !multiple
                    && last.result == ExecutionResult::Succeeded
                    && sql::derived_query_capable(&last.draft.sql, last.draft.dialect) =>
            {
                DataQueryCapability::Sql
            }
            Some(last) if last.result == ExecutionResult::Succeeded => {
                DataQueryCapability::Unavailable(
                    "Filtering requires one read-only SELECT query".into(),
                )
            }
            _ => unavailable_sql_filter_after_unsuccessful_execution(),
        };
        self.reset_result_edit(tab_id);
    }

    pub(super) fn finish_interruption(
        &mut self,
        tab_id: Uuid,
        generation: u64,
        connection: ConnectionIdentity,
        resolution: crate::model::workspace::QueryInterruption,
        message: String,
    ) -> Vec<Command> {
        use crate::model::workspace::QueryInterruption;
        if !self.console_query_matches(tab_id, generation, connection) {
            return Vec::new();
        }
        let tab = self
            .tabs
            .iter_mut()
            .find(|t| t.id() == tab_id)
            .and_then(WorkspaceTab::as_console_mut)
            .unwrap();
        if !tab.query_status.is_running() {
            return Vec::new();
        }
        let (status, result, label) = match resolution {
            QueryInterruption::NotSent => (
                QueryStatus::Cancelled,
                ExecutionResult::Cancelled,
                "Cancelled before dispatch",
            ),
            QueryInterruption::Stopped => (
                QueryStatus::Cancelled,
                ExecutionResult::Cancelled,
                "Server confirmed query stopped",
            ),
            QueryInterruption::Completed => (
                QueryStatus::Idle,
                ExecutionResult::Succeeded,
                "Query completed; results were not collected",
            ),
            QueryInterruption::Failed => {
                (QueryStatus::Failed, ExecutionResult::Failed, "Query failed")
            }
            QueryInterruption::OutcomeUnknown => (
                QueryStatus::OutcomeUnknown,
                ExecutionResult::OutcomeUnknown,
                "Outcome unknown. Verify before retrying",
            ),
        };
        tab.query_status = status;
        if tab.query.capability != DataQueryCapability::Sql {
            tab.query.capability = unavailable_sql_filter_after_unsuccessful_execution();
        }
        let mut impact = None;
        if let Some(last) = tab.last_execution.as_mut()
            && last.draft.query_generation + 1 == generation
        {
            last.result = result;
            if resolution == QueryInterruption::Completed {
                impact = Some(last.draft.catalog_change_impact.clone());
                tab.outcome = None;
            }
        }
        let summary = format!(
            "{label}. {}",
            crate::security::sanitize_terminal_text(&message)
        );
        let kind = match status {
            QueryStatus::Idle => OutputKind::Success,
            QueryStatus::Cancelled => OutputKind::Cancelled,
            _ => OutputKind::Error,
        };
        self.append_console_output(tab_id, OutputEntry::plain(kind, &summary));
        self.notify_warning("Query", summary);
        if let Some(impact) = impact {
            return self.reconcile_catalog_change(tab_id, impact);
        }
        Vec::new()
    }

    pub(super) fn cancel_active_query(&mut self) -> Vec<Command> {
        let Some(tab) = self.active_console_opt() else {
            return Vec::new();
        };
        let tab_id = tab.id;
        if tab.query_status == QueryStatus::CancelRequested {
            return Vec::new();
        }
        if tab.query_status != QueryStatus::Running {
            let Some(derived) = tab.derived.as_ref().filter(|query| query.running) else {
                return Vec::new();
            };
            let generation = derived.generation;
            let tab = self.active_console_mut();
            tab.discard_derived_request();
            self.reset_result_edit(tab_id);
            self.append_console_output(
                tab_id,
                OutputEntry::plain(OutputKind::Cancelled, "Result query cancellation requested"),
            );
            return vec![Command::CancelQuery { tab_id, generation }];
        }
        let active_connection = tab
            .execution_connection
            .or_else(|| self.connection.active_identity());
        if tab.transaction_mode == TransactionMode::Manual
            && matches!(
                tab.transaction_state,
                TransactionState::Starting | TransactionState::Active
            )
        {
            let intent = transaction::CancellationIntent {
                console_id: tab.id,
                query_generation: tab.generation,
                transaction_generation: tab.transaction_generation,
                connection: active_connection.unwrap_or(ConnectionIdentity {
                    profile_id: Uuid::nil(),
                    generation: 0,
                }),
            };
            self.overlay = Some(Overlay::ManualCancelConfirm {
                intent,
                focus: ManualCancelFocus::KeepRunning,
            });
            return Vec::new();
        }
        let tab = self.active_console_mut();
        let generation = tab.generation;
        tab.query_status = QueryStatus::CancelRequested;
        // A cancelled page request leaves a previously successful SELECT intact.
        if tab.query.capability != DataQueryCapability::Sql {
            tab.query.capability = unavailable_sql_filter_after_unsuccessful_execution();
        }
        self.append_console_output(
            tab_id,
            OutputEntry::plain(OutputKind::Cancelled, "Query cancellation requested"),
        );
        vec![Command::CancelQuery { tab_id, generation }]
    }

    pub(super) fn finish_derived_query(
        &mut self,
        tab_id: Uuid,
        source_generation: u64,
        derived_generation: u64,
        connection: ConnectionIdentity,
        target: ExecutionTarget,
        result: Result<
            (
                crate::db::query::QueryOutcome,
                Option<crate::model::pagination::ResultPagination>,
            ),
            String,
        >,
    ) -> Vec<Command> {
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console_mut)
        else {
            return Vec::new();
        };
        // Success, failure and paged responses share the same ownership check.
        // Cancellation invalidates running before a late response can arrive.
        if tab.generation != source_generation
            || tab.has_result_changes()
            || self
                .sessions
                .get(&target)
                .is_none_or(|session| session.identity != connection)
            || tab.execution_target.as_ref() != Some(&target)
        {
            return Vec::new();
        }
        if !tab
            .derived
            .as_ref()
            .is_some_and(|derived| derived.running && derived.generation == derived_generation)
        {
            return Vec::new();
        }
        match result {
            Ok((outcome, pagination)) => {
                tab.accept_derived_page(outcome, pagination);
            }
            Err(message) => tab.reject_derived_page(&message),
        }
        self.reset_result_edit(tab_id);
        Vec::new()
    }
}

impl ConsoleTab {
    // Replies are ignored once the owning session has been retired. Release
    // the pending preview here so the loaded page remains usable offline.
    pub(super) fn interrupt_result_load(&mut self) {
        if self.query_running() {
            self.discard_derived_request();
            self.query_status = QueryStatus::OutcomeUnknown;
            if self.displayed_result_page().is_some() {
                self.query.error =
                    Some("Connection lost. Showing the last completed result.".into());
            }
        }
    }

    pub(super) fn start_manual_page(&mut self, page: PageRequest, count_sql: String) -> Command {
        let draft = &self
            .last_execution
            .as_ref()
            .expect("validated result")
            .draft;
        self.generation = self.generation.saturating_add(1);
        self.query_status = QueryStatus::Running;
        let filter = self.derived.as_ref().map(|d| d.query.clone());
        Command::ManualExecutePage {
            // Like automatic filter previews, these may contain cell values
            // and are not separate executions in the user's SQL history.
            history_mode: if filter.is_some() {
                crate::config::SqlHistoryMode::Off
            } else {
                draft.history_mode
            },
            connection: draft.connection,
            target: draft.target.clone(),
            tab_id: self.id,
            console_id: self.id,
            query_generation: self.generation,
            transaction_generation: self.transaction_generation,
            source_sql: draft.sql.clone(),
            dialect: draft.dialect,
            filter,
            count_sql,
            page,
        }
    }

    pub(super) fn accept_derived_page(
        &mut self,
        outcome: crate::db::query::QueryOutcome,
        pagination: Option<ResultPagination>,
    ) {
        let derived = self.derived.as_mut().expect("pending derived page");
        let mut page = pagination.unwrap_or_else(|| {
            ResultPagination::from_page(
                PageRequest::first(derived.pagination.page_size),
                outcome.stats.row_count,
            )
        });
        if derived.query == self.query.submitted {
            page.retain_known_total(derived.pagination.total);
        } else {
            self.query.submitted.clone_from(&derived.query);
        }
        derived.short_page_offsets.record(page);
        derived.pagination = page;
        derived.running = false;
        derived.error = None;
        derived.outcome = Some(outcome);
        self.query_status = QueryStatus::Idle;
        self.query.capability = DataQueryCapability::Sql;
        self.grid.selection_anchor = None;
        self.grid.selected_row = 0;
        self.grid.row_offset = 0;
        self.result_revision = self.result_revision.wrapping_add(1);
        self.query.error = None;
        self.result_view = ResultView::Data;
    }

    pub(super) fn reject_derived_page(&mut self, message: &str) {
        let message = crate::security::sanitize_terminal_text(message);
        // A failed page load makes the current query stale. A rejected
        // replacement belongs to the draft, not to the last good page.
        if let Some(derived) = &mut self.derived
            && derived.query == self.query.submitted
        {
            derived.error = Some(message.clone());
        }
        self.discard_derived_request();
        self.query.error = Some(message);
    }

    pub(super) fn discard_derived_request(&mut self) {
        if let Some(derived) = &mut self.derived {
            if derived.outcome.is_none() && self.outcome.is_some() {
                // The base page must remain pageable after a failed first filter.
                self.derived = None;
            } else {
                derived.running = false;
                derived.query.clone_from(&self.query.submitted);
            }
        }
    }
}
