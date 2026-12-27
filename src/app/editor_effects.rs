use super::*;

impl App {
    pub(super) fn apply_editor_effects(&mut self, completion: CompletionAfterEdit) -> Vec<Command> {
        let effects = self.editor.drain_effects();
        let mut commands = Vec::new();
        for effect in effects {
            // A modal preview must never run commands against the workspace behind it.
            if matches!(
                self.overlay,
                Some(Overlay::TextDetail(_) | Overlay::RecordView(_))
            ) && !matches!(effect, EditorEffect::Yanked(_))
            {
                continue;
            }
            if let Some(review_id) = self.review_preview_session_id()
                && matches!(
                    &effect,
                    EditorEffect::Changed { console_id, .. }
                        | EditorEffect::SaveRequested { console_id, .. }
                        if *console_id == review_id
                )
            {
                continue;
            }
            if self.review_preview_session_id().is_some()
                && matches!(
                    &effect,
                    EditorEffect::RunCurrent
                        | EditorEffect::RunAll
                        | EditorEffect::FormatCurrent
                        | EditorEffect::CloseConsole
                        | EditorEffect::DeleteConsole
                        | EditorEffect::OpenSqlEditorList
                        | EditorEffect::OpenNotificationHistory
                        | EditorEffect::FocusPane(_)
                        | EditorEffect::FocusNext
                        | EditorEffect::ResizePane(_)
                        | EditorEffect::ResetPaneSizes
                        | EditorEffect::TogglePaneMaximized
                        | EditorEffect::NextTab
                        | EditorEffect::PreviousTab
                        | EditorEffect::ShowHelp
                        | EditorEffect::ToggleTransaction
                        | EditorEffect::SetTransactionModeRequested { .. }
                        | EditorEffect::TransactionControl
                        | EditorEffect::Commit
                        | EditorEffect::Rollback
                        | EditorEffect::ClearTransactionOutcome
                        | EditorEffect::SetConnectionTarget(_)
                        | EditorEffect::SetDatabaseTarget(_)
                        | EditorEffect::SetSchemaTarget(_)
                        | EditorEffect::OpenTargetSelector
                        | EditorEffect::OpenDatabaseSelector
                        | EditorEffect::Quit
                )
            {
                continue;
            }
            let action = match effect {
                EditorEffect::Changed {
                    console_id,
                    revision,
                } => {
                    if self.tabs.iter().any(|tab| {
                        matches!(tab, WorkspaceTab::RedisBrowser(redis) if redis.preview_editor_id == console_id)
                    }) {
                        if let Some(WorkspaceTab::RedisBrowser(tab)) = self
                            .tabs
                            .iter_mut()
                            .find(|tab| matches!(tab, WorkspaceTab::RedisBrowser(redis) if redis.preview_editor_id == console_id))
                        {
                            tab.value_edit_revision = revision;
                        }
                        continue;
                    }
                    self.active_console_mut().semantic_diagnostics.clear();
                    if let Some(key) = self.editor_diagnostics_key() {
                        commands.push(Command::ScheduleDiagnostics(key));
                    }
                    if matches!(completion, CompletionAfterEdit::Suppress) {
                        self.clear_completion_request();
                        self.active_console_mut().completion = None;
                        continue;
                    }
                    if self.active_editor_mode() != EditorMode::Insert {
                        self.clear_completion_request();
                        self.active_console_mut().completion = None;
                        continue;
                    }
                    let (text, cursor) = self.active_editor_text_and_cursor();
                    if text.trim().is_empty() {
                        self.clear_completion_request();
                        self.active_console_mut().completion = None;
                        continue;
                    }
                    if !sql::should_offer_completion_for_dialect(
                        &text,
                        cursor,
                        self.editor_sql_dialect(),
                    ) {
                        self.clear_completion_request();
                        self.active_console_mut().completion = None;
                        continue;
                    }
                    let completion_is_open = self
                        .active_console_opt()
                        .is_some_and(|tab| tab.completion.is_some());
                    if text.as_bytes().get(cursor.saturating_sub(1)) == Some(&b'.')
                        || completion_is_open
                    {
                        commands.extend(self.complete_now(true));
                    } else if let Some(key) = self.completion_key() {
                        self.set_completion_request(false, Vec::new());
                        commands.push(Command::ScheduleCompletion(key));
                    }
                    continue;
                }
                EditorEffect::SaveRequested {
                    console_id,
                    revision,
                } => {
                    if let Some(index) = self.tabs.iter().position(|tab| {
                        matches!(tab, WorkspaceTab::RedisBrowser(redis) if redis.preview_editor_id == console_id)
                    }) {
                        let Ok(text) = self.editor.text(console_id) else {
                            continue;
                        };
                        let (tab_id, connection, value_type, preview_format) = match self.tabs.get(index) {
                            Some(WorkspaceTab::RedisBrowser(tab)) => {
                                let Some(connection) = self.redis_connection_for_target(&tab.target) else {
                                    self.notify_warning("Redis", "Redis is not connected");
                                    continue;
                                };
                                (tab.id, connection, tab.value_page.clone(), tab.format.selected)
                            }
                            _ => continue,
                        };
                        let crate::model::redis_browser::RedisValuePageState::Ready(page) = value_type else {
                            continue;
                        };
                        if !matches!(page.metadata.value_type, crate::db::redis::read::RedisType::String) {
                            self.notify_warning("Redis", "Only string values can be saved from text view");
                            continue;
                        }
                        let mut editor = crate::model::redis_object_editor::RedisObjectEditorState::edit_from_page(
                            tab_id, connection, &page,
                        );
                        editor.value.set(text);
                        let validation_error = match crate::value_preview::edit::validate_string(
                            editor.value.value(),
                            preview_format,
                        ) {
                            crate::value_preview::edit::EditValidation::Warning(error)
                                if matches!(
                                    preview_format.view,
                                    crate::value_preview::ValueView::Json
                                        | crate::value_preview::ValueView::Yaml
                                ) => Some(error),
                            _ => None,
                        };
                        let invalid = validation_error.is_some();
                        self.overlay = Some(Overlay::RedisValueSaveConfirm {
                            tab_id,
                            revision,
                            invalid,
                            validation_error,
                            focus: usize::from(invalid),
                            format: preview_format,
                        });
                    } else if self.is_temporary_console(console_id) {
                        self.notify_info("TEMP", "No autosave. Close the tab and choose Save copy to keep the SQL.");
                    } else if self.tabs.iter().any(|tab| tab.id() == console_id) {
                        self.notify_info("Editor", format!("Save requested (revision {revision})"));
                    }
                    continue;
                }
                EditorEffect::Yanked(text) => Action::CopyEditorYank(text),
                EditorEffect::ResizePane(resize) => Action::ResizePane(resize),
                EditorEffect::ResetPaneSizes => Action::ResetPaneSizes,
                EditorEffect::TogglePaneMaximized => Action::TogglePaneMaximized,
                EditorEffect::CopyStatement => {
                    if self.active_read_only_session_id().is_some() {
                        return self.copy_active_read_only_selection();
                    }
                    Action::CopyEditorStatement
                }
                EditorEffect::CopyBuffer => Action::CopyEditorBuffer,
                EditorEffect::Message(_)
                | EditorEffect::BackwardSearch
                | EditorEffect::ClearTransactionOutcome
                | EditorEffect::SetConnectionTarget(_)
                | EditorEffect::SetDatabaseTarget(_)
                | EditorEffect::SetSchemaTarget(_) => continue,
                EditorEffect::OpenTargetSelector => self
                    .active_console_opt()
                    .map_or(Action::OpenTargetSelector, |tab| {
                        Action::OpenConsoleTargetSelector { console_id: tab.id }
                    }),
                EditorEffect::OpenDatabaseSelector => Action::OpenDatabaseSelector,
                EditorEffect::ToggleTransaction => {
                    Action::SetTransactionMode(match self.active_console().transaction_mode {
                        TransactionMode::Auto => TransactionMode::Manual,
                        TransactionMode::Manual => TransactionMode::Auto,
                    })
                }
                EditorEffect::SetTransactionModeRequested { manual } => {
                    Action::SetTransactionMode(if manual {
                        TransactionMode::Manual
                    } else {
                        TransactionMode::Auto
                    })
                }
                EditorEffect::TransactionControl => Action::OpenTransactionControl,
                EditorEffect::Commit => Action::CommitTransaction,
                EditorEffect::Rollback => Action::RollbackTransaction,
                EditorEffect::SubstituteConfirmRequested { count } => {
                    self.overlay = Some(Overlay::SubstituteConfirm { remaining: count });
                    continue;
                }
                EditorEffect::FormatCurrent => {
                    self.format_current();
                    continue;
                }
                EditorEffect::RunCurrent => Action::RunActiveSql,
                EditorEffect::RunAll => Action::RunAllSql,
                EditorEffect::CloseConsole => Action::CloseActiveTab,
                EditorEffect::DeleteConsole => Action::RequestDeleteActiveConsole,
                EditorEffect::OpenSqlEditorList => Action::OpenSqlEditorList,
                EditorEffect::OpenNotificationHistory => Action::OpenNotificationHistory,
                EditorEffect::FocusPane(focus) => Action::Focus(focus),
                EditorEffect::FocusNext => Action::FocusNext,
                EditorEffect::NextTab => Action::NextTab,
                EditorEffect::PreviousTab => Action::PreviousTab,
                EditorEffect::ShowHelp => Action::ShowHelp,
                EditorEffect::Quit => Action::Quit,
            };
            commands.extend(self.update(action));
        }
        commands
    }

    pub(super) fn completion_key(&self) -> Option<CompletionScheduleKey> {
        if self.active_console_is_search_rest() {
            return None;
        }
        if self.active_editor_mode() != EditorMode::Insert {
            return None;
        }
        let tab = self.active_console_opt()?;
        let (text, cursor) = self.active_editor_text_and_cursor();
        let before_cursor = &text[..cursor.min(text.len())];
        if before_cursor.chars().count() < 2
            || !sql::should_offer_completion_for_dialect(&text, cursor, self.editor_sql_dialect())
        {
            return None;
        }
        Some(CompletionScheduleKey {
            console_id: tab.id,
            document_revision: self.active_editor_revision(),
            cursor,
            connection: tab.execution_connection.or_else(|| {
                tab.execution_target
                    .as_ref()
                    .and_then(|_| self.connection.active_identity())
            }),
            target: tab.execution_target.clone(),
            catalog_generation: self.explorer.catalog_generation,
        })
    }

    pub(super) fn search_rest_product(&self, profile_id: Uuid) -> &'static str {
        self.profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .map(|profile| crate::db::descriptor::descriptor(profile.kind).display_name)
            .unwrap_or("Search REST")
    }

    pub(crate) fn active_console_is_search_rest(&self) -> bool {
        self.active_console_opt()
            .and_then(|tab| tab.execution_target.as_ref())
            .is_some_and(|target| {
                self.profiles
                    .iter()
                    .any(|profile| profile.id == target.profile_id && profile.kind.is_search_rest())
            })
    }

    pub(super) fn editor_diagnostics_key(&self) -> Option<crate::sql::DiagnosticScheduleKey> {
        if self.active_console_is_search_rest() {
            return None;
        }
        let tab = self.active_console_opt()?;
        Some(crate::sql::DiagnosticScheduleKey {
            console_id: tab.id,
            document_revision: self.active_editor_revision(),
            connection: tab.execution_connection,
            target: tab.execution_target.clone(),
            dialect: self.editor_sql_dialect(),
            catalog_generation: self.explorer.catalog_generation,
        })
    }

    pub(super) fn diagnostic_analysis_command(
        &self,
        key: crate::sql::DiagnosticScheduleKey,
    ) -> Vec<Command> {
        let Some(tab) = self.active_console_opt() else {
            return Vec::new();
        };
        let text = self.active_editor_text().unwrap_or_default();
        let dialect = key.dialect;
        let context = tab.execution_target.as_ref().map(|target| {
            SemanticContext::new(
                dialect,
                Some(self.target_catalog_database(target).to_owned()),
                target.schema.clone(),
            )
        });
        let catalog = tab
            .execution_target
            .as_ref()
            .zip(context.as_ref())
            .map_or_else(CatalogSnapshot::default, |(target, context)| {
                self.semantic_catalog_snapshot(target, context)
            });
        vec![Command::AnalyzeDiagnostics {
            key,
            text,
            context: context
                .unwrap_or_else(|| SemanticContext::new(dialect, None::<String>, None::<String>)),
            catalog,
        }]
    }

    pub(super) fn completion_request_is_current(&self) -> bool {
        let Some(tab) = self.active_console_opt() else {
            return false;
        };
        let Some(request) = tab.completion_request.as_ref() else {
            return false;
        };
        request.revision == self.active_editor_revision()
            && request.cursor == self.active_editor_text_and_cursor().1
            && request.target == tab.execution_target
            && request.connection
                == tab.execution_connection.or_else(|| {
                    tab.execution_target
                        .as_ref()
                        .and_then(|_| self.connection.active_identity())
                })
    }

    pub(super) fn complete_now(&mut self, automatic: bool) -> Vec<Command> {
        if self.active_console_is_search_rest() {
            return Vec::new();
        }
        if self.active_console_opt().is_none() {
            return Vec::new();
        }
        if self.active_editor_mode() != EditorMode::Insert {
            self.active_console_mut().completion = None;
            return Vec::new();
        }
        let selected_identity = self
            .active_console_opt()
            .and_then(|tab| tab.completion.as_ref())
            .and_then(|popup| popup.candidates.get(popup.selected))
            .map(|candidate| {
                (
                    candidate.insert_text.clone(),
                    candidate.kind,
                    candidate.detail.clone(),
                )
            });
        let (text, cursor) = self.active_editor_text_and_cursor();
        if automatic
            && !sql::should_offer_completion_for_dialect(&text, cursor, self.editor_sql_dialect())
        {
            self.clear_completion_request();
            self.active_console_mut().completion = None;
            return Vec::new();
        }
        let completion_target = self
            .active_console_opt()
            .and_then(|tab| tab.execution_target.as_ref())
            .map(|target| {
                (
                    self.target_catalog_database(target).to_owned(),
                    target.schema.clone(),
                )
            });
        let completion_context = sql::CompletionContext {
            database: completion_target
                .as_ref()
                .map(|(database, _)| database.as_str()),
            schema: completion_target
                .as_ref()
                .and_then(|(_, schema)| schema.as_deref()),
        };
        let completion_profile_id = self
            .active_console_opt()
            .and_then(|tab| tab.execution_target.as_ref())
            .map(|target| target.profile_id);
        // Completion metadata is scoped to the editor target. Never fall back
        // to the active-profile compatibility projection: it may belong to a
        // different connection and would leak its objects into this editor.
        let empty_index = sql::CompletionIndex::default();
        let completion_index = completion_profile_id
            .and_then(|profile_id| self.explorer.completion_indexes.get(&profile_id))
            .unwrap_or(&empty_index);
        let dependencies = sql::completion_dependencies(
            &text,
            cursor,
            self.editor_sql_dialect(),
            completion_index,
            completion_context,
        );
        let candidates = sql::complete(
            &text,
            cursor,
            self.editor_sql_dialect(),
            completion_index,
            completion_context,
        );
        let mut commands = Vec::new();
        let has_catalog_session = self
            .active_console_opt()
            .and_then(|tab| tab.execution_target.as_ref())
            .is_some_and(|target| {
                self.sessions.get(target).is_some_and(|session| {
                    session.status == crate::model::session::SessionStatus::Connected
                })
            });
        for relation in dependencies
            .relation_children
            .iter()
            .filter(|_| has_catalog_session)
        {
            let owner = crate::model::explorer::ExplorerOwnerId::Catalog(relation.clone());
            let loaded = self
                .explorer
                .normalized
                .profiles
                .get(&relation.profile_id())
                .is_some_and(|profile| {
                    matches!(
                        profile.load_states.get(&owner),
                        Some(crate::model::explorer::ExplorerLoadState::Loaded {
                            next_cursor: None
                        })
                    )
                });
            if !loaded {
                if let Some(connection) = self
                    .explorer
                    .catalog_sessions
                    .get(&relation.profile_id())
                    .copied()
                {
                    commands.extend(self.start_catalog_request_for_connection(
                        connection,
                        CatalogTarget::relation_children(relation.clone()).unwrap(),
                        None,
                        CatalogRequestIntent::Completion,
                    ));
                }
            }
        }
        let relation_children = dependencies.relation_children;
        let Some(tab) = self.active_console_opt_mut() else {
            return Vec::new();
        };
        tab.completion = (!candidates.is_empty()).then_some(CompletionPopup {
            selected: selected_identity
                .as_ref()
                .and_then(|identity| {
                    candidates.iter().position(|candidate| {
                        (&candidate.insert_text, candidate.kind, &candidate.detail)
                            == (&identity.0, identity.1, &identity.2)
                    })
                })
                .unwrap_or(0),
            candidates,
        });
        self.set_completion_request(!automatic, relation_children);
        commands
    }

    fn active_editor_text_and_cursor(&self) -> (std::sync::Arc<String>, usize) {
        self.active_console_opt()
            .and_then(|tab| {
                self.editor
                    .sql_text_and_cursor(tab.id, self.editor_sql_dialect())
                    .ok()
            })
            .unwrap_or_default()
    }

    fn set_completion_request(
        &mut self,
        explicit: bool,
        relation_children: Vec<crate::db::catalog::CatalogId>,
    ) {
        let (_, cursor) = self.active_editor_text_and_cursor();
        let revision = self.active_editor_revision();
        let (connection, target) = self
            .active_console_opt()
            .map(|tab| {
                (
                    tab.execution_connection.or_else(|| {
                        tab.execution_target
                            .as_ref()
                            .and_then(|_| self.connection.active_identity())
                    }),
                    tab.execution_target.clone(),
                )
            })
            .unwrap_or((None, None));
        let generation = self.explorer.catalog_generation;
        if let Some(tab) = self.active_console_opt_mut() {
            tab.completion_request = Some(CompletionRequest {
                revision,
                cursor,
                connection,
                target,
                catalog_generation: generation,
                explicit,
                relation_children,
            });
        }
    }

    pub(super) fn clear_completion_request(&mut self) {
        if let Some(tab) = self.active_console_opt_mut() {
            tab.completion_request = None;
        }
    }

    pub(super) fn accept_completion(&mut self) -> Vec<Command> {
        if self.active_editor_mode() != EditorMode::Insert {
            self.active_console_mut().completion = None;
            return Vec::new();
        }
        let Some(id) = self.active_console_opt().map(|tab| tab.id) else {
            return Vec::new();
        };
        let waiting_for_relation_children = self
            .active_console_opt()
            .and_then(|tab| tab.completion_request.as_ref())
            .is_some_and(|request| !request.relation_children.is_empty());
        let Some(popup) = self.active_console_mut().completion.take() else {
            return Vec::new();
        };
        self.clear_completion_request();
        let Some(candidate) = popup.candidates.get(popup.selected).cloned() else {
            return Vec::new();
        };
        let mut insert_text = candidate.insert_text;
        let mut replace = candidate.replace;
        let needs_space = self.editor.text(id).ok().is_none_or(|text| {
            let Some(suffix) = text.get(replace.end..) else {
                return true;
            };
            if suffix.starts_with(' ') {
                replace.end += 1;
                insert_text.push(' ');
                return false;
            }
            if suffix.chars().next().is_some_and(char::is_whitespace) {
                return false;
            }
            !suffix
                .chars()
                .find(|character| !character.is_whitespace())
                .is_some_and(|character| matches!(character, '.' | ',' | ')' | ';'))
        });
        if needs_space {
            insert_text.push(' ');
        }
        if let Err(error) = self.editor.replace_range(
            id,
            replace,
            &insert_text,
            crate::editor::ReplacementCursor::EndOfInsertion,
        ) {
            self.notify_error("Editor", format!("Could not accept completion: {error}"));
            return Vec::new();
        }
        let (text, cursor) = self.active_editor_text_and_cursor();
        let starts_next_completion = insert_text
            .chars()
            .last()
            .is_some_and(|character| character.is_whitespace() || character == '.');
        let completion = if !waiting_for_relation_children
            && starts_next_completion
            && crate::sql::should_offer_completion_for_dialect(
                &text,
                cursor,
                self.editor_sql_dialect(),
            ) {
            CompletionAfterEdit::Schedule
        } else {
            CompletionAfterEdit::Suppress
        };
        let should_schedule_without_edit = matches!(completion, CompletionAfterEdit::Schedule)
            && self.active_console().completion_request.is_none()
            && self.completion_key().is_some();
        let mut commands = self.apply_editor_effects(completion);
        if should_schedule_without_edit
            && commands.is_empty()
            && let Some(key) = self.completion_key()
        {
            self.set_completion_request(false, Vec::new());
            commands.push(Command::ScheduleCompletion(key));
        }
        commands
    }

    pub(crate) fn editor_sql_dialect(&self) -> SqlDialect {
        let Some(kind) = self
            .active_console_opt()
            .and_then(|tab| tab.execution_target.as_ref())
            .and_then(|target| {
                self.profiles
                    .iter()
                    .find(|profile| profile.id == target.profile_id)
            })
            .map(|profile| profile.kind)
        else {
            return SqlDialect::Generic;
        };
        match kind {
            DatabaseKind::Postgres | DatabaseKind::CockroachDb => SqlDialect::Postgres,
            DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb => SqlDialect::MySql,
            DatabaseKind::Oracle => SqlDialect::Oracle,
            DatabaseKind::Sqlite => SqlDialect::Sqlite,
            DatabaseKind::DuckDb => SqlDialect::DuckDb,
            DatabaseKind::SqlServer => SqlDialect::SqlServer,
            DatabaseKind::Redis
            | DatabaseKind::Valkey
            | DatabaseKind::MongoDb
            | DatabaseKind::Elasticsearch
            | DatabaseKind::OpenSearch => SqlDialect::Generic,
            DatabaseKind::Snowflake => SqlDialect::Snowflake,
            DatabaseKind::BigQuery => SqlDialect::BigQuery,
            DatabaseKind::ClickHouse => SqlDialect::ClickHouse,
        }
    }

    pub(crate) fn sql_dialect(&self) -> SqlDialect {
        match self.active_profile().map(|profile| profile.kind) {
            Some(DatabaseKind::Postgres | DatabaseKind::CockroachDb) => SqlDialect::Postgres,
            Some(DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb) => {
                SqlDialect::MySql
            }
            Some(DatabaseKind::Oracle) => SqlDialect::Oracle,
            Some(DatabaseKind::Sqlite) => SqlDialect::Sqlite,
            Some(DatabaseKind::DuckDb) => SqlDialect::DuckDb,
            Some(DatabaseKind::SqlServer) => SqlDialect::SqlServer,
            Some(
                DatabaseKind::Redis
                | DatabaseKind::Valkey
                | DatabaseKind::MongoDb
                | DatabaseKind::Elasticsearch
                | DatabaseKind::OpenSearch,
            ) => SqlDialect::Generic,
            Some(DatabaseKind::Snowflake) => SqlDialect::Snowflake,
            Some(DatabaseKind::BigQuery) => SqlDialect::BigQuery,
            Some(DatabaseKind::ClickHouse) => SqlDialect::ClickHouse,
            None => SqlDialect::Generic,
        }
    }

    pub(crate) fn sql_history_dialect(&self, profile_id: Option<Uuid>) -> SqlDialect {
        let Some(profile_id) = profile_id else {
            return SqlDialect::Generic;
        };
        match self
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .map(|profile| profile.kind)
        {
            Some(DatabaseKind::Postgres | DatabaseKind::CockroachDb) => SqlDialect::Postgres,
            Some(DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb) => {
                SqlDialect::MySql
            }
            Some(DatabaseKind::Oracle) => SqlDialect::Oracle,
            Some(DatabaseKind::Sqlite) => SqlDialect::Sqlite,
            Some(DatabaseKind::DuckDb) => SqlDialect::DuckDb,
            Some(DatabaseKind::SqlServer) => SqlDialect::SqlServer,
            Some(
                DatabaseKind::Redis
                | DatabaseKind::Valkey
                | DatabaseKind::MongoDb
                | DatabaseKind::Elasticsearch
                | DatabaseKind::OpenSearch,
            )
            | None => SqlDialect::Generic,
            Some(DatabaseKind::Snowflake) => SqlDialect::Snowflake,
            Some(DatabaseKind::BigQuery) => SqlDialect::BigQuery,
            Some(DatabaseKind::ClickHouse) => SqlDialect::ClickHouse,
        }
    }

    pub(super) fn format_current(&mut self) {
        if self.active_console_is_search_rest() {
            self.notify_warning(
                "Format",
                "REST requests use native JSON; SQL formatting is unavailable",
            );
            return;
        }
        let Some(id) = self.active_console_opt().map(|tab| tab.id) else {
            return;
        };
        let dialect = self.editor_sql_dialect();
        let scope = match self.editor.current_scope(id, dialect) {
            Ok(Some(scope)) => scope,
            _ => {
                self.notify_warning("Format", "No SQL scope at cursor");
                return;
            }
        };
        if scope.kind == sql::ScopeKind::VisualBlock
            || matches!(scope.source, ScopeSource::Block(_))
        {
            self.notify_warning(
                "Format",
                "Visual Block formatting is unsupported; select a contiguous range",
            );
            return;
        }
        let formatted = match sql::format_sql(&scope.sql, dialect) {
            Ok(formatted) => formatted,
            Err(error) => {
                self.notify_error("Format", error.to_string());
                return;
            }
        };
        let ScopeSource::Contiguous(range) = scope.source else {
            return;
        };
        let result = if matches!(
            scope.kind,
            sql::ScopeKind::VisualChar | sql::ScopeKind::VisualLine
        ) {
            self.editor
                .replace_range_preserving_selection(id, range, &formatted)
        } else {
            self.editor.replace_range(
                id,
                range,
                &formatted,
                crate::editor::ReplacementCursor::Start,
            )
        };
        if let Err(error) = result {
            self.notify_error("Format", error.to_string());
        } else {
            self.notify_success("Format", "SQL formatted");
        }
    }
}
