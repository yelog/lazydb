use super::*;

impl App {
    pub(super) fn connect_for_execution(&mut self, pending: PendingExecution) -> Vec<Command> {
        let Some(target) = &pending.target else {
            return Vec::new();
        };
        // Another explicit run can select a different statement while the
        // connection is opening. Keep only that request on the same attempt.
        if let Some((identity, previous)) = self.pending_executions.get_mut(&pending.console_id)
            && previous.target == pending.target
            && self.connection.pending_identity() == Some(*identity)
        {
            *previous = pending;
            return Vec::new();
        }
        let commands =
            self.request_connection_target_for_editor_target(target.clone(), pending.console_id);
        if let Some(identity) = self.connection.pending_identity()
            && self.connection.pending_target.as_ref() == Some(target)
        {
            self.pending_executions
                .insert(pending.console_id, (identity, pending));
        }
        commands
    }

    pub(super) fn discard_pending_executions(&mut self, identity: ConnectionIdentity) {
        self.pending_executions
            .retain(|_, (expected, _)| *expected != identity);
    }

    pub(super) fn request_connection_target(&mut self, target: ExecutionTarget) -> Vec<Command> {
        self.request_connection_target_inner(target, None)
    }

    pub(super) fn request_connection_target_for_editor_target(
        &mut self,
        target: ExecutionTarget,
        console_id: Uuid,
    ) -> Vec<Command> {
        if !self.is_sql_editor_target(&target) {
            return Vec::new();
        }
        self.request_connection_target_inner(target, Some(console_id))
    }

    fn request_connection_target_inner(
        &mut self,
        target: ExecutionTarget,
        editor_target_console: Option<Uuid>,
    ) -> Vec<Command> {
        let profile_id = target.profile_id;
        self.sessions
            .advance_generation_to(self.connection_request_generation);
        self.sessions
            .advance_generation_to(self.connection.generation);
        self.sessions
            .advance_generation_to(self.connection.pending_generation.unwrap_or_default());
        if !self
            .profiles
            .iter()
            .any(|profile| profile.id == profile_id && target.is_valid(profile))
        {
            return Vec::new();
        }
        let session_request = self.sessions.request(target.clone());
        let Some(session_request) = session_request else {
            self.connection.error =
                Some("Connection generation exhausted; restart LazyDB to reconnect".into());
            return Vec::new();
        };
        let (identity, should_connect) = match session_request {
            crate::model::session::SessionRequest::Started(identity) => (identity, true),
            crate::model::session::SessionRequest::Existing(identity) => (identity, false),
        };
        let generation = identity.generation;
        if !should_connect
            && let Some(session) = self.sessions.get(&target).cloned()
            && session.status == crate::model::session::SessionStatus::Connected
        {
            self.connection.profile_id = Some(profile_id);
            self.connection.generation = generation;
            self.connection.target = Some(target.clone());
            self.connection.server = session.server;
            self.connection.mutation_capabilities = session.mutation_capabilities;
            self.connection.status = ConnectionStatus::Connected;
            self.connection.pending_profile_id = None;
            self.connection.pending_generation = None;
            self.connection.pending_target = None;
            self.explorer.active_profile = Some(profile_id);
            let catalog_session = self
                .explorer
                .catalog_sessions
                .get(&profile_id)
                .copied()
                .filter(|catalog_identity| {
                    self.catalog_session_can_serve_database(*catalog_identity, &target)
                });
            if catalog_session.is_none() {
                self.bind_catalog_session(identity);
            }
            if let Some(state) = self.explorer.normalized.profiles.get_mut(&profile_id) {
                state.status = ExplorerConnectionStatus::Online;
            }
            let mut commands = self.activate_profile_workspace(profile_id);
            if catalog_session.is_none() {
                commands.extend(self.rebind_principal_list(profile_id));
                commands.extend(self.dispatch_catalog_prefetch(identity));
            }
            commands.extend(self.dashboard_metadata_commands(identity));
            if self.is_active_relation_tab() {
                commands.extend(self.load_active_relation(false));
            }
            if matches!(
                self.tabs.get(self.active_tab),
                Some(WorkspaceTab::RedisBrowser(_))
            ) {
                commands.extend(self.ensure_redis_browser_loaded(self.active_tab, false));
            }
            return commands;
        }
        self.connection_request_generation = generation;
        self.connection.pending_profile_id = Some(profile_id);
        self.connection.pending_generation = Some(generation);
        self.connection.pending_target = Some(target.clone());
        self.pending_editor_target_switch =
            editor_target_console.map(|console_id| (console_id, profile_id, generation));
        self.connection.status = ConnectionStatus::Connecting;
        self.connection.owner_context = Default::default();
        self.connection.error = None;
        let mut commands = self.cancel_relation_requests_for_connection(Some(ConnectionIdentity {
            profile_id,
            generation,
        }));
        let console_id = editor_target_console
            .or_else(|| self.active_console_opt().map(|console| console.id))
            .unwrap_or(profile_id);
        if let Some(active_profile_id) = self.connection.profile_id.filter(|id| *id != profile_id)
            && let Some(state) = self
                .explorer
                .normalized
                .profiles
                .get_mut(&active_profile_id)
        {
            state.status = ExplorerConnectionStatus::Online;
        }
        if let Some(state) = self.explorer.normalized.profiles.get_mut(&profile_id) {
            state.status = ExplorerConnectionStatus::Linking;
            state.last_error = None;
        }
        self.connect_started_at = Some(Instant::now());
        if should_connect {
            commands.push(Command::Connect {
                profile_id,
                generation,
                target,
                console_id,
            });
        }
        commands
    }

    fn execution_target_candidates(&self, profile: &ConnectionProfile) -> Vec<ExecutionTarget> {
        let default = ExecutionTarget::from_profile(profile);
        let mut values = BTreeSet::new();
        if default.is_valid(profile) {
            values.insert((default.database.clone(), default.schema.clone()));
        }
        let default_is_connected = self.sessions.get(&default).is_some_and(|session| {
            session.status == crate::model::session::SessionStatus::Connected
        }) || (self.connection.status == ConnectionStatus::Connected
            && self.connection.pending_generation.is_none()
            && self.connection.target.as_ref() == Some(&default));
        if default_is_connected
            && let Some(state) = self.explorer.normalized.profiles.get(&profile.id)
        {
            for entry in state.catalog.entries().values() {
                let selectable = entry.kind == crate::db::catalog::CatalogKind::Schema
                    || (profile.kind.uses_database_as_schema()
                        && entry.kind == crate::db::catalog::CatalogKind::Database);
                if !selectable {
                    continue;
                }
                let Some(mut database) = entry.qualified_name.database.clone() else {
                    continue;
                };
                if profile.kind == DatabaseKind::BigQuery {
                    if profile.catalog_database() != Some(database.as_str()) {
                        continue;
                    }
                    database = default.database.clone();
                }
                let schema = match profile.kind {
                    DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb => {
                        Some(database.clone())
                    }
                    DatabaseKind::Oracle => entry.qualified_name.schema.clone(),
                    DatabaseKind::Postgres
                    | DatabaseKind::CockroachDb
                    | DatabaseKind::SqlServer
                    | DatabaseKind::Sqlite
                    | DatabaseKind::DuckDb
                    | DatabaseKind::Snowflake
                    | DatabaseKind::BigQuery => entry.qualified_name.schema.clone(),
                    DatabaseKind::Redis | DatabaseKind::Valkey | DatabaseKind::MongoDb => None,
                    DatabaseKind::Elasticsearch | DatabaseKind::OpenSearch => {
                        Some(database.clone())
                    }
                    DatabaseKind::ClickHouse => Some(database.clone()),
                };
                let candidate = ExecutionTarget {
                    profile_id: profile.id,
                    database,
                    schema,
                };
                if candidate.is_valid(profile) {
                    values.insert((candidate.database, candidate.schema));
                }
            }
        }
        values
            .into_iter()
            .map(|(database, schema)| ExecutionTarget {
                profile_id: profile.id,
                database,
                schema,
            })
            .collect()
    }

    pub(super) fn execution_target_candidates_all_profiles(&self) -> Vec<ExecutionTarget> {
        self.profiles
            .iter()
            .filter(|profile| profile.kind.is_relational() || profile.kind.is_search_rest())
            .flat_map(|profile| self.execution_target_candidates(profile))
            .collect()
    }

    pub(super) fn is_sql_editor_target(&self, target: &ExecutionTarget) -> bool {
        self.profiles.iter().any(|profile| {
            profile.id == target.profile_id
                && (profile.kind.is_relational() || profile.kind.is_search_rest())
                && target.is_valid(profile)
        })
    }

    pub(super) fn bind_console_target(
        &mut self,
        console_id: Uuid,
        target: impl Into<Option<ExecutionTarget>>,
    ) -> Vec<Command> {
        let target = target.into();
        if let Some(target) = &target {
            if !self.is_sql_editor_target(target) {
                return Vec::new();
            }
            let Some(profile) = self
                .profiles
                .iter()
                .find(|profile| profile.id == target.profile_id)
            else {
                return Vec::new();
            };
            if !target.is_valid(profile) {
                return Vec::new();
            }
        }
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id() == console_id)
            .and_then(WorkspaceTab::as_console_mut)
        else {
            return Vec::new();
        };
        if tab.query_running() {
            self.notify_warning("LazyDB", "Cannot change target while a query is running");
            return Vec::new();
        }
        if tab.transaction_state != TransactionState::Idle {
            self.notify_warning(
                "LazyDB",
                "Commit or roll back the active transaction before rebinding this console",
            );
            return Vec::new();
        }
        if tab.execution_target == target {
            return Vec::new();
        }
        if tab.has_result_changes() {
            self.notify_warning(
                "Result set",
                "Review result changes with Ctrl-S before changing the target",
            );
            return Vec::new();
        }
        // A late connection response must not rebind this console or run
        // a statement requested before the user changed its target.
        self.pending_executions.remove(&console_id);
        if self
            .pending_editor_target_switch
            .is_some_and(|(owner, _, _)| owner == console_id)
        {
            self.pending_editor_target_switch = None;
        }
        tab.result_edit = None;
        tab.execution_target = target.clone();
        tab.execution_connection = None;
        tab.query_status = QueryStatus::Idle;
        tab.outcome = None;
        tab.output.clear();
        tab.result_view = ResultView::Data;
        tab.reset_result_navigation(0);
        tab.pagination = ResultPagination::from_page(PageRequest::first(PageSize::default()), 0);
        tab.completion = None;
        tab.completion_request = None;
        tab.last_execution = None;
        tab.completed_source = None;
        tab.target_error = None;
        tab.semantic_diagnostics.clear();
        tab.derived = None;
        tab.query = DataQueryState::default();
        self.editor.open_read_only(tab.output_editor_id, "");
        if let Some(record) = self
            .sql_editors
            .iter_mut()
            .find(|record| record.id == console_id)
        {
            record.execution_target = target.clone();
        }
        self.sync_cached_console_target(console_id, target.as_ref());
        self.normalize_console_transaction_mode(console_id);
        if let Some(target) = &target {
            self.remember_target(target);
        }
        vec![self.persist_workspace_command()]
    }

    pub(super) fn sync_cached_console_name(&mut self, console_id: Uuid, name: &str) {
        for workspace in self.workspaces.values_mut() {
            if let Some(record) = workspace
                .sql_editors
                .iter_mut()
                .find(|record| record.id == console_id)
            {
                record.name = name.to_owned();
            }
            for tab in &mut workspace.tabs {
                if let Some(tab) = tab.as_console_mut().filter(|tab| tab.id == console_id) {
                    tab.name = name.to_owned();
                }
            }
        }
    }

    fn sync_cached_console_target(&mut self, console_id: Uuid, target: Option<&ExecutionTarget>) {
        for workspace in self.workspaces.values_mut() {
            if let Some(record) = workspace
                .sql_editors
                .iter_mut()
                .find(|record| record.id == console_id)
            {
                record.execution_target = target.cloned();
            }
            for tab in &mut workspace.tabs {
                if let Some(tab) = tab.as_console_mut().filter(|tab| tab.id == console_id) {
                    tab.execution_target = target.cloned();
                }
            }
        }
    }

    pub(super) fn sync_cached_console_state(&mut self, console_id: Uuid) {
        let Some(record) = self
            .sql_editors
            .iter()
            .find(|record| record.id == console_id)
            .cloned()
        else {
            return;
        };
        for workspace in self.workspaces.values_mut() {
            if let Some(cached) = workspace
                .sql_editors
                .iter_mut()
                .find(|cached| cached.id == console_id)
            {
                *cached = record.clone();
            }
            for tab in &mut workspace.tabs {
                if let Some(tab) = tab.as_console_mut().filter(|tab| tab.id == console_id) {
                    tab.name = record.name.clone();
                    tab.execution_target = record.execution_target.clone();
                    tab.transaction_mode = record.transaction_mode;
                }
            }
        }
    }

    pub(super) fn database_selector_candidates(
        &self,
        profile: &ConnectionProfile,
    ) -> Vec<ExecutionTarget> {
        let mut databases = self
            .execution_target_candidates(profile)
            .into_iter()
            .map(|target| target.database)
            .collect::<BTreeSet<_>>();
        if profile.kind == DatabaseKind::CockroachDb
            && let crate::profile::CatalogSelection::Selected(selected) =
                &profile.catalog_scope.databases
        {
            databases.extend(selected.iter().map(|database| database.name.clone()));
        }
        if let Some(state) = self.explorer.normalized.profiles.get(&profile.id) {
            for database in state
                .catalog
                .roots()
                .iter()
                .filter_map(|id| state.catalog.get(id))
                .filter_map(|entry| entry.qualified_name.database.clone())
            {
                databases.insert(database);
            }
        }
        databases
            .into_iter()
            .map(|database| ExecutionTarget {
                profile_id: profile.id,
                schema: match profile.kind {
                    DatabaseKind::MySql | DatabaseKind::MariaDb | DatabaseKind::TiDb => {
                        Some(database.clone())
                    }
                    DatabaseKind::Sqlite | DatabaseKind::DuckDb => Some("main".to_owned()),
                    DatabaseKind::Postgres
                    | DatabaseKind::CockroachDb
                    | DatabaseKind::SqlServer
                    | DatabaseKind::Oracle
                    | DatabaseKind::Snowflake
                    | DatabaseKind::BigQuery => None,
                    DatabaseKind::Redis | DatabaseKind::Valkey | DatabaseKind::MongoDb => None,
                    DatabaseKind::Elasticsearch | DatabaseKind::OpenSearch => {
                        Some(database.clone())
                    }
                    DatabaseKind::ClickHouse => Some(database.clone()),
                },
                database,
            })
            .filter(|target| target.is_valid(profile))
            .collect()
    }

    pub(super) fn cancel_relation_requests_for_connection(
        &mut self,
        next_connection: Option<ConnectionIdentity>,
    ) -> Vec<Command> {
        let mut commands = Vec::new();
        for tab in &mut self.tabs {
            let WorkspaceTab::Relation(tab) = tab else {
                continue;
            };
            for pending in [
                cancel_pending_relation(&mut tab.data),
                cancel_pending_relation(&mut tab.ddl),
            ] {
                if let Some(request) = pending
                    && next_connection.is_none_or(|connection| request.connection != connection)
                {
                    commands.push(Command::CancelRelationRequest(request));
                }
            }
        }
        commands
    }

    pub(super) fn cancel_relation_requests_for_profile(
        &mut self,
        profile_id: Uuid,
    ) -> Vec<Command> {
        let mut commands = Vec::new();
        for tab in &mut self.tabs {
            let WorkspaceTab::Relation(tab) = tab else {
                continue;
            };
            for pending in [
                cancel_pending_relation(&mut tab.data),
                cancel_pending_relation(&mut tab.ddl),
            ] {
                if let Some(request) = pending
                    && request.connection.profile_id == profile_id
                {
                    commands.push(Command::CancelRelationRequest(request));
                }
            }
        }
        commands
    }

    pub(super) fn retire_profile_connections(
        &mut self,
        profile_id: Uuid,
        runtime_active: Option<ConnectionIdentity>,
    ) -> Vec<Command> {
        self.pending_executions
            .retain(|_, (expected, _)| expected.profile_id != profile_id);
        let mut commands = self.cancel_relation_requests_for_profile(profile_id);
        let session_identities = self.sessions.identities_for_profile(profile_id);
        let active = self
            .connection
            .active_identity()
            .filter(|connection| connection.profile_id == profile_id);
        let pending = self
            .connection
            .pending_identity()
            .filter(|connection| connection.profile_id == profile_id);
        let mut identities = Vec::new();
        identities.extend(session_identities);
        if let Some(connection) = active {
            if !identities.contains(&connection) {
                identities.push(connection);
            }
            self.connection.profile_id = None;
            self.connection.generation = 0;
            self.connection.server = None;
            self.connection.mutation_capabilities = Default::default();
            self.connection.target = None;
            self.clear_active_catalog(profile_id);
            self.select_nearest_profile(profile_id);
        }
        if let Some(connection) = pending {
            if !identities.contains(&connection) {
                identities.push(connection);
            }
            self.connection.pending_profile_id = None;
            self.connection.pending_generation = None;
            self.connection.pending_target = None;
        }
        if let Some(connection) =
            runtime_active.filter(|connection| connection.profile_id == profile_id)
            && !identities.contains(&connection)
        {
            identities.push(connection);
        }
        if let Some(generation) = identities
            .iter()
            .map(|connection| connection.generation)
            .max()
        {
            self.connection_terminal_generation =
                self.connection_terminal_generation.max(generation);
            self.connection.error = None;
            self.connection.status = if self.connection.pending_profile_id.is_some() {
                ConnectionStatus::Connecting
            } else if self.connection.profile_id.is_some() {
                ConnectionStatus::Connected
            } else {
                ConnectionStatus::Disconnected
            };
        }
        commands.extend(
            identities
                .into_iter()
                .map(|connection| Command::Disconnect { connection })
                .collect::<Vec<_>>(),
        );
        commands
    }

    pub(super) fn database_command_identity(&self) -> Option<ConnectionIdentity> {
        if self.connection.status != ConnectionStatus::Connected
            || self.connection.pending_profile_id.is_some()
            || self.profile_operation_blocks_database_commands()
        {
            return None;
        }
        self.connection.active_identity()
    }

    pub(crate) fn catalog_edit_session(
        &self,
        profile_id: uuid::Uuid,
        database: Option<&str>,
    ) -> Option<crate::model::session::SessionState> {
        if let Some(identity) = self.connection.active_identity()
            && identity.profile_id == profile_id
            && self.connection.status == ConnectionStatus::Connected
            && let Some(target) = self.connection.target.clone()
            && database.is_none_or(|database| target.database == database)
        {
            return Some(crate::model::session::SessionState {
                target,
                identity,
                status: crate::model::session::SessionStatus::Connected,
                server: self.connection.server.clone(),
                mutation_capabilities: self.connection.mutation_capabilities.clone(),
                error: None,
            });
        }
        self.sessions
            .iter()
            .filter(|session| {
                session.identity.profile_id == profile_id
                    && session.status == crate::model::session::SessionStatus::Connected
                    && database.is_none_or(|database| session.target.database == database)
            })
            .find(|session| {
                self.explorer
                    .catalog_sessions
                    .get(&profile_id)
                    .is_some_and(|identity| *identity == session.identity)
            })
            .or_else(|| {
                self.sessions.iter().find(|session| {
                    session.identity.profile_id == profile_id
                        && session.status == crate::model::session::SessionStatus::Connected
                        && database.is_none_or(|database| session.target.database == database)
                })
            })
            .cloned()
    }

    pub(super) fn session_is_connected(&self, identity: ConnectionIdentity) -> bool {
        self.connection.active_identity() == Some(identity)
            || self
                .sessions
                .get_by_identity(identity)
                .is_some_and(|session| {
                    session.status == crate::model::session::SessionStatus::Connected
                })
    }

    pub(super) fn connection_identity_is_live(&self, identity: ConnectionIdentity) -> bool {
        self.sessions.get_by_identity(identity).is_some()
            || self.connection.active_identity() == Some(identity)
    }

    pub(super) fn catalog_session_can_serve_database(
        &self,
        identity: ConnectionIdentity,
        target: &ExecutionTarget,
    ) -> bool {
        if identity.profile_id != target.profile_id {
            return false;
        }
        self.sessions
            .get_by_identity(identity)
            .is_some_and(|session| {
                session.status == crate::model::session::SessionStatus::Connected
                    && session.target.database == target.database
            })
            || (self.connection.active_identity() == Some(identity)
                && self.connection.target.as_ref().is_some_and(|active| {
                    active.profile_id == target.profile_id && active.database == target.database
                }))
    }

    pub(super) fn console_query_matches(
        &self,
        tab_id: Uuid,
        generation: u64,
        connection: ConnectionIdentity,
    ) -> bool {
        self.console_query_owner_matches(tab_id, generation, connection)
            && self
                .tabs
                .iter()
                .find(|tab| tab.id() == tab_id)
                .and_then(WorkspaceTab::as_console)
                .is_some_and(|tab| {
                    // A derived result keeps the base generation. A late
                    // duplicate base reply must not replace that result.
                    (tab.derived.is_none() || tab.query_status.is_running())
                        && !matches!(
                            tab.query_status,
                            QueryStatus::Cancelled | QueryStatus::OutcomeUnknown
                        )
                        && !tab.has_result_changes()
                })
    }

    pub(super) fn console_query_owner_matches(
        &self,
        tab_id: Uuid,
        generation: u64,
        connection: ConnectionIdentity,
    ) -> bool {
        self.tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceTab::as_console)
            .is_some_and(|tab| {
                tab.generation == generation
                    && (tab.execution_connection == Some(connection)
                        || (tab.execution_connection.is_none()
                            && tab
                                .execution_target
                                .as_ref()
                                .is_none_or(|target| target.profile_id == connection.profile_id))
                        || tab.last_execution.as_ref().is_some_and(|last| {
                            last.draft.connection == connection
                                && last.draft.query_generation + 1 == generation
                        }))
            })
    }
}
