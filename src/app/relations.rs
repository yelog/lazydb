use super::*;

impl App {
    pub(super) fn load_active_relation(&mut self, refresh: bool) -> Vec<Command> {
        self.load_active_relation_with_page(refresh, None, false)
    }

    pub(super) fn refresh_active_relation(&mut self) -> Vec<Command> {
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        let relation = tab.descriptor.key.object_id.clone();
        if !tab.stale_native_identity {
            return self.load_active_relation(true);
        }
        let command = self.command_for_catalog_relation_resolution(relation.clone());
        if command.is_empty() {
            return Vec::new();
        }
        if let [Command::ResolveCatalogRelation { request_id, .. }] = command.as_slice() {
            self.pending_identity_refreshes
                .insert(*request_id, IdentityRefresh::ActiveRelation {});
        }
        command
    }

    pub(super) fn rebind_relation_tabs(
        &mut self,
        old_relation: &crate::db::catalog::CatalogId,
        descriptor: RelationDescriptor,
        connection: ConnectionIdentity,
    ) -> Vec<Command> {
        let console_id = self
            .active_console_opt()
            .map_or(Uuid::nil(), |console| console.id);
        let Some(scope) = self
            .profiles
            .iter()
            .find(|profile| profile.id == connection.profile_id)
            .map(|profile| profile.catalog_scope.clone())
        else {
            return Vec::new();
        };
        let mut commands = Vec::new();
        for workspace_tab in &mut self.tabs {
            let WorkspaceTab::Relation(tab) = workspace_tab else {
                continue;
            };
            if tab.descriptor.key.object_id != *old_relation
                || tab.descriptor.key.profile_id != connection.profile_id
            {
                continue;
            }
            let dirty =
                relation_has_pending_edits(tab) || tab.transaction_state != TransactionState::Idle;
            let old_data_request = cancel_pending_relation(&mut tab.data);
            let old_ddl_request = cancel_pending_relation(&mut tab.ddl);
            tab.rebind_descriptor(descriptor.clone(), dirty);
            if let Some(request) = old_data_request {
                commands.push(Command::CancelRelationRequest(request));
            }
            if let Some(request) = old_ddl_request {
                commands.push(Command::CancelRelationRequest(request));
            }
            if dirty
                || !relation_is_in_scope(tab, &scope)
                || tab.related.as_ref().is_some_and(|filter| {
                    filter.connection != connection
                        || filter.candidate.referenced_relation != tab.descriptor.qualified_name
                        || !crate::db::relationships::in_scope(&filter.source, &scope)
                })
            {
                continue;
            }
            let kind = match tab.view {
                RelationView::Data => RelationRequestKind::Preview,
                RelationView::Ddl => RelationRequestKind::Ddl,
            };
            let request = RelationRequest {
                tab_id: tab.id,
                console_id,
                tab_generation: tab.generation,
                request_id: tab.next_request_id,
                connection,
                relation: tab.descriptor.key.clone(),
                kind,
                scope: scope.clone(),
                options: tab.query.submitted.clone(),
                page: crate::model::pagination::PageRequest::at(
                    tab.pagination.page_size,
                    tab.pagination.offset,
                ),
            };
            tab.next_request_id = tab.next_request_id.saturating_add(1);
            match kind {
                RelationRequestKind::Preview => {
                    tab.data = RelationLoad::Loading {
                        request: request.clone(),
                        previous: None,
                    };
                    commands.push(match &tab.related {
                        Some(filter) => Command::LoadRelatedPreview(request, filter.clone()),
                        None => Command::LoadRelationPreview(request),
                    });
                }
                RelationRequestKind::Ddl => {
                    tab.ddl = RelationLoad::Loading {
                        request: request.clone(),
                        previous: None,
                    };
                    commands.push(Command::LoadRelationDdl(request));
                }
            }
        }
        commands
    }

    pub(super) fn load_active_relation_with_page(
        &mut self,
        refresh: bool,
        requested_page: Option<crate::model::pagination::PageRequest>,
        forward: bool,
    ) -> Vec<Command> {
        self.load_relation_with_options(refresh, requested_page, forward, None)
    }

    pub(super) fn load_relation_with_options(
        &mut self,
        refresh: bool,
        requested_page: Option<PageRequest>,
        forward: bool,
        options: Option<DataQueryOptions>,
    ) -> Vec<Command> {
        if self.active_relation_is_mongodb() {
            return self.load_active_mongo_relation(refresh, requested_page);
        }
        let native_search = self.tabs.get(self.active_tab).is_some_and(|tab| {
            matches!(tab, WorkspaceTab::Relation(tab) if self.profiles.iter().any(|profile| profile.id == tab.descriptor.key.profile_id && profile.kind.is_search_rest()))
        });
        if native_search
            && let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab)
        {
            tab.query.capability = DataQueryCapability::Unavailable(
                "Use Query DSL in the REST console to filter or sort documents".into(),
            );
            // Opening via Explorer, navigation, or a restored tab can request
            // DDL even though search indices only expose the document view.
            tab.view = RelationView::Data;
        }
        let console_id = self
            .tabs
            .get(self.active_tab)
            .map_or(Uuid::nil(), WorkspaceTab::id);
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab)
            && (tab.transaction_state != TransactionState::Idle || relation_has_pending_edits(tab))
        {
            self.notify_warning(
                "Relation",
                "Commit or discard relation edits before refreshing",
            );
            return Vec::new();
        }
        let (target, database_is_specified, stale_native_identity, relation, profile) = {
            let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
                return Vec::new();
            };
            let Some(profile) = self
                .profiles
                .iter()
                .find(|profile| profile.id == tab.descriptor.key.profile_id)
                .cloned()
            else {
                return Vec::new();
            };
            (
                relation_execution_target(tab, &profile),
                tab.descriptor.qualified_name.database.is_some(),
                tab.stale_native_identity,
                tab.descriptor.key.clone(),
                profile,
            )
        };
        let connection = target.as_ref().and_then(|target| {
            self.sessions
                .get(target)
                .filter(|session| session.status == crate::model::session::SessionStatus::Connected)
                .map(|session| session.identity)
        });
        let connection = connection.or_else(|| {
            self.connection.active_identity().filter(|identity| {
                identity.profile_id == relation.profile_id
                    && (!database_is_specified
                        || self.connection.target.as_ref() == target.as_ref())
            })
        });
        // Relationship reads are already qualified. Keep the source session across
        // schemas and never transfer a key to a newly connected instance.
        let connection = if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab)
            && let Some(filter) = &tab.related
        {
            if !self.session_is_connected(filter.connection)
                || !crate::db::relationships::in_scope(&filter.source, &profile.catalog_scope)
                || filter.candidate.referenced_relation != tab.descriptor.qualified_name
            {
                self.notify_warning(
                    "Related rows",
                    "Source session or table changed. Open the relationship again",
                );
                return Vec::new();
            }
            Some(filter.connection)
        } else {
            connection
        };
        let Some(connection) = connection else {
            let Some(target) = target.or_else(|| {
                (!database_is_specified)
                    .then(|| self.connection.target.clone())
                    .flatten()
            }) else {
                return Vec::new();
            };
            let commands = self.request_connection_target(target.clone());
            if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) {
                tab.preparation =
                    crate::model::relation::RelationPreparation::WaitingForSession { target };
                if options.is_some() {
                    tab.query.error = Some("Press Enter to apply after connecting".into());
                }
            }
            return commands;
        };
        if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) {
            tab.preparation = crate::model::relation::RelationPreparation::Idle;
        }
        if stale_native_identity {
            return Vec::new();
        }
        let in_scope = self.tabs.get(self.active_tab).is_some_and(|tab| {
            matches!(tab, WorkspaceTab::Relation(tab) if relation_is_in_scope(tab, &profile.catalog_scope))
        });
        if !in_scope {
            return Vec::new();
        }
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return Vec::new();
        };
        // Refresh requests page one, but the grid still displays the loaded
        // page until success. Refreshing DDL should not reset the data grid.
        let requested_page = if refresh
            && requested_page.is_none()
            && tab.view == RelationView::Data
            && tab.loaded_request.is_some()
        {
            Some(PageRequest::first(tab.pagination.page_size))
        } else {
            requested_page
        };
        if refresh && requested_page.is_none() && tab.view == RelationView::Data {
            tab.pagination = crate::model::pagination::ResultPagination::from_page(
                crate::model::pagination::PageRequest::first(tab.pagination.page_size),
                0,
            );
            tab.pagination.total = crate::model::pagination::TotalRows::LowerBound(0);
            tab.grid.selected_row = 0;
            tab.grid.row_offset = 0;
        }
        let kind = match tab.view {
            RelationView::Data => RelationRequestKind::Preview,
            RelationView::Ddl => RelationRequestKind::Ddl,
        };
        let should_load = match tab.view {
            RelationView::Data => {
                refresh
                    || matches!(
                        tab.data,
                        RelationLoad::Empty
                            | RelationLoad::Failed { .. }
                            | RelationLoad::Cancelled { .. }
                    )
            }
            RelationView::Ddl => {
                refresh
                    || matches!(
                        tab.ddl,
                        RelationLoad::Empty | RelationLoad::Cancelled { .. }
                    )
            }
        };
        if !should_load {
            return Vec::new();
        }
        let previous_request = match tab.view {
            RelationView::Data => pending_relation_request(&tab.data),
            RelationView::Ddl => pending_relation_request(&tab.ddl),
        };
        let request = RelationRequest {
            tab_id: tab.id,
            console_id,
            tab_generation: tab.generation,
            request_id: tab.next_request_id,
            connection,
            relation: tab.descriptor.key.clone(),
            kind,
            scope: profile.catalog_scope.clone(),
            options: options.unwrap_or_else(|| tab.query.submitted.clone()),
            page: requested_page.unwrap_or(crate::model::pagination::PageRequest::at(
                tab.pagination.page_size,
                tab.pagination.offset,
            )),
        };
        tab.next_request_id = tab.next_request_id.saturating_add(1);
        match kind {
            RelationRequestKind::Preview => {
                let boundary = if forward && tab.related.is_none()
                    && tab.descriptor.kind == CatalogKind::Table
                    // A commit can change the last key without reloading the preview.
                    && tab.edit.as_ref().is_none_or(|edit| edit.display_revision == 0)
                    && let RelationLoad::Ready(previous) = &tab.data
                    && previous.attribution.connection == request.connection
                    && previous.attribution.scope == request.scope
                    && tab.pagination == previous.value.pagination
                {
                    crate::db::preview_seek::next_boundary(
                        profile.kind,
                        &request.options,
                        &previous.value,
                        request.page,
                    )
                } else {
                    None
                };
                let previous = match std::mem::replace(&mut tab.data, RelationLoad::Empty) {
                    RelationLoad::Ready(snapshot) => Some(snapshot),
                    RelationLoad::Loading { previous, .. }
                    | RelationLoad::Failed { previous, .. }
                    | RelationLoad::Cancelled { previous } => previous,
                    RelationLoad::Empty => None,
                };
                tab.data = RelationLoad::Loading {
                    request: request.clone(),
                    previous,
                };
                previous_request
                    .map(Command::CancelRelationRequest)
                    .into_iter()
                    .chain([match boundary {
                        Some(key) => Command::LoadRelationPreviewAfter(request, key),
                        None => match &tab.related {
                            Some(filter) => Command::LoadRelatedPreview(request, filter.clone()),
                            None => Command::LoadRelationPreview(request),
                        },
                    }])
                    .collect()
            }
            RelationRequestKind::Ddl => {
                let previous = match std::mem::replace(&mut tab.ddl, RelationLoad::Empty) {
                    RelationLoad::Ready(snapshot) => Some(snapshot),
                    RelationLoad::Loading { previous, .. }
                    | RelationLoad::Failed { previous, .. }
                    | RelationLoad::Cancelled { previous } => previous,
                    RelationLoad::Empty => None,
                };
                tab.ddl = RelationLoad::Loading {
                    request: request.clone(),
                    previous,
                };
                previous_request
                    .map(Command::CancelRelationRequest)
                    .into_iter()
                    .chain([Command::LoadRelationDdl(request)])
                    .collect()
            }
        }
    }

    pub(crate) fn active_relation_is_mongodb(&self) -> bool {
        match self.tabs.get(self.active_tab) {
            Some(WorkspaceTab::Relation(tab)) => self
                .profiles
                .iter()
                .find(|profile| profile.id == tab.descriptor.key.profile_id)
                .is_some_and(|profile| profile.kind == DatabaseKind::MongoDb),
            _ => false,
        }
    }

    /// Loads the active MongoDB relation tab through the document preview path.
    ///
    /// A MongoDB relation is addressed directly by its namespace, so it skips the
    /// SQL catalog scope, descriptor resolution and SQL preview options; the page
    /// request carries the offset and size the grid asks for.
    fn load_active_mongo_relation(
        &mut self,
        refresh: bool,
        requested_page: Option<crate::model::pagination::PageRequest>,
    ) -> Vec<Command> {
        match self.tabs.get(self.active_tab) {
            Some(WorkspaceTab::Relation(tab)) if tab.view == RelationView::Ddl => {
                return self.load_active_mongo_structure(refresh);
            }
            Some(WorkspaceTab::Relation(_)) => {}
            _ => return Vec::new(),
        }
        let console_id = self
            .tabs
            .get(self.active_tab)
            .map_or(Uuid::nil(), WorkspaceTab::id);
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
            return Vec::new();
        };
        if tab.transaction_state != TransactionState::Idle || relation_has_pending_edits(tab) {
            self.notify_warning(
                "Relation",
                "Commit or discard relation edits before refreshing",
            );
            return Vec::new();
        }
        let profile_id = tab.descriptor.key.profile_id;
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .cloned()
        else {
            return Vec::new();
        };
        let Some(connection) = self
            .sessions
            .identities_for_profile(profile_id)
            .into_iter()
            .next()
        else {
            return Vec::new();
        };
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return Vec::new();
        };
        if refresh && requested_page.is_none() {
            tab.pagination = crate::model::pagination::ResultPagination::from_page(
                crate::model::pagination::PageRequest::first(tab.pagination.page_size),
                0,
            );
            tab.pagination.total = crate::model::pagination::TotalRows::LowerBound(0);
            tab.grid.selected_row = 0;
            tab.grid.row_offset = 0;
        }
        let should_load = refresh
            || matches!(
                tab.data,
                RelationLoad::Empty | RelationLoad::Failed { .. } | RelationLoad::Cancelled { .. }
            );
        if !should_load {
            return Vec::new();
        }
        let previous_request = pending_relation_request(&tab.data);
        let previous = match std::mem::replace(&mut tab.data, RelationLoad::Empty) {
            RelationLoad::Ready(snapshot) => Some(snapshot),
            RelationLoad::Loading { previous, .. }
            | RelationLoad::Failed { previous, .. }
            | RelationLoad::Cancelled { previous } => previous,
            RelationLoad::Empty => None,
        };
        let request = RelationRequest {
            tab_id: tab.id,
            console_id,
            tab_generation: tab.generation,
            request_id: tab.next_request_id,
            connection,
            relation: tab.descriptor.key.clone(),
            kind: RelationRequestKind::Preview,
            scope: profile.catalog_scope.clone(),
            options: tab.query.submitted.clone(),
            page: requested_page.unwrap_or(crate::model::pagination::PageRequest::at(
                tab.pagination.page_size,
                tab.pagination.offset,
            )),
        };
        tab.next_request_id = tab.next_request_id.saturating_add(1);
        tab.data = RelationLoad::Loading {
            request: request.clone(),
            previous,
        };
        previous_request
            .map(Command::CancelRelationRequest)
            .into_iter()
            .chain([Command::LoadMongoRelationPreview(request)])
            .collect()
    }

    /// Loads the structure report for a MongoDB relation tab shown on DDL.
    ///
    /// A collection reuses the relation DDL view, whose text is the structure
    /// report: the real metadata plus, when the DATA grid has loaded a page, the
    /// schema inferred from that page.
    fn load_active_mongo_structure(&mut self, refresh: bool) -> Vec<Command> {
        let console_id = self
            .tabs
            .get(self.active_tab)
            .map_or(Uuid::nil(), WorkspaceTab::id);
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(self.active_tab) else {
            return Vec::new();
        };
        if tab.view != RelationView::Ddl {
            return Vec::new();
        }
        let profile_id = tab.descriptor.key.profile_id;
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .cloned()
        else {
            return Vec::new();
        };
        let Some(connection) = self
            .sessions
            .identities_for_profile(profile_id)
            .into_iter()
            .next()
        else {
            return Vec::new();
        };
        let should_load = refresh
            || tab.ddl_refresh_needed
            || matches!(
                tab.ddl,
                RelationLoad::Empty | RelationLoad::Cancelled { .. }
            );
        if !should_load {
            return Vec::new();
        }
        let page = crate::model::pagination::PageRequest::at(
            tab.pagination.page_size,
            tab.pagination.offset,
        );
        // Keep the exact BSON source for the DATA grid's schema report. The
        // metadata request must not fetch a newer page in the background.
        let documents = matches!(tab.data, RelationLoad::Ready(_))
            .then(|| tab.mongodb_documents.clone())
            .flatten();
        let previous_request = pending_relation_request(&tab.ddl);
        let previous = match std::mem::replace(&mut tab.ddl, RelationLoad::Empty) {
            RelationLoad::Ready(snapshot) => Some(snapshot),
            RelationLoad::Loading { previous, .. }
            | RelationLoad::Failed { previous, .. }
            | RelationLoad::Cancelled { previous } => previous,
            RelationLoad::Empty => None,
        };
        let request = RelationRequest {
            tab_id: tab.id,
            console_id,
            tab_generation: tab.generation,
            request_id: tab.next_request_id,
            connection,
            relation: tab.descriptor.key.clone(),
            kind: RelationRequestKind::Ddl,
            scope: profile.catalog_scope.clone(),
            options: tab.query.submitted.clone(),
            page,
        };
        tab.next_request_id = tab.next_request_id.saturating_add(1);
        tab.ddl = RelationLoad::Loading {
            request: request.clone(),
            previous,
        };
        previous_request
            .map(Command::CancelRelationRequest)
            .into_iter()
            .chain([Command::LoadMongoRelationStructure { request, documents }])
            .collect()
    }

    /// Fills the DATA grid of a MongoDB relation with one page and keeps the
    /// BSON documents the rows were mapped from.
    ///
    /// Staleness is decided by the same guard the SQL preview uses, so a late
    /// page can never replace a newer one or install its documents next to rows
    /// that came from another request.
    pub(super) fn mongo_relation_preview_loaded(
        &mut self,
        request: RelationRequest,
        preview: crate::db::RelationPreview,
        documents: Vec<crate::db::mongodb::types::MongoDocument>,
    ) -> Vec<Command> {
        let tab_id = request.tab_id;
        let is_current = self.tabs.iter().any(|tab| match tab {
            WorkspaceTab::Relation(tab) => {
                tab.id == tab_id && self.relation_result_is_current(&request, tab)
            }
            _ => false,
        });
        let commands = self.accept_relation(request, Ok(RelationSnapshot::Preview(preview)));
        if !is_current {
            return commands;
        }
        if let Some(index) = self.tabs.iter().position(|tab| tab.id() == tab_id) {
            if let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(index)
                && matches!(tab.data, RelationLoad::Ready(_))
            {
                tab.mongodb_documents = Some(documents);
                tab.ddl_refresh_needed = true;
            }
        }
        if self.active_tab_id() == Some(tab_id) {
            self.refresh_active_data_query_completion();
        }
        commands
    }

    /// Fills the DDL view of a MongoDB relation with its structure report.
    ///
    /// The report text and the `RelationDdl` wrapper go through exactly the same
    /// `tab.ddl` slot and read-only editor the SQL DDL path uses.
    pub(super) fn mongo_relation_structure_loaded(
        &mut self,
        request: RelationRequest,
        result: Result<Box<crate::model::mongodb_structure::MongoStructureSnapshot>, String>,
    ) -> Vec<Command> {
        let Some(tab_index) = self.tabs.iter().position(|tab| match tab {
            WorkspaceTab::Relation(tab) => tab.id == request.tab_id,
            _ => false,
        }) else {
            return Vec::new();
        };
        let is_current = self.tabs.get(tab_index).is_some_and(|tab| match tab {
            WorkspaceTab::Relation(tab) => self.relation_result_is_current(&request, tab),
            _ => false,
        });
        if !is_current {
            return Vec::new();
        }
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(tab_index) else {
            return Vec::new();
        };
        let failure = match result {
            Ok(snapshot) => {
                let text = crate::model::mongodb_structure::render_report(&snapshot);
                match crate::model::mongodb_structure::relation_ddl(
                    &request,
                    &tab.descriptor,
                    text.clone(),
                ) {
                    Ok(ddl) => {
                        tab.ddl = RelationLoad::Ready(crate::model::relation::OwnedSnapshot {
                            value: std::sync::Arc::new(ddl),
                            attribution: crate::model::relation::SnapshotAttribution {
                                connection: request.connection,
                                profile_id: request.connection.profile_id,
                                scope: request.scope.clone(),
                            },
                        });
                        tab.ddl_refresh_needed = false;
                        let _ = self
                            .editor
                            .set_read_only_text(tab.ddl_editor_id, &text, false);
                        None
                    }
                    Err(error) => Some(error),
                }
            }
            Err(message) => Some(message),
        };
        let Some(failure) = failure else {
            return Vec::new();
        };
        let message = format!("Could not load collection structure: {failure}");
        let previous = match std::mem::replace(&mut tab.ddl, RelationLoad::Empty) {
            RelationLoad::Ready(snapshot) => Some(snapshot),
            RelationLoad::Loading { previous, .. }
            | RelationLoad::Failed { previous, .. }
            | RelationLoad::Cancelled { previous } => previous,
            RelationLoad::Empty => None,
        };
        tab.ddl = RelationLoad::Failed {
            message: message.clone(),
            previous,
        };
        self.notify_error("Relation", &message);
        Vec::new()
    }

    pub(super) fn relation_page(&mut self, action: Action) -> Vec<Command> {
        let page = {
            let Some(WorkspaceTab::Relation(tab)) = self.tabs.get(self.active_tab) else {
                return Vec::new();
            };
            if tab.view != RelationView::Data {
                return Vec::new();
            }
            if matches!(tab.data, RelationLoad::Loading { .. }) {
                return Vec::new();
            }
            if relation_page_blocked_by_edits(tab) {
                self.notify_warning(
                    "Relation",
                    "Commit or discard relation edits before changing pages",
                );
                return Vec::new();
            }
            match action {
                Action::RelationFirstPage => tab.pagination.first_request(),
                Action::RelationPreviousPage => tab.short_page_offsets.previous(tab.pagination),
                Action::RelationNextPage => tab.pagination.next_request(),
                Action::RelationLastPage => tab.pagination.last_request(),
                Action::SetRelationPageSize(size) => {
                    Some(crate::model::pagination::PageRequest::first(size))
                }
                _ => None,
            }
        };
        let Some(page) = page else {
            return Vec::new();
        };
        self.load_active_relation_with_page(
            true,
            Some(page),
            matches!(action, Action::RelationNextPage),
        )
    }

    pub(super) fn accept_relation(
        &mut self,
        request: RelationRequest,
        result: Result<RelationSnapshot, String>,
    ) -> Vec<Command> {
        let Some(tab_index) = self.tabs.iter().position(|tab| {
            match tab {
                WorkspaceTab::Relation(tab) if tab.id == request.tab_id => Some(tab),
                _ => None,
            }
            .is_some()
        }) else {
            return Vec::new();
        };
        let current = match &self.tabs[tab_index] {
            WorkspaceTab::Relation(tab) => tab,
            _ => return Vec::new(),
        };
        if !self.relation_result_is_current(&request, current) {
            return Vec::new();
        }
        // Compare the target before installing the requested DDL. A first
        // metadata load is expected to change the target's metadata field.
        let save_target_matches = current
            .edit
            .as_ref()
            .and_then(|edit| edit.save_after_metadata_load.as_ref())
            .is_some_and(|save| {
                save.request_id == request.request_id
                    && save.transaction_generation == current.transaction_generation
                    && current.transaction_state == TransactionState::Idle
                    && save.target.connection == Some(request.connection)
                    && self.review_target(request.tab_id).as_ref() == Some(&save.target)
            });
        let needs_edit_session = self.profiles.iter().any(|profile| {
            profile.id == request.connection.profile_id
                && (profile.kind == DatabaseKind::MongoDb
                    || (!profile.read_only
                        && current.descriptor.kind == CatalogKind::Table
                        && crate::db::capabilities::supports_grid_mutations(profile.kind)))
        });
        let Some(WorkspaceTab::Relation(tab)) = self.tabs.get_mut(tab_index) else {
            return Vec::new();
        };
        let mut continue_save = false;
        let mut continue_paste = false;
        let mut metadata_error = None;
        match (request.kind, result) {
            (RelationRequestKind::Preview, Ok(RelationSnapshot::Preview(mut snapshot))) => {
                // relation_result_is_current checked the pending request, tab and connection.
                if request.page.offset != 0 && request.page.size == tab.pagination.page_size {
                    snapshot.pagination.retain_known_total(tab.pagination.total);
                }
                let snapshot = std::sync::Arc::new(snapshot);
                tab.edit = if needs_edit_session {
                    match RelationEditSession::from_preview(&snapshot) {
                        Ok(edit) => edit,
                        Err(message) => return self.accept_relation(request, Err(message)),
                    }
                } else {
                    None
                };
                tab.pagination = snapshot.pagination;
                tab.query.submitted.clone_from(&request.options);
                tab.short_page_offsets.record(tab.pagination);
                tab.data_revision = tab.data_revision.wrapping_add(1);
                tab.loaded_request = Some(Box::new(request.clone()));
                let cleared = tab.clear_related_request.take() == Some(request.request_id);
                if cleared {
                    tab.related = None;
                }
                if let Some(origin) = tab.related_origin.take()
                    && self.active_tab == tab_index
                {
                    self.navigation_history.push(*origin);
                }
                tab.grid.selection_anchor = None;
                tab.grid.selected_row = 0;
                tab.grid.row_offset = 0;
                tab.data = RelationLoad::Ready(crate::model::relation::OwnedSnapshot {
                    value: snapshot,
                    attribution: crate::model::relation::SnapshotAttribution {
                        connection: request.connection,
                        profile_id: request.connection.profile_id,
                        scope: request.scope.clone(),
                    },
                });
                if cleared && self.active_tab == tab_index {
                    self.notify_info(
                        "Related rows",
                        "Relationship removed. Results now include all rows matching your WHERE.",
                    );
                }
            }
            (RelationRequestKind::Ddl, Ok(RelationSnapshot::Ddl(snapshot))) => {
                if matches!(&tab.ddl, RelationLoad::Loading { request: pending, .. } if pending == &request)
                {
                    let ddl_text = snapshot.sql.clone();
                    tab.ddl = RelationLoad::Ready(crate::model::relation::OwnedSnapshot {
                        value: snapshot.into(),
                        attribution: crate::model::relation::SnapshotAttribution {
                            connection: request.connection,
                            profile_id: request.connection.profile_id,
                            scope: request.scope.clone(),
                        },
                    });
                    tab.ddl_refresh_needed = false;
                    let _ = self
                        .editor
                        .set_read_only_text(tab.ddl_editor_id, &ddl_text, false);
                    if let Some(edit) = tab.edit.as_mut() {
                        if let Some(save) = edit.save_after_metadata_load.take() {
                            continue_save =
                                save_target_matches && save.edit_snapshot == edit.review_snapshot();
                            if !continue_save {
                                metadata_error = Some(
                                    "Edits or target changed while loading table columns. Review the changes again before saving".to_owned(),
                                );
                            }
                        }
                        continue_paste = edit.paste_after_metadata_load.take()
                            == Some((
                                request.request_id,
                                tab.grid.selected_row,
                                edit.display_revision,
                            ));
                    }
                }
            }
            (RelationRequestKind::Preview, Err(message)) => {
                tab.related_origin = None;
                tab.clear_related_request = None;
                if let RelationLoad::Loading {
                    previous,
                    request: pending,
                } = &mut tab.data
                    && pending == &request
                {
                    tab.data = RelationLoad::Failed {
                        message,
                        previous: previous.take(),
                    };
                }
            }
            (RelationRequestKind::Ddl, Err(message)) => {
                if let RelationLoad::Loading {
                    previous,
                    request: pending,
                } = &mut tab.ddl
                    && pending == &request
                {
                    let save_after_metadata_load = tab.edit.as_mut().is_some_and(|edit| {
                        edit.paste_after_metadata_load = None;
                        edit.save_after_metadata_load.take().is_some()
                    });
                    metadata_error = Some(if save_after_metadata_load {
                        format!("Could not load relation metadata for saving: {message}")
                    } else {
                        format!("Could not load relation DDL: {message}")
                    });
                    tab.ddl = RelationLoad::Failed {
                        message,
                        previous: previous.take(),
                    };
                }
            }
            _ => {}
        }
        let review = self
            .resolving_deferred
            .filter(|prompt| prompt.target == DeferredTransactionTarget::Relation(request.tab_id));
        if let Some(message) = metadata_error {
            if let Some(prompt) = review {
                self.cancel_deferred(prompt.intent);
            }
            self.notify_error("Relation", message);
            return Vec::new();
        }
        if continue_save && (tab_index == self.active_tab || review.is_some()) {
            let commands = self.relation_commit_for_tab(true, Some(request.tab_id));
            if review.is_some() && commands.is_empty() {
                self.resolving_deferred = None;
            }
            return commands;
        }
        if continue_paste
            && tab_index == self.active_tab
            && self.overlay.is_none()
            && self.focus == Focus::Results
        {
            return self.relation_paste();
        }
        Vec::new()
    }

    fn relation_result_is_current(&self, request: &RelationRequest, tab: &RelationTab) -> bool {
        tab.id == request.tab_id
            && tab.generation == request.tab_generation
            && (self.sessions.get_by_identity(request.connection).is_some()
                || self.connection.active_identity() == Some(request.connection))
            && tab.descriptor.key == request.relation
            && tab.related.as_ref().is_none_or(|filter| {
                self.profiles.iter().any(|p| {
                    p.id == request.connection.profile_id
                        && p.catalog_scope == request.scope
                        && crate::db::relationships::in_scope(&filter.source, &p.catalog_scope)
                })
            })
            && match request.kind {
                RelationRequestKind::Preview => {
                    matches!(&tab.data, RelationLoad::Loading { request: pending, .. } if pending == request)
                }
                RelationRequestKind::Ddl => matches!(
                    &tab.ddl,
                    RelationLoad::Loading { request: pending, .. } if pending == request
                ),
            }
            && self
                .profiles
                .iter()
                .find(|profile| profile.id == request.connection.profile_id)
                .is_some_and(|profile| {
                    // A MongoDB relation is addressed by its namespace, not by the
                    // SQL catalog, so the catalog scope never hides its snapshot.
                    profile.kind == DatabaseKind::MongoDb
                        || relation_is_in_scope(tab, &profile.catalog_scope)
                })
    }
}
