use super::*;

impl App {
    pub(super) fn accept_catalog_page(&mut self, page: CatalogPage) -> Vec<Command> {
        let profile_id = page.key.connection.profile_id;
        if self.explorer.catalog_sessions.get(&profile_id) != Some(&page.key.connection)
            || self.sessions.get_by_identity(page.key.connection).is_none()
        {
            return Vec::new();
        }
        let owner = owner_for_target(profile_id, &page.key.target);
        let pending = self
            .explorer
            .normalized
            .profiles
            .get(&profile_id)
            .and_then(|state| state.pending_requests.get(&owner))
            .cloned();
        let Some(request) = pending.filter(|request| request.key == page.key) else {
            return Vec::new();
        };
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
            if page.next_cursor.is_none() {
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
                    } else if matches!(request.key.target, CatalogTarget::Objects { .. }) {
                        refreshed_relations = staged
                            .iter()
                            .filter(|entry| entry.kind.is_relation())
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
        state.pending_requests.remove(&owner);
        state.previous_load_states.remove(&owner);
        state.refresh_shallow_owners.remove(&owner);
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
            if !preserve_snapshot || page.next_cursor.is_none() {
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
        self.explorer.catalog_generation = self.explorer.catalog_generation.saturating_add(1);
        self.explorer
            .rebuild_projection_for(profile_id, self.explorer.active_profile == Some(profile_id));
        self.explorer.refresh_frontend_search();

        let mut commands = Vec::new();
        if let Some(cursor) = page.next_cursor {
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
                    for id in database_ids {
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
                    commands.extend(self.start_catalog_request_for_connection(
                        request.key.connection,
                        CatalogTarget::groups(id).unwrap(),
                        None,
                        intent,
                    ));
                }
            }
            CatalogTarget::Groups { schema } => {
                let groups = if preserve_snapshot {
                    self.explorer.normalized.profiles[&profile_id]
                        .catalog
                        .groups(schema)
                        .iter()
                        .copied()
                        .filter(|group| search_preload_group(*group))
                        .filter(|group| {
                            newly_added_groups.contains(group)
                                || (!shallow_refresh
                                    && self.explorer.normalized.profiles[&profile_id]
                                        .has_catalog_snapshot(&ExplorerOwnerId::Group {
                                            parent: schema.clone(),
                                            group: *group,
                                        }))
                                || self.explorer.normalized.profiles[&profile_id]
                                    .catalog
                                    .group_children(schema, *group)
                                    .iter()
                                    .any(|relation| refreshed_relations.contains(relation))
                        })
                        .collect::<Vec<_>>()
                } else {
                    page.group_summaries
                        .into_iter()
                        .filter(|summary| search_preload_group(summary.group))
                        .map(|summary| summary.group)
                        .collect()
                };
                for group in groups {
                    let owner = ExplorerOwnerId::Group {
                        parent: schema.clone(),
                        group,
                    };
                    if self.explorer.normalized.profiles[&profile_id]
                        .pending_requests
                        .contains_key(&owner)
                    {
                        continue;
                    }
                    let state = &self.explorer.normalized.profiles[&profile_id];
                    let intent = if newly_added_groups.contains(&group) {
                        CatalogRequestIntent::Automatic
                    } else if state.has_catalog_snapshot(&owner) {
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

    pub(super) fn fail_catalog_page(
        &mut self,
        key: &CatalogRequestKey,
        category: ErrorCategory,
        message: String,
    ) {
        if self
            .explorer
            .catalog_sessions
            .get(&key.connection.profile_id)
            != Some(&key.connection)
            || self.sessions.get_by_identity(key.connection).is_none()
        {
            return;
        }
        let owner = owner_for_target(key.connection.profile_id, &key.target);
        let Some(state) = self
            .explorer
            .normalized
            .profiles
            .get_mut(&key.connection.profile_id)
        else {
            return;
        };
        if state
            .pending_requests
            .get(&owner)
            .is_none_or(|request| request.key != *key)
        {
            return;
        }
        let previous = state
            .previous_load_states
            .remove(&owner)
            .unwrap_or(ExplorerLoadState::NotLoaded);
        state.refresh_staged_entries.remove(&owner);
        state.refresh_staged_groups.remove(&owner);
        state.refresh_shallow_owners.remove(&owner);
        let has_snapshot = !matches!(
            previous,
            ExplorerLoadState::NotLoaded
                | ExplorerLoadState::Loading { .. }
                | ExplorerLoadState::Failed { .. }
                | ExplorerLoadState::PermissionDenied { .. }
        );
        let next_cursor = match previous {
            ExplorerLoadState::Loaded { next_cursor }
            | ExplorerLoadState::Stale { next_cursor } => next_cursor,
            _ => None,
        };
        let has_data = match &owner {
            ExplorerOwnerId::Profile(_) => !state.catalog.roots().is_empty(),
            ExplorerOwnerId::Catalog(id) => {
                !state.catalog.children(id).is_empty() || !state.catalog.groups(id).is_empty()
            }
            ExplorerOwnerId::Projections(id) => state.catalog.children(id).iter().any(|child| {
                state
                    .catalog
                    .get(child)
                    .is_some_and(|entry| entry.kind == crate::db::catalog::CatalogKind::Projection)
            }),
            ExplorerOwnerId::Group { parent, group } => {
                !state.catalog.group_children(parent, *group).is_empty()
            }
        };
        let load_state = if has_snapshot || has_data {
            ExplorerLoadState::Stale { next_cursor }
        } else if category == ErrorCategory::Permission {
            ExplorerLoadState::PermissionDenied {
                request_id: key.request_id,
            }
        } else {
            ExplorerLoadState::Failed {
                request_id: key.request_id,
            }
        };
        state.pending_requests.remove(&owner);
        state.load_errors.insert(owner.clone(), message);
        state.load_states.insert(owner, load_state);
        if state.pending_requests.is_empty() {
            state.status = ExplorerConnectionStatus::Online;
        }
        self.explorer.rebuild_projection_for(
            key.connection.profile_id,
            self.explorer.active_profile == Some(key.connection.profile_id),
        );
    }
}
