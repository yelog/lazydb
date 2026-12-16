mod cache;
mod ddl;

use super::*;
use crate::db::catalog::{CatalogId, ObjectGroup};

// A preference only affects scheduling and automatic expansion. The adapter
// still resolves the full set of namespaces allowed by the connection scope.
struct CatalogFocus {
    database: String,
    schema: Option<String>,
}

impl CatalogFocus {
    fn matches(&self, schema: &CatalogId) -> bool {
        schema.native_path.first() == Some(&self.database)
            && self
                .schema
                .as_ref()
                .is_some_and(|name| schema.native_path.get(1) == Some(name))
    }

    fn priority(&self, request: &CatalogRequest) -> (u8, u64) {
        let priority = match &request.key.target {
            CatalogTarget::Databases
            | CatalogTarget::RelationChildren { .. }
            | CatalogTarget::ProjectionChildren { .. } => 0,
            CatalogTarget::Schemas { database }
                if database.native_path.first() == Some(&self.database) =>
            {
                0
            }
            CatalogTarget::Objects {
                schema,
                group: ObjectGroup::Tables,
            } if self.matches(schema) && request.key.cursor.is_none() => 0,
            CatalogTarget::Groups { schema } if self.matches(schema) => 1,
            CatalogTarget::Objects { schema, .. } if self.matches(schema) => 2,
            CatalogTarget::Schemas { .. } => 3,
            CatalogTarget::Objects {
                group: ObjectGroup::Tables,
                ..
            } if request.key.cursor.is_none() => 4,
            CatalogTarget::Groups { .. } => 5,
            _ => 6,
        };
        (priority, request.key.request_id)
    }
}

impl App {
    fn catalog_focus(&self, connection: ConnectionIdentity) -> Option<CatalogFocus> {
        let session = self.sessions.get_by_identity(connection)?;
        let target = self
            .active_console_opt()
            .and_then(|tab| tab.execution_target.as_ref())
            .filter(|target| {
                target.profile_id == connection.profile_id
                    && target.database == session.target.database
            })
            .unwrap_or(&session.target);
        let database = self.target_catalog_database(target).to_owned();
        let state = self
            .explorer
            .normalized
            .profiles
            .get(&connection.profile_id)?;
        let schema = target.schema.clone().or_else(|| {
            let root = state
                .catalog
                .roots()
                .iter()
                .find(|id| id.native_path.first() == Some(&database))?;
            let schemas = state.catalog.children(root);
            match schemas {
                [only] => only.native_path.get(1).cloned(),
                _ if matches!(
                    state.kind,
                    DatabaseKind::Postgres | DatabaseKind::CockroachDb
                ) =>
                {
                    Some("public".into())
                }
                _ if state.kind == DatabaseKind::SqlServer => Some("dbo".into()),
                _ if state.kind == DatabaseKind::Oracle => {
                    session.server.as_ref()?.current_user.clone()
                }
                _ => None,
            }
        });
        Some(CatalogFocus { database, schema })
    }

    // Keep the owner when an editor changes schema on the same database.
    // If it changes, restart interrupted streams from page one on the new
    // connection, without flooding the pool or accepting old cursors.
    pub(super) fn bind_catalog_session(&mut self, connection: ConnectionIdentity) {
        let profile_id = connection.profile_id;
        if self
            .explorer
            .catalog_sessions
            .insert(profile_id, connection)
            == Some(connection)
        {
            return;
        }
        let Some(state) = self.explorer.normalized.profiles.get_mut(&profile_id) else {
            return;
        };
        let current_database = self
            .sessions
            .get_by_identity(connection)
            .filter(|_| state.kind == DatabaseKind::CockroachDb)
            .map(|session| session.target.database.clone());
        for target in state.recover_pending_requests() {
            if let Some(database) = &current_database {
                let parent = match &target {
                    CatalogTarget::Databases => None,
                    CatalogTarget::Schemas { database } => Some(database),
                    CatalogTarget::Groups { schema } | CatalogTarget::Objects { schema, .. } => {
                        Some(schema)
                    }
                    CatalogTarget::RelationChildren { relation } => Some(relation),
                    CatalogTarget::ProjectionChildren { table } => Some(table),
                };
                if parent.is_some_and(|id| id.native_path.first() != Some(database)) {
                    continue;
                }
            }
            let owner = owner_for_target(profile_id, &target);
            let commands = self.start_catalog_request_for_connection(
                connection,
                target,
                None,
                CatalogRequestIntent::Refresh,
            );
            if !commands.is_empty() {
                self.explorer
                    .normalized
                    .profiles
                    .get_mut(&profile_id)
                    .unwrap()
                    .queued_catalog
                    .insert(owner);
            }
        }
    }

    // Automatic pages and interrupted streams share a queue. Expand, retry,
    // refresh and completion dependencies can immediately use the remaining
    // pool capacity. Queued work has no runtime task or running timeout.
    pub(super) fn dispatch_catalog_prefetch(
        &mut self,
        connection: ConnectionIdentity,
    ) -> Vec<Command> {
        let profile_id = connection.profile_id;
        if self.explorer.catalog_sessions.get(&profile_id) != Some(&connection) {
            return Vec::new();
        }
        let Some(focus) = self.catalog_focus(connection) else {
            return Vec::new();
        };
        let state = self
            .explorer
            .normalized
            .profiles
            .get_mut(&profile_id)
            .unwrap();
        // Redis and Valkey use their own discovery lifecycle.
        if state.pending_requests.is_empty() {
            return Vec::new();
        }
        let limit: usize = match state.kind {
            DatabaseKind::Oracle | DatabaseKind::DuckDb => 1,
            _ => 2,
        };
        let active = state
            .pending_requests
            .len()
            .saturating_sub(state.queued_catalog.len());
        let mut commands = Vec::new();
        for _ in active..limit {
            let Some((owner, request)) = state
                .queued_catalog
                .iter()
                .filter_map(|owner| {
                    state
                        .pending_requests
                        .get(owner)
                        .map(|request| (owner, request))
                })
                .filter(|(_, request)| request.key.connection == connection)
                .min_by_key(|(_, request)| focus.priority(request))
            else {
                break;
            };
            let owner = owner.clone();
            commands.push(Command::LoadCatalogPage(request.clone()));
            state.queued_catalog.remove(&owner);
        }
        // Background indexing does not keep the whole connection "syncing".
        // The individual nodes and the search panel retain their loading state.
        if state.status == ExplorerConnectionStatus::Syncing
            && !state
                .pending_requests
                .values()
                .any(|request| request.key.cursor.is_none() && focus.priority(request).0 <= 1)
        {
            state.status = ExplorerConnectionStatus::Online;
        }
        commands
    }

    fn prefetch_schema(
        &mut self,
        connection: ConnectionIdentity,
        id: CatalogId,
        intent: CatalogRequestIntent,
        preferred: bool,
    ) -> Vec<Command> {
        let mut commands = self.start_catalog_request_for_connection(
            connection,
            CatalogTarget::groups(id.clone()).unwrap(),
            None,
            intent,
        );
        if intent != CatalogRequestIntent::Automatic || commands.is_empty() {
            return commands;
        }
        let profile = self
            .explorer
            .normalized
            .profiles
            .get_mut(&connection.profile_id)
            .unwrap();
        // These drivers expose a fixed, ordered group set. The real group
        // query fills in counts independently of the first table-name page.
        let groups = match profile.kind {
            DatabaseKind::Postgres => crate::db::postgres::PostgresAdapter::EXPLORER_GROUPS,
            DatabaseKind::SqlServer => crate::db::mssql::MsSqlAdapter::EXPLORER_GROUPS,
            DatabaseKind::CockroachDb => crate::db::cockroach::CockroachAdapter::EXPLORER_GROUPS,
            DatabaseKind::ClickHouse => crate::db::clickhouse::ClickHouseAdapter::EXPLORER_GROUPS,
            DatabaseKind::Oracle => &crate::db::oracle::OracleAdapter::EXPLORER_GROUPS,
            kind => crate::db::mysql::explorer_groups(kind),
        };
        if groups.is_empty() || !profile.catalog.groups(&id).is_empty() {
            return commands;
        }
        let placeholders = groups
            .iter()
            .map(|group| (*group, CatalogGroupState::default()))
            .collect();
        if profile
            .catalog
            .replace_group_states(&id, placeholders)
            .is_ok()
            && preferred
        {
            commands.extend(self.start_catalog_request_for_connection(
                connection,
                CatalogTarget::objects(id, ObjectGroup::Tables).unwrap(),
                None,
                CatalogRequestIntent::Automatic,
            ));
        }
        commands
    }
}

impl App {
    pub(super) fn accept_catalog_page(&mut self, page: CatalogPage) -> Vec<Command> {
        let profile_id = page.key.connection.profile_id;
        let owner = owner_for_target(profile_id, &page.key.target);
        let request =
            self.explorer.normalized.profiles[&profile_id].pending_requests[&owner].clone();
        if let Err(error) = page.validate_for(&request) {
            self.fail_catalog_page(
                &request.key,
                ErrorCategory::Internal,
                format!("invalid catalog page: {error}"),
            );
            return Vec::new();
        }

        // Catalog mutations validate the full batch before modifying the tree.
        // A background refresh stages its pages until the last one validates.
        let next_explorer = &mut self.explorer.normalized;
        let shallow_refresh = next_explorer
            .profiles
            .get(&profile_id)
            .is_some_and(|state| state.refresh_shallow_owners.contains(&owner));
        let preserve_snapshot = next_explorer
            .profiles
            .get(&profile_id)
            .is_some_and(|state| state.refresh_staged_entries.contains_key(&owner));
        // A login preview covers at most one page. Reconcile that page as
        // soon as it arrives, then stream further pages into search and
        // completion. A later explicit refresh still stages its entire list.
        let initial_page = matches!(
            next_explorer.profiles[&profile_id]
                .previous_load_states
                .get(&owner),
            Some(ExplorerLoadState::NotLoaded)
        );
        let first_table_page = preserve_snapshot
            && request.key.cursor.is_none()
            && initial_page
            && matches!(
                request.key.target,
                CatalogTarget::Objects {
                    group: ObjectGroup::Tables,
                    ..
                }
            );
        let commit_snapshot = first_table_page || page.next_cursor.is_none();
        let mut newly_discovered_namespaces = Vec::new();
        let mut refreshed_databases = Vec::new();
        let mut refreshed_schemas = Vec::new();
        let mut refreshed_relations = Vec::new();
        let mut newly_added_groups = HashSet::new();
        let apply_result: Result<Vec<crate::db::catalog::CatalogId>, String> = if preserve_snapshot
        {
            Ok(Vec::new())
        } else {
            match &request.key.target {
                CatalogTarget::Groups { schema } => {
                    let states = page
                        .group_summaries
                        .iter()
                        .map(|summary| {
                            (
                                summary.group,
                                CatalogGroupState {
                                    count: summary.object_count,
                                    completeness: page.completeness,
                                },
                            )
                        })
                        .collect();
                    let catalog = &mut next_explorer.profiles.get_mut(&profile_id).unwrap().catalog;
                    if request.key.cursor.is_some() {
                        catalog.append_group_states(schema, states)
                    } else {
                        catalog.replace_group_states(schema, states)
                    }
                    .map(|()| Vec::new())
                    .map_err(|error| error.to_string())
                }
                CatalogTarget::ProjectionChildren { table } => {
                    let catalog = &mut next_explorer.profiles.get_mut(&profile_id).unwrap().catalog;
                    if request.key.cursor.is_some() {
                        catalog.append_projections(table, page.entries.clone())
                    } else {
                        catalog
                            .replace_projections(table, page.entries.clone())
                            .map(|_| ())
                    }
                    .map(|()| Vec::new())
                    .map_err(|error| error.to_string())
                }
                _ if request.key.cursor.is_some() => next_explorer
                    .profiles
                    .get_mut(&profile_id)
                    .unwrap()
                    .catalog
                    .append_page(&owner, page.entries.clone())
                    .map(|()| Vec::new())
                    .map_err(|error| error.to_string()),
                _ => next_explorer
                    .replace_page(owner.clone(), page.entries.clone())
                    .map_err(|error| error.to_string()),
            }
        };
        let mut removed = match apply_result {
            Ok(removed) => removed,
            Err(error) => {
                self.fail_catalog_page(
                    &request.key,
                    ErrorCategory::Internal,
                    format!("invalid catalog tree mutation: {error}"),
                );
                return Vec::new();
            }
        };

        if preserve_snapshot {
            let previous_groups = match &request.key.target {
                CatalogTarget::Groups { schema } => next_explorer.profiles[&profile_id]
                    .catalog
                    .groups(schema)
                    .iter()
                    .copied()
                    .collect::<HashSet<_>>(),
                _ => HashSet::new(),
            };
            if matches!(request.key.target, CatalogTarget::Groups { .. }) {
                next_explorer
                    .profiles
                    .get_mut(&profile_id)
                    .unwrap()
                    .refresh_staged_groups
                    .entry(owner.clone())
                    .or_default()
                    .extend(page.group_summaries.iter().map(|summary| {
                        (
                            summary.group,
                            CatalogGroupState {
                                count: summary.object_count,
                                completeness: page.completeness,
                            },
                        )
                    }));
            } else {
                next_explorer
                    .profiles
                    .get_mut(&profile_id)
                    .unwrap()
                    .refresh_staged_entries
                    .entry(owner.clone())
                    .or_default()
                    .extend(page.entries.iter().cloned());
            }
            if commit_snapshot {
                let state = next_explorer.profiles.get_mut(&profile_id).unwrap();
                let staged = state
                    .refresh_staged_entries
                    .remove(&owner)
                    .unwrap_or_default();
                let staged_groups = state
                    .refresh_staged_groups
                    .remove(&owner)
                    .unwrap_or_default();
                let mut seen_groups = HashSet::with_capacity(staged_groups.len());
                if let Some((group, _)) = staged_groups
                    .iter()
                    .find(|(group, _)| !seen_groups.insert(*group))
                {
                    self.fail_catalog_page(
                        &request.key,
                        ErrorCategory::Internal,
                        format!("duplicate catalog group across refresh pages: {group:?}"),
                    );
                    return Vec::new();
                }
                if matches!(
                    request.key.target,
                    CatalogTarget::Databases | CatalogTarget::Schemas { .. }
                ) {
                    if matches!(request.key.target, CatalogTarget::Databases) {
                        refreshed_databases = staged
                            .iter()
                            .filter(|entry| entry.kind == crate::db::catalog::CatalogKind::Database)
                            .map(|entry| entry.id.clone())
                            .collect();
                    } else if matches!(request.key.target, CatalogTarget::Schemas { .. }) {
                        refreshed_schemas = staged
                            .iter()
                            .filter(|entry| entry.kind == crate::db::catalog::CatalogKind::Schema)
                            .map(|entry| entry.id.clone())
                            .collect();
                    }
                    newly_discovered_namespaces = staged
                        .iter()
                        .filter(|entry| {
                            let kind = match &request.key.target {
                                CatalogTarget::Databases => {
                                    crate::db::catalog::CatalogKind::Database
                                }
                                CatalogTarget::Schemas { .. } => {
                                    crate::db::catalog::CatalogKind::Schema
                                }
                                _ => unreachable!(),
                            };
                            entry.kind == kind && !state.catalog.entries().contains_key(&entry.id)
                        })
                        .map(|entry| entry.id.clone())
                        .collect();
                } else if !shallow_refresh
                    && !first_table_page
                    && matches!(request.key.target, CatalogTarget::Objects { .. })
                {
                    refreshed_relations = staged
                        .iter()
                        .filter(|entry| {
                            entry.kind.is_relation()
                                && state.has_catalog_snapshot(&ExplorerOwnerId::Catalog(
                                    entry.id.clone(),
                                ))
                        })
                        .map(|entry| entry.id.clone())
                        .collect();
                }
                let reconcile_result = match &request.key.target {
                    CatalogTarget::Groups { schema } => {
                        next_explorer.reconcile_catalog_groups(schema, staged_groups)
                    }
                    _ => next_explorer.reconcile_catalog_page(owner.clone(), staged),
                };
                removed = match reconcile_result {
                    Ok(removed) => removed,
                    Err(error) => {
                        self.fail_catalog_page(
                            &request.key,
                            ErrorCategory::Internal,
                            format!("invalid refreshed catalog tree mutation: {error}"),
                        );
                        return Vec::new();
                    }
                };
                if let CatalogTarget::Groups { schema } = &request.key.target {
                    let refreshed_groups = seen_groups;
                    newly_added_groups = refreshed_groups
                        .difference(&previous_groups)
                        .copied()
                        .collect();
                    let removed_groups = previous_groups
                        .difference(&refreshed_groups)
                        .copied()
                        .collect::<HashSet<_>>();
                    if !removed_groups.is_empty() {
                        next_explorer
                            .profiles
                            .get_mut(&profile_id)
                            .unwrap()
                            .remove_catalog_group_state_for(schema, &removed_groups);
                    }
                }
            }
        }

        let state = next_explorer.profiles.get_mut(&profile_id).unwrap();
        if let CatalogTarget::Objects { schema, group } = &request.key.target {
            if let Some(current) = state.catalog.group_state(schema, *group).cloned() {
                let count = match (current.count, page.total_count) {
                    (_, CatalogCount::Unknown | CatalogCount::AtLeast(_))
                        if preserve_snapshot
                            && page.next_cursor.is_none()
                            && page.completeness
                                == crate::db::catalog::CatalogCompleteness::Complete =>
                    {
                        CatalogCount::Exact(
                            state.catalog.group_children(schema, *group).len() as u64
                        )
                    }
                    (CatalogCount::Exact(_), CatalogCount::AtLeast(_))
                    | (_, CatalogCount::Unknown) => current.count,
                    (CatalogCount::AtLeast(previous), CatalogCount::AtLeast(next)) => {
                        CatalogCount::AtLeast(previous.max(next))
                    }
                    (_, next) => next,
                };
                if count != current.count {
                    state
                        .catalog
                        .set_group_state(schema, *group, CatalogGroupState { count, ..current })
                        .expect("validated object target must have a valid group state owner");
                }
            }
        }
        if !removed.is_empty() {
            let removed_ids = removed.into_iter().collect::<HashSet<_>>();
            for id in &removed_ids {
                if id.kind == CatalogKind::Table {
                    next_explorer
                        .expanded
                        .remove(&ExplorerNodeId::ProjectionGroup(id.clone()));
                }
            }
            state.remove_catalog_state_for(&removed_ids);
        }
        state.queued_catalog.remove(&owner);
        state.pending_requests.remove(&owner);
        state.previous_load_states.remove(&owner);
        if page.next_cursor.is_none() {
            state.refresh_shallow_owners.remove(&owner);
        }
        state.load_errors.remove(&owner);
        state.load_states.insert(
            owner,
            ExplorerLoadState::Loaded {
                next_cursor: page.next_cursor.clone(),
            },
        );
        if state.pending_requests.is_empty() {
            state.status = ExplorerConnectionStatus::Online;
        }
        if matches!(request.key.target, CatalogTarget::Databases) {
            let current_database = self
                .connection
                .target
                .as_ref()
                .map(|target| target.database.clone())
                .unwrap_or_default();
            let candidates = self
                .profiles
                .iter()
                .find(|profile| profile.id == profile_id)
                .map(|profile| self.database_selector_candidates(profile));
            if let (Some(Overlay::DatabaseSelector(selector)), Some(candidates)) =
                (self.overlay.as_mut(), candidates)
            {
                if selector.connection == page.key.connection {
                    selector.replace_candidates(candidates, &current_database);
                }
            }
        }
        if let Some((target, hint)) = self.pending_catalog_selection.clone()
            && target == request.key.target
        {
            let selected = match &hint {
                CatalogSelectionHint::Object(id)
                    if self.explorer.normalized.profiles[&profile_id]
                        .catalog
                        .get(id)
                        .is_some() =>
                {
                    Some(ExplorerNodeId::Catalog(id.clone()))
                }
                CatalogSelectionHint::Object(_) if page.next_cursor.is_none() => {
                    Some(owner_for_target(profile_id, &request.key.target).node_id())
                }
                CatalogSelectionHint::Parent(parent) => {
                    Some(owner_for_target(profile_id, parent).node_id())
                }
                _ => None,
            };
            if let Some(selected) = selected {
                self.explorer.apply_catalog_selection(selected);
                self.pending_catalog_selection = None;
            }
        }
        let scope = self
            .profiles
            .iter()
            .find(|profile| profile.id == profile_id)
            .map(|profile| &profile.catalog_scope);
        if let Some(scope) = scope {
            if !preserve_snapshot || commit_snapshot {
                let catalog = &self.explorer.normalized.profiles[&profile_id].catalog;
                let additions = (!preserve_snapshot).then_some(page.entries.as_slice());
                self.explorer
                    .completion_indexes
                    .entry(profile_id)
                    .or_default()
                    .sync_catalog(catalog.entries(), scope, additions);
            }
        } else {
            self.explorer.completion_indexes.remove(&profile_id);
        }
        if let CatalogTarget::Objects {
            schema,
            group: ObjectGroup::Tables,
        } = &request.key.target
            && if preserve_snapshot {
                commit_snapshot
            } else {
                request.key.cursor.is_none()
            }
        {
            self.remember_table_page(request.key.connection, schema);
        }
        self.explorer.catalog_generation = self.explorer.catalog_generation.saturating_add(1);
        let mut commands = Vec::new();
        if let Some(cursor) = page.next_cursor.clone() {
            commands.extend(self.start_catalog_request_for_connection(
                request.key.connection,
                request.key.target.clone(),
                Some(cursor),
                CatalogRequestIntent::Continuation,
            ));
        }
        let database_selector_open = matches!(self.overlay, Some(Overlay::DatabaseSelector(_)));
        match &request.key.target {
            CatalogTarget::Databases => {
                if !database_selector_open {
                    let database_ids = if preserve_snapshot {
                        refreshed_databases
                    } else {
                        page.entries.into_iter().map(|entry| entry.id).collect()
                    };
                    let focus = self.catalog_focus(request.key.connection);
                    let limit_expansion = (!preserve_snapshot || initial_page)
                        && database_ids.len() > 1
                        && focus.as_ref().is_some_and(|focus| {
                            database_ids
                                .iter()
                                .any(|id| id.native_path.first() == Some(&focus.database))
                        });
                    for id in database_ids {
                        if focus
                            .as_ref()
                            .is_some_and(|focus| id.native_path.first() != Some(&focus.database))
                        {
                            if limit_expansion {
                                self.explorer
                                    .normalized
                                    .expanded
                                    .remove(&ExplorerNodeId::Catalog(id.clone()));
                            }
                            // CockroachDB lists other databases but can only
                            // inspect schemas through the selected database.
                            if self.explorer.normalized.profiles[&profile_id].kind
                                == DatabaseKind::CockroachDb
                            {
                                continue;
                            }
                        }
                        let schema_owner = ExplorerOwnerId::Catalog(id.clone());
                        let intent = if self.explorer.normalized.profiles[&profile_id]
                            .has_catalog_snapshot(&schema_owner)
                        {
                            CatalogRequestIntent::Refresh
                        } else {
                            CatalogRequestIntent::Automatic
                        };
                        commands.extend(self.start_catalog_request_for_connection(
                            request.key.connection,
                            CatalogTarget::schemas(id).unwrap(),
                            None,
                            intent,
                        ));
                    }
                }
            }
            CatalogTarget::Schemas { .. } => {
                let namespaces: Vec<(crate::db::catalog::CatalogId, bool)> = if preserve_snapshot {
                    refreshed_schemas
                        .into_iter()
                        .map(|id| {
                            let is_new = newly_discovered_namespaces.contains(&id);
                            (id, is_new)
                        })
                        .collect()
                } else {
                    page.entries
                        .into_iter()
                        .map(|entry| (entry.id, true))
                        .collect()
                };
                let focus = self.catalog_focus(request.key.connection);
                let limit_expansion = (!preserve_snapshot || initial_page)
                    && namespaces.len() > 1
                    && focus
                        .as_ref()
                        .is_some_and(|focus| namespaces.iter().any(|(id, _)| focus.matches(id)));
                for (id, is_new) in namespaces {
                    if shallow_refresh && !is_new {
                        continue;
                    }
                    let owner = ExplorerOwnerId::Catalog(id.clone());
                    let state = &self.explorer.normalized.profiles[&profile_id];
                    let intent =
                        if !is_new && !shallow_refresh && state.has_catalog_snapshot(&owner) {
                            CatalogRequestIntent::Refresh
                        } else if is_new {
                            CatalogRequestIntent::Automatic
                        } else {
                            continue;
                        };
                    let preferred = focus.as_ref().is_some_and(|focus| focus.matches(&id));
                    if limit_expansion && !preferred {
                        self.explorer
                            .normalized
                            .expanded
                            .remove(&ExplorerNodeId::Catalog(id.clone()));
                    }
                    commands.extend(self.prefetch_schema(
                        request.key.connection,
                        id,
                        intent,
                        preferred,
                    ));
                }
            }
            CatalogTarget::Groups { schema } => {
                let groups = if preserve_snapshot && page.next_cursor.is_some() {
                    Vec::new()
                } else if preserve_snapshot {
                    self.explorer.normalized.profiles[&profile_id]
                        .catalog
                        .groups(schema)
                        .to_vec()
                } else {
                    page.group_summaries.into_iter().map(|s| s.group).collect()
                };
                for group in groups {
                    let owner = ExplorerOwnerId::Group {
                        parent: schema.clone(),
                        group,
                    };
                    let state = &self.explorer.normalized.profiles[&profile_id];
                    if state.pending_requests.contains_key(&owner)
                        || (shallow_refresh && !newly_added_groups.contains(&group))
                    {
                        continue;
                    }
                    // The preferred table page can arrive before its counts.
                    // A late summary must not restart a completed or failed read.
                    if !preserve_snapshot
                        && matches!(
                            state.load_states.get(&owner),
                            Some(
                                ExplorerLoadState::Loaded { .. }
                                    | ExplorerLoadState::Failed { .. }
                                    | ExplorerLoadState::PermissionDenied { .. }
                            )
                        )
                    {
                        continue;
                    }
                    // Never infer that an unknown count is empty. An existing
                    // snapshot must be reconciled even when its last row vanished.
                    let has_snapshot = state.has_catalog_snapshot(&owner);
                    if !has_snapshot
                        && state
                            .catalog
                            .group_state(schema, group)
                            .is_some_and(|summary| summary.count == CatalogCount::Exact(0))
                    {
                        continue;
                    }
                    let intent = if has_snapshot
                        || (preserve_snapshot && state.load_states.contains_key(&owner))
                    {
                        CatalogRequestIntent::Refresh
                    } else {
                        CatalogRequestIntent::Automatic
                    };
                    commands.extend(self.start_catalog_request_for_connection(
                        request.key.connection,
                        CatalogTarget::objects(schema.clone(), group).unwrap(),
                        None,
                        intent,
                    ));
                }
            }
            CatalogTarget::Objects { .. } => {
                if !shallow_refresh {
                    for relation in refreshed_relations {
                        let owner = ExplorerOwnerId::Catalog(relation.clone());
                        let state = &self.explorer.normalized.profiles[&profile_id];
                        if state.has_catalog_snapshot(&owner)
                            && !state.pending_requests.contains_key(&owner)
                            && let Ok(target) = CatalogTarget::relation_children(relation)
                        {
                            commands.extend(self.start_catalog_request_for_connection(
                                request.key.connection,
                                target,
                                None,
                                CatalogRequestIntent::Refresh,
                            ));
                        }
                    }
                }
            }
            CatalogTarget::ProjectionChildren { .. } | CatalogTarget::RelationChildren { .. } => {}
        }
        let state = self
            .explorer
            .normalized
            .profiles
            .get_mut(&profile_id)
            .unwrap();
        commands.retain(|command| {
            let Command::LoadCatalogPage(request) = command else {
                return true;
            };
            // Keep the next page of a staged refresh on its existing slot.
            if preserve_snapshot && request.key.cursor.is_some() {
                return true;
            }
            state
                .queued_catalog
                .insert(owner_for_target(profile_id, &request.key.target));
            false
        });
        self.explorer
            .rebuild_projection_for(profile_id, self.explorer.active_profile == Some(profile_id));
        self.explorer.refresh_frontend_search();
        if self.active_console_opt().is_some()
            && self.completion_request_is_current()
            && self
                .active_console_opt()
                .and_then(|tab| tab.completion_request.as_ref())
                .is_some_and(|completion| {
                    completion.catalog_generation <= self.explorer.catalog_generation
                })
        {
            let automatic = self
                .active_console_opt()
                .and_then(|tab| tab.completion_request.as_ref())
                .is_some_and(|request| !request.explicit);
            commands.extend(self.complete_now(automatic));
        }
        commands.extend(self.load_active_relation(false));
        commands
    }

    pub(super) fn catalog_request_is_current(&self, key: &CatalogRequestKey) -> bool {
        let id = key.connection.profile_id;
        self.explorer.catalog_sessions.get(&id) == Some(&key.connection)
            && self.sessions.get_by_identity(key.connection).is_some()
            && self
                .explorer
                .normalized
                .profiles
                .get(&id)
                .is_some_and(|state| {
                    state.catalog_epoch == key.catalog_epoch
                        && state
                            .pending_requests
                            .get(&owner_for_target(id, &key.target))
                            .is_some_and(|request| request.key == *key)
                })
    }

    pub(super) fn fail_catalog_page(
        &mut self,
        key: &CatalogRequestKey,
        category: ErrorCategory,
        message: String,
    ) {
        let owner = owner_for_target(key.connection.profile_id, &key.target);
        let state = self
            .explorer
            .normalized
            .profiles
            .get_mut(&key.connection.profile_id)
            .expect("current catalog request has a profile");
        let previous = state
            .previous_load_states
            .remove(&owner)
            .unwrap_or(ExplorerLoadState::NotLoaded);
        state.refresh_staged_entries.remove(&owner);
        state.refresh_staged_groups.remove(&owner);
        state.refresh_shallow_owners.remove(&owner);
        let has_snapshot = state.has_catalog_snapshot(&owner)
            || matches!(
                previous,
                ExplorerLoadState::Loaded { .. } | ExplorerLoadState::Stale { .. }
            );
        let next_cursor = match previous {
            ExplorerLoadState::Loaded { next_cursor }
            | ExplorerLoadState::Stale { next_cursor } => next_cursor,
            _ => None,
        };
        let denied = matches!(
            category,
            ErrorCategory::Permission | ErrorCategory::Authentication
        );
        let load_state = if denied {
            ExplorerLoadState::PermissionDenied {
                request_id: key.request_id,
            }
        } else if has_snapshot {
            ExplorerLoadState::Stale { next_cursor }
        } else {
            ExplorerLoadState::Failed {
                request_id: key.request_id,
            }
        };
        state.queued_catalog.remove(&owner);
        state.pending_requests.remove(&owner);
        state.load_errors.insert(owner.clone(), message);
        state.load_states.insert(owner.clone(), load_state);
        if state.pending_requests.is_empty() {
            state.status = ExplorerConnectionStatus::Online;
        }
        if denied {
            let id = key.connection.profile_id;
            self.catalog_cache.invalidate(id);
            // Network errors can retain the last snapshot. Access errors
            // revoke the entire affected branch, including pending children.
            let removed = match &key.target {
                CatalogTarget::Groups { schema } => {
                    let groups = state.catalog.groups(schema).iter().copied().collect();
                    state.remove_catalog_group_state_for(schema, &groups);
                    self.explorer
                        .normalized
                        .reconcile_catalog_groups(schema, Vec::new())
                }
                _ => self
                    .explorer
                    .normalized
                    .reconcile_catalog_page(owner, Vec::new()),
            };
            if let Ok(ids) = removed {
                self.explorer
                    .normalized
                    .profiles
                    .get_mut(&id)
                    .unwrap()
                    .remove_catalog_state_for(&ids.into_iter().collect());
                self.sync_catalog_consumers(id);
            } else {
                self.clear_profile_catalog(id, ExplorerConnectionStatus::Online);
            }
            return;
        }
        self.explorer.rebuild_projection_for(
            key.connection.profile_id,
            self.explorer.active_profile == Some(key.connection.profile_id),
        );
        self.explorer.refresh_frontend_search();
    }
}
