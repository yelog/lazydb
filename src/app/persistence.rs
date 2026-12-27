use super::*;

impl App {
    pub fn workspace_snapshot(&self) -> WorkspaceSnapshot {
        // Never read a temporary editor into a save request, including stale
        // projections cached before a target change. Recovery/export reuse this path.
        let temporary: HashSet<_> = self
            .sql_editors
            .iter()
            .chain(
                self.workspaces
                    .values()
                    .flat_map(|workspace| &workspace.sql_editors),
            )
            .filter(|record| record.temporary)
            .map(|record| record.id)
            .collect();
        let active_profile = self.active_workspace_profile;
        let mut workspace_ids = self.workspaces.keys().copied().collect::<Vec<_>>();
        if let Some(profile_id) = active_profile
            && !workspace_ids.contains(&profile_id)
        {
            workspace_ids.push(profile_id);
        }
        // Binding a draft is a local operation. Its target profile may never
        // have been activated, so it can lack a cached workspace entirely.
        let mut bound_editor_ids = HashSet::new();
        for record in &self.sql_editors {
            if temporary.contains(&record.id) {
                continue;
            }
            if let Some(target) = &record.execution_target
                && self.profiles.iter().any(|p| p.id == target.profile_id)
            {
                bound_editor_ids.insert(record.id);
                if !workspace_ids.contains(&target.profile_id) {
                    workspace_ids.push(target.profile_id);
                }
            }
        }
        workspace_ids.sort_by_key(|profile_id| {
            self.profiles
                .iter()
                .position(|profile| profile.id == *profile_id)
                .unwrap_or(usize::MAX)
        });
        let has_profile_workspaces = !workspace_ids.is_empty();
        let mut profiles = Vec::with_capacity(workspace_ids.len());
        let mut sql = Vec::new();
        for profile_id in workspace_ids {
            // A cached projection may predate a new or rebound editor.
            let mut profile_editors = self
                .sql_editors
                .iter()
                .filter(|record| !temporary.contains(&record.id))
                .filter(|record| {
                    record
                        .execution_target
                        .as_ref()
                        .is_some_and(|target| target.profile_id == profile_id)
                })
                .collect::<Vec<_>>();
            let live_ids = profile_editors
                .iter()
                .map(|record| record.id)
                .collect::<HashSet<_>>();
            if active_profile == Some(profile_id) || !self.workspaces.contains_key(&profile_id) {
                let profile_tabs = self
                    .tabs
                    .iter()
                    .filter(|tab| match tab {
                        WorkspaceTab::Sql(tab) => live_ids.contains(&tab.id),
                        WorkspaceTab::Relation(tab) => tab.descriptor.key.profile_id == profile_id,
                        WorkspaceTab::Dashboard(tab) => tab.profile_id == Some(profile_id),
                        WorkspaceTab::RedisBrowser(tab) => tab.target.profile_id == profile_id,
                        WorkspaceTab::PrincipalDdl(tab) => tab.entry.id.profile_id == profile_id,
                        WorkspaceTab::MongoBrowser(tab) => tab.profile_id == profile_id,
                        WorkspaceTab::MongoConsole(tab) => tab.profile_id == profile_id,
                        WorkspaceTab::MongoDashboard(tab) => tab.profile_id == profile_id,
                    })
                    .collect::<Vec<_>>();
                let active_tab_id = self.active_tab_id().filter(|active_tab_id| {
                    profile_tabs.iter().any(|tab| tab.id() == *active_tab_id)
                });
                sql.extend(
                    profile_editors
                        .iter()
                        .map(|record| (record.id, self.editor_text(record.id).unwrap_or_default())),
                );
                profiles.push(self.persisted_workspace_from_parts(
                    profile_id,
                    &profile_tabs,
                    &profile_editors,
                    active_tab_id,
                ));
            } else if let Some(workspace) = self.workspaces.get(&profile_id) {
                // A legacy runtime workspace can contain a copy of the shared
                // tab surface captured while another profile was active.  Do
                // not serialize those foreign tabs a second time.
                let mut profile_tabs = workspace
                    .tabs
                    .iter()
                    .filter(|tab| {
                        !temporary.contains(&tab.id())
                            && self.tab_belongs_to_profile(tab, profile_id)
                    })
                    .collect::<Vec<_>>();
                // Cached workspaces are compatibility projections.  The
                // shared document records and editor sessions are authoritative
                // for names, targets, and SQL text even for inactive profiles.
                let cached_tabs = profile_tabs
                    .iter()
                    .map(|tab| tab.id())
                    .collect::<HashSet<_>>();
                profile_tabs.extend(self.tabs.iter().filter(|tab| {
                    matches!(tab, WorkspaceTab::Sql(tab) if live_ids.contains(&tab.id) && !cached_tabs.contains(&tab.id))
                }));
                profile_editors.extend(workspace.sql_editors.iter().filter(|record| {
                    !temporary.contains(&record.id)
                        && self.console_belongs_to_profile(record, profile_id)
                        && !live_ids.contains(&record.id)
                }));
                sql.extend(profile_editors.iter().filter_map(|record| {
                    self.editor_text(record.id)
                        .ok()
                        .or_else(|| {
                            workspace
                                .sql
                                .iter()
                                .find(|(id, _)| *id == record.id)
                                .map(|(_, text)| text.clone())
                        })
                        .map(|text| (record.id, text))
                }));
                profiles.push(self.persisted_workspace_from_parts(
                    profile_id,
                    &profile_tabs,
                    &profile_editors,
                    workspace.active_tab_id.filter(|active_tab_id| {
                        profile_tabs.iter().any(|tab| tab.id() == *active_tab_id)
                    }),
                ));
            }
        }
        let has_unpersisted_default_console = !has_profile_workspaces
            && self
                .sql_editors
                .iter()
                .filter(|record| !record.temporary)
                .count()
                == 1
            && !self.sql_editors[0].temporary
            && self.sql_editors[0].name == "console"
            && self.sql_editors[0].execution_target.is_none()
            && self.sql_editors[0].transaction_mode == TransactionMode::Auto
            && self
                .editor_text(self.sql_editors[0].id)
                .is_ok_and(|text| text.is_empty());
        let global_editors = if has_unpersisted_default_console {
            Vec::new()
        } else {
            self.sql_editors
                .iter()
                .filter(|record| {
                    !temporary.contains(&record.id) && !bound_editor_ids.contains(&record.id)
                })
                .collect::<Vec<_>>()
        };
        let global_tabs = if has_unpersisted_default_console {
            Vec::new()
        } else {
            self.tabs
                .iter()
                .filter(|tab| {
                    !temporary.contains(&tab.id())
                        && tab
                            .as_console()
                            .is_some_and(|console| !bound_editor_ids.contains(&console.id))
                })
                .collect::<Vec<_>>()
        };
        let global_active_tab = self
            .active_tab_id()
            .filter(|id| global_tabs.iter().any(|tab| tab.id() == *id));
        let global_workspace = self.persisted_workspace_from_parts(
            Uuid::nil(),
            &global_tabs,
            &global_editors,
            global_active_tab,
        );
        sql.extend(
            global_editors
                .iter()
                .map(|record| (record.id, self.editor_text(record.id).unwrap_or_default())),
        );
        // Mongo tabs have their own manifest. Only save a focus reference
        // here when the tab is represented in this SQL workspace.
        let active_console = self.active_tab_id().filter(|id| {
            global_workspace
                .tabs
                .iter()
                .chain(profiles.iter().flat_map(|p| p.tabs.iter()))
                .any(|tab| crate::persistence::workspace::tab_id(tab) == *id)
        });
        let mut snapshot = WorkspaceSnapshot {
            active_profile: self.active_workspace_profile,
            profiles,
            active_console: active_console.unwrap_or_default(),
            consoles: global_workspace.consoles,
            tabs: global_workspace.tabs,
            sql,
            recent_targets: self.recent_targets.clone(),
        };
        self.normalize_workspace_snapshot(&mut snapshot);
        if self
            .active_tab_id()
            .is_some_and(|id| temporary.contains(&id))
        {
            snapshot.active_console = snapshot
                .tabs
                .iter()
                .chain(snapshot.profiles.iter().flat_map(|profile| &profile.tabs))
                .find_map(|tab| match tab {
                    PersistedTab::Console { console_id } => Some(*console_id),
                    _ => None,
                })
                .unwrap_or_default();
        }
        snapshot
    }

    /// Keep a malformed legacy/cache combination from making the whole save
    /// fail.  The first record is authoritative; later copies are stale
    /// projections of the same UUID and their references are discarded.
    fn normalize_workspace_snapshot(&self, snapshot: &mut WorkspaceSnapshot) {
        let live = self
            .sql_editors
            .iter()
            .map(|record| (record.id, record))
            .collect::<HashMap<_, _>>();
        let mut seen = HashSet::new();
        for profile in &mut snapshot.profiles {
            let mut removed = HashSet::new();
            profile.consoles.retain_mut(|console| {
                if let Some(record) = live.get(&console.id) {
                    let owner = record
                        .execution_target
                        .as_ref()
                        .map(|target| target.profile_id)
                        .or(self.active_workspace_profile)
                        .unwrap_or(Uuid::nil());
                    if profile.profile_id != owner {
                        removed.insert(console.id);
                        return false;
                    }
                    console.name = record.name.clone();
                    console.target = record.execution_target.clone();
                    console.transaction_mode = record.transaction_mode;
                    console.open = record.open;
                }
                if seen.insert(console.id) {
                    true
                } else {
                    removed.insert(console.id);
                    false
                }
            });
            if !removed.is_empty() {
                profile.tabs.retain(|tab| {
                    !matches!(tab, PersistedTab::Console { console_id } if removed.contains(console_id))
                });
            }
        }
        let mut removed = HashSet::new();
        snapshot.consoles.retain_mut(|console| {
            if let Some(record) = live.get(&console.id) {
                console.name = record.name.clone();
                console.target = record.execution_target.clone();
                console.transaction_mode = record.transaction_mode;
                console.open = record.open;
            }
            if seen.insert(console.id) {
                true
            } else {
                removed.insert(console.id);
                false
            }
        });
        if !removed.is_empty() {
            snapshot.tabs.retain(|tab| {
                !matches!(tab, PersistedTab::Console { console_id } if removed.contains(console_id))
            });
        }
        for profile in &mut snapshot.profiles {
            if profile.active_tab.is_some_and(|active_tab| {
                !profile
                    .tabs
                    .iter()
                    .any(|tab| crate::persistence::workspace::tab_id(tab) == active_tab)
            }) {
                profile.active_tab = None;
            }
        }
        let valid_ids = seen;
        let mut sql_ids = HashSet::new();
        snapshot
            .sql
            .retain(|(id, _)| valid_ids.contains(id) && sql_ids.insert(*id));
    }

    pub(super) fn console_belongs_to_profile(
        &self,
        record: &ConsoleRecord,
        profile_id: Uuid,
    ) -> bool {
        record
            .execution_target
            .as_ref()
            .is_none_or(|target| target.profile_id == profile_id)
    }

    pub(super) fn tab_belongs_to_profile(&self, tab: &WorkspaceTab, profile_id: Uuid) -> bool {
        match tab {
            WorkspaceTab::Sql(tab) => tab
                .execution_target
                .as_ref()
                .is_none_or(|target| target.profile_id == profile_id),
            WorkspaceTab::Relation(tab) => tab.descriptor.key.profile_id == profile_id,
            WorkspaceTab::Dashboard(tab) => tab.profile_id == Some(profile_id),
            WorkspaceTab::RedisBrowser(tab) => tab.target.profile_id == profile_id,
            WorkspaceTab::PrincipalDdl(tab) => tab.entry.id.profile_id == profile_id,
            WorkspaceTab::MongoBrowser(tab) => tab.profile_id == profile_id,
            WorkspaceTab::MongoConsole(tab) => tab.profile_id == profile_id,
            WorkspaceTab::MongoDashboard(tab) => tab.profile_id == profile_id,
        }
    }

    fn persisted_console(&self, record: &ConsoleRecord) -> PersistedConsole {
        PersistedConsole {
            id: record.id,
            // ConsoleRecord is the document-level source of truth.  A tab is
            // a view of that document and may be a stale cached projection.
            name: record.name.clone(),
            sql_file: format!("{}.sql", record.id).into(),
            target: record.execution_target.clone(),
            transaction_mode: record.transaction_mode,
            open: record.open,
        }
    }

    fn persisted_workspace_from_parts(
        &self,
        profile_id: Uuid,
        tabs: &[&WorkspaceTab],
        sql_editors: &[&ConsoleRecord],
        active_tab_id: Option<Uuid>,
    ) -> PersistedProfileWorkspace {
        let consoles = sql_editors
            .iter()
            .map(|record| self.persisted_console(record))
            .collect();
        let tabs = tabs
            .iter()
            .filter_map(|tab| {
                Some(match tab {
                    WorkspaceTab::Sql(tab) => PersistedTab::Console { console_id: tab.id },
                    WorkspaceTab::Relation(tab) if tab.session_only => return None,
                    WorkspaceTab::Relation(tab) => PersistedTab::Relation(
                        crate::persistence::workspace::PersistedRelationTab {
                            id: tab.id,
                            object_id: tab.descriptor.key.object_id.clone(),
                            qualified_name: tab.descriptor.qualified_name.clone(),
                            catalog_kind: tab.descriptor.kind,
                            title: tab.descriptor.title.clone(),
                            view: tab.view,
                        },
                    ),
                    WorkspaceTab::Dashboard(tab) => PersistedTab::Dashboard {
                        dashboard_id: tab.id,
                        page: tab.page,
                        refresh_enabled: tab.refresh_enabled,
                        redis_database: tab.redis_database,
                    },
                    WorkspaceTab::RedisBrowser(tab) => PersistedTab::RedisBrowser {
                        tab_id: tab.id,
                        profile_id: tab.target.profile_id,
                        database: tab.target.database,
                        pattern: tab.keyspace.pattern.clone(),
                    },
                    WorkspaceTab::MongoBrowser(_) => return None,
                    WorkspaceTab::MongoConsole(_) | WorkspaceTab::MongoDashboard(_) => return None,
                    WorkspaceTab::PrincipalDdl(tab) => PersistedTab::PrincipalDdl(
                        crate::persistence::workspace::PersistedPrincipalTab {
                            id: tab.id,
                            profile_id: tab.entry.id.profile_id,
                            scope: tab.entry.id.scope.clone(),
                            native_id: tab.entry.id.native_id.clone(),
                            kind: tab.entry.kind,
                            display_name: tab.entry.name.clone(),
                            native_kind: tab.entry.native_kind.clone(),
                            system: tab.entry.system,
                        },
                    ),
                })
            })
            .collect();
        PersistedProfileWorkspace {
            profile_id,
            active_tab: active_tab_id,
            consoles,
            tabs,
        }
    }

    pub fn restore_workspace(
        &mut self,
        snapshot: WorkspaceSnapshot,
        selected_profile: Option<Uuid>,
    ) {
        let selected_profile_id = selected_profile
            .or(snapshot.active_profile)
            .or_else(|| snapshot.profiles.first().map(|profile| profile.profile_id));
        self.workspaces.clear();
        self.recent_targets = snapshot.recent_targets.clone();
        for profile in &snapshot.profiles {
            self.workspaces.insert(
                profile.profile_id,
                self.restore_profile_workspace(profile, &snapshot.sql),
            );
        }
        let global_workspace = (!snapshot.consoles.is_empty()).then(|| {
            self.restore_profile_workspace(
                &PersistedProfileWorkspace {
                    profile_id: Uuid::nil(),
                    active_tab: (snapshot.active_console != Uuid::nil())
                        .then_some(snapshot.active_console),
                    consoles: snapshot.consoles.clone(),
                    tabs: snapshot.tabs.clone(),
                },
                &snapshot.sql,
            )
        });
        if let Some(profile_id) = selected_profile_id
            && self.profiles.iter().any(|profile| profile.id == profile_id)
            && !snapshot.profiles.is_empty()
        {
            self.tabs.clear();
            self.sql_editors.clear();
            self.editor = EditorWorkspace::new();
            self.active_workspace_profile = Some(profile_id);
            self.active_tab = 0;
            let workspaces = self.workspaces.values().cloned().collect::<Vec<_>>();
            for workspace in workspaces {
                self.append_workspace(profile_id, workspace);
            }
            if let Some(workspace) = global_workspace {
                self.append_workspace(Uuid::nil(), workspace);
            }
            if let Some(active_tab_id) = snapshot
                .profiles
                .iter()
                .find(|profile| profile.profile_id == profile_id)
                .and_then(|profile| profile.active_tab)
                && let Some(index) = self.tabs.iter().position(|tab| tab.id() == active_tab_id)
            {
                self.active_tab = index;
            } else if snapshot.active_console != Uuid::nil()
                && let Some(index) = self
                    .tabs
                    .iter()
                    .position(|tab| tab.id() == snapshot.active_console)
            {
                self.active_tab = index;
            }
            self.normalize_focus();
            return;
        }
        let persisted_profile = selected_profile_id.and_then(|profile_id| {
            snapshot
                .profiles
                .iter()
                .find(|profile| profile.profile_id == profile_id)
        });
        let legacy_consoles = snapshot.consoles;
        let global_tabs = snapshot.tabs;
        let mut consoles =
            persisted_profile.map_or_else(Vec::new, |profile| profile.consoles.clone());
        if let Some(targetless) = snapshot
            .profiles
            .iter()
            .find(|profile| profile.profile_id == Uuid::nil())
        {
            consoles.extend(targetless.consoles.clone());
        }
        if consoles.is_empty() {
            consoles = legacy_consoles;
        }
        if consoles.is_empty() {
            return;
        }
        self.tabs.clear();
        self.sql_editors.clear();
        self.editor = EditorWorkspace::new();
        for persisted in consoles {
            let open = persisted.open || global_tabs.iter().any(|tab| {
                    matches!(tab, PersistedTab::Console { console_id } if *console_id == persisted.id)
                });
            let mut tab = ConsoleTab::new(persisted.name);
            tab.id = persisted.id;
            tab.transaction_mode = persisted.transaction_mode;
            tab.execution_target = persisted.target.filter(|target| {
                self.profiles
                    .iter()
                    .find(|profile| profile.id == target.profile_id)
                    .is_some_and(|profile| {
                        target.is_valid(profile)
                            && (profile.kind != DatabaseKind::Sqlite
                                || target
                                    .schema
                                    .as_deref()
                                    .is_some_and(|schema| matches!(schema, "main" | "temp")))
                    })
            });
            if self.target_requires_autocommit(tab.execution_target.as_ref()) {
                tab.transaction_mode = TransactionMode::Auto;
            }
            let text = snapshot
                .sql
                .iter()
                .find(|(id, _)| *id == tab.id)
                .map(|(_, text)| text.as_str())
                .unwrap_or_default();
            self.editor.open_console(tab.id, text);
            self.editor
                .open_read_only(tab.output_editor_id, &output_text(&tab));
            self.sql_editors.push(ConsoleRecord {
                temporary: false,
                id: tab.id,
                name: tab.name.clone(),
                execution_target: tab.execution_target.clone(),
                transaction_mode: tab.transaction_mode,
                open,
            });
            if open {
                self.tabs.push(WorkspaceTab::Sql(tab));
            }
        }
        let active_tab = persisted_profile
            .and_then(|profile| profile.active_tab)
            .or_else(|| {
                (snapshot.active_console != Uuid::nil()).then_some(snapshot.active_console)
            });
        self.active_tab = self
            .tabs
            .iter()
            .position(|tab| Some(tab.id()) == active_tab)
            .unwrap_or(0);
        self.focus = Focus::Editor;
    }

    pub fn restore_mongo_workspace(
        &mut self,
        snapshot: crate::persistence::mongodb_workspace::PersistedMongoWorkspace,
    ) {
        for console in snapshot.consoles {
            if !self.profiles.iter().any(|profile| {
                profile.id == console.profile_id && profile.kind == DatabaseKind::MongoDb
            }) {
                continue;
            }
            let command = snapshot
                .commands
                .iter()
                .find(|(id, _)| *id == console.id)
                .map_or_else(|| "{}".to_owned(), |(_, text)| text.clone());
            if !console.open {
                self.closed_mongo_consoles.push((console, command));
                continue;
            }
            let mut tab = crate::model::mongodb_console::MongoConsoleTab::new(
                console.profile_id,
                console.database,
            );
            tab.id = console.id;
            tab.command_text = command.clone();
            let id = tab.id;
            self.editor.open_console(id, &command);
            self.tabs.retain(|existing| existing.id() != id);
            if console.open {
                self.tabs.push(WorkspaceTab::MongoConsole(tab));
            }
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
    }

    pub fn reveal_startup_profile(&mut self, profile_id: Option<Uuid>) {
        if let Some(profile_id) = profile_id
            && self
                .explorer
                .normalized
                .reveal_node(ExplorerNodeId::Profile(profile_id))
        {
            self.explorer.normalized.ensure_selected_visible();
            self.explorer.sync_selected_index();
            return;
        }

        self.explorer.normalized.scroll = 0;
        self.explorer.scroll = 0;
        if let Some(first) = self.explorer.normalized.visible().first() {
            self.explorer.select_id(first.id.clone());
        }
    }

    pub fn add_unavailable_profiles(
        &mut self,
        unavailable: &[crate::profile_compatibility::UnavailableProfile],
    ) {
        let mut next = 1u128;
        for profile in unavailable {
            let id = profile
                .id
                .filter(|id| !self.profiles.iter().any(|known| known.id == *id))
                .unwrap_or_else(|| {
                    loop {
                        let candidate = Uuid::from_u128(next);
                        next += 1;
                        if !self.profiles.iter().any(|known| known.id == candidate)
                            && !self.explorer.normalized.profiles.contains_key(&candidate)
                        {
                            break candidate;
                        }
                    }
                });
            let kind = profile.kind.clone().unwrap_or_else(|| "unknown".to_owned());
            let reason = match profile.reason {
                crate::profile_compatibility::ProfileUnavailableReason::UnsupportedKind => {
                    format!("{kind} is not supported by this version")
                }
                crate::profile_compatibility::ProfileUnavailableReason::UnsupportedConfiguration => {
                    "configuration is not supported by this version".to_owned()
                }
                crate::profile_compatibility::ProfileUnavailableReason::InvalidConfiguration => {
                    "configuration is invalid".to_owned()
                }
            };
            self.explorer.normalized.add_unavailable_profile(
                id,
                profile.name.clone(),
                kind,
                reason,
                crate::model::explorer::ProfilePlacement::Global,
            );
        }
    }

    pub(super) fn restore_profile_workspace(
        &self,
        profile: &PersistedProfileWorkspace,
        sql: &[(Uuid, String)],
    ) -> ConnectionWorkspace {
        let selected = self
            .profiles
            .iter()
            .find(|item| item.id == profile.profile_id);
        let mut records = profile.consoles.clone();
        for console in &mut records {
            if self.target_requires_autocommit(console.target.as_ref()) {
                console.transaction_mode = TransactionMode::Auto;
            }
        }
        let mut tabs = Vec::new();
        let persisted_tabs = profile.tabs.clone();
        for persisted in &persisted_tabs {
            match persisted {
                PersistedTab::Console { console_id } => {
                    if let Some(console) =
                        records.iter_mut().find(|console| console.id == *console_id)
                    {
                        console.open = true;
                        let mut tab = ConsoleTab::new(console.name.clone());
                        tab.id = console.id;
                        tab.transaction_mode = console.transaction_mode;
                        tab.execution_target = console.target.clone();
                        tabs.push(WorkspaceTab::Sql(tab));
                    }
                }
                PersistedTab::Relation(relation) => {
                    let tab = RelationTab::restored(
                        relation.id,
                        RelationDescriptor {
                            key: RelationKey {
                                profile_id: profile.profile_id,
                                object_id: relation.object_id.clone(),
                            },
                            qualified_name: relation.qualified_name.clone(),
                            kind: relation.catalog_kind,
                            title: relation.title.clone(),
                        },
                        if selected.is_some_and(|profile| profile.kind.is_search_rest()) {
                            RelationView::Data
                        } else {
                            relation.view
                        },
                    );
                    tabs.push(WorkspaceTab::Relation(tab));
                }
                PersistedTab::Dashboard {
                    dashboard_id,
                    page,
                    refresh_enabled,
                    redis_database,
                } => {
                    let mut tab = crate::model::dashboard::DashboardTab::new();
                    tab.id = *dashboard_id;
                    tab.profile_id = Some(profile.profile_id);
                    tab.page = *page;
                    tab.refresh_enabled = *refresh_enabled;
                    tab.redis_database = *redis_database;
                    tabs.push(WorkspaceTab::Dashboard(tab));
                }
                PersistedTab::RedisBrowser {
                    tab_id,
                    profile_id,
                    database,
                    pattern,
                } if *profile_id == profile.profile_id
                    && selected.is_some_and(|item| item.kind.is_redis_compatible()) =>
                {
                    let mut tab = crate::model::redis_browser::RedisBrowserTab::new(
                        *tab_id,
                        crate::db::redis::types::RedisTarget {
                            profile_id: *profile_id,
                            database: *database,
                        },
                    );
                    if !pattern.is_empty() {
                        tab.keyspace.pattern = pattern.clone();
                    }
                    tabs.push(WorkspaceTab::RedisBrowser(tab));
                }
                PersistedTab::RedisBrowser { .. } => {}
                PersistedTab::PrincipalDdl(persisted)
                    if persisted.profile_id == profile.profile_id =>
                {
                    let entry = crate::db::principal::PrincipalEntry {
                        id: crate::db::principal::PrincipalId {
                            profile_id: persisted.profile_id,
                            scope: persisted.scope.clone(),
                            native_id: persisted.native_id.clone(),
                            host: None,
                        },
                        kind: persisted.kind,
                        name: persisted.display_name.clone(),
                        native_kind: persisted.native_kind.clone(),
                        system: persisted.system,
                    };
                    let mut tab = crate::model::principal::PrincipalDdlTab::new(entry);
                    tab.id = persisted.id;
                    tabs.push(WorkspaceTab::PrincipalDdl(tab));
                }
                PersistedTab::PrincipalDdl(_) => {}
            }
        }
        let text = records
            .iter()
            .map(|console| {
                (
                    console.id,
                    sql.iter()
                        .find(|(id, _)| *id == console.id)
                        .map_or(String::new(), |(_, text)| text.clone()),
                )
            })
            .collect();
        ConnectionWorkspace {
            tabs,
            sql_editors: records
                .into_iter()
                .map(|console| ConsoleRecord {
                    temporary: false,
                    id: console.id,
                    name: console.name,
                    execution_target: console.target,
                    transaction_mode: console.transaction_mode,
                    open: console.open,
                })
                .collect(),
            sql: text,
            active_tab_id: profile.active_tab,
        }
    }

    pub(super) fn persist_workspace_command(&mut self) -> Command {
        self.persist_workspace_command_with_deletions(Vec::new())
    }

    pub(super) fn persist_workspace_command_with_deletions(
        &mut self,
        deletions: Vec<Uuid>,
    ) -> Command {
        let revision = self.workspace_save.offered().unwrap_or_else(|| {
            self.notify_error("Workspace", "Workspace save revision exhausted");
            self.workspace_save.current_revision
        });
        if !deletions.is_empty() {
            self.pending_sql_deletions.insert(revision, deletions);
        }
        Command::PersistWorkspace {
            revision,
            snapshot: self.workspace_snapshot(),
            mongo: self.mongo_workspace_snapshot(),
        }
    }

    pub(crate) fn mongo_workspace_snapshot(
        &self,
    ) -> crate::persistence::mongodb_workspace::PersistedMongoWorkspace {
        crate::persistence::mongodb_workspace::PersistedMongoWorkspace {
            consoles: self
                .tabs
                .iter()
                .filter_map(|tab| match tab {
                    WorkspaceTab::MongoConsole(console) => Some(
                        crate::persistence::mongodb_workspace::PersistedMongoConsole {
                            id: console.id,
                            profile_id: console.profile_id,
                            database: console.database.clone(),
                            command_file: format!("{}.mongodb.json", console.id).into(),
                            open: true,
                        },
                    ),
                    _ => None,
                })
                .chain(self.closed_mongo_consoles.iter().map(|(console, _)| {
                    crate::persistence::mongodb_workspace::PersistedMongoConsole {
                        open: false,
                        ..console.clone()
                    }
                }))
                .collect(),
            commands: self
                .tabs
                .iter()
                .filter_map(|tab| match tab {
                    WorkspaceTab::MongoConsole(console) => Some((
                        console.id,
                        self.editor
                            .text(console.id)
                            .unwrap_or_else(|_| console.command_text.clone()),
                    )),
                    _ => None,
                })
                .chain(
                    self.closed_mongo_consoles
                        .iter()
                        .map(|(console, command)| (console.id, command.clone())),
                )
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::workspace_recovery::RecoveryAction,
        persistence::workspace::{recovery::Request, validate_snapshot},
        profile::import_connection_url,
    };

    #[test]
    fn workspace_memory_only_guards_and_exports_a_draft_bound_before_connecting() {
        let profile = import_connection_url(":memory:", Some("offline"))
            .unwrap()
            .profile;
        let target = ExecutionTarget::from_profile(&profile);
        let mut app = App::new(vec![profile]);
        app.workspace_status.sql_issue = Some("unreadable manifest".into());
        let id = app.open_detached_sql_draft("draft".into(), "SELECT 'unsaved'");
        app.bind_console_target(id, target.clone());
        assert_eq!(app.active_workspace_profile, None);

        assert!(app.update(Action::Quit).is_empty());
        assert!(matches!(app.overlay, Some(Overlay::WorkspaceRecovery(_))));
        app.update(Action::WorkspaceRecovery(RecoveryAction::Export));
        let commands = app.update(Action::WorkspaceRecovery(RecoveryAction::Enter));
        let [
            Command::RecoverWorkspace {
                request: Request::Export(_),
                snapshot,
                ..
            },
        ] = commands.as_slice()
        else {
            panic!("expected draft export");
        };
        validate_snapshot(snapshot).unwrap();
        assert_eq!(snapshot.sql, vec![(id, "SELECT 'unsaved'".to_owned())]);
        assert_eq!(snapshot.active_console, id);
        assert!(snapshot.consoles.is_empty());
        assert_eq!(snapshot.profiles[0].profile_id, target.profile_id);
        assert_eq!(
            snapshot.profiles[0].consoles[0].target.as_ref(),
            Some(&target)
        );
        assert_eq!(
            snapshot.profiles[0].tabs,
            vec![PersistedTab::Console { console_id: id }]
        );
    }

    #[test]
    fn workspace_snapshot_includes_a_rebound_draft_missing_from_the_inactive_cache() {
        let first = import_connection_url(":memory:", Some("first"))
            .unwrap()
            .profile;
        let second = import_connection_url(":memory:", Some("second"))
            .unwrap()
            .profile;
        let mut app = App::new(vec![first.clone(), second.clone()]);
        app.activate_profile_workspace(second.id);
        app.activate_profile_workspace(first.id);
        assert!(app.workspaces.contains_key(&second.id));
        let id = app.create_sql_editor_with_text(
            "draft".into(),
            Some(ExecutionTarget::from_profile(&first)),
            "SELECT 1",
        );
        app.bind_console_target(id, ExecutionTarget::from_profile(&second));
        let snapshot = app.workspace_snapshot();
        validate_snapshot(&snapshot).unwrap();
        assert_eq!(snapshot.active_profile, Some(first.id));
        assert!(snapshot.profiles[0].consoles.is_empty());
        assert_eq!(snapshot.profiles[1].profile_id, second.id);
        assert_eq!(
            snapshot.profiles[1].tabs,
            vec![PersistedTab::Console { console_id: id }]
        );
        assert_eq!(snapshot.sql, vec![(id, "SELECT 1".to_owned())]);

        app.update(Action::CloseActiveTab);
        let closed = app.workspace_snapshot();
        validate_snapshot(&closed).unwrap();
        assert_eq!(closed.sql, snapshot.sql);
        assert!(!closed.profiles[1].consoles[0].open);
        assert!(closed.profiles[1].tabs.is_empty());
    }
}
