use super::*;
use crate::{
    model::{
        workspace_recovery::{RecoveryAction, RecoveryView},
        workspace_save::{QuitSaveState, SaveStatus},
    },
    persistence::workspace::recovery::{Request, Response},
};

// The worker updates the session baseline before the UI receives the drafts.
// Track that interval independently of the modal, which another event can replace.
pub(super) enum PendingRecovery {
    ReadOnly,
    Reload {
        deferred_save: Option<Vec<Uuid>>,
        confirmed_editors: Option<HashMap<Uuid, (ConsoleRecord, u64)>>,
    },
}

impl App {
    pub(super) fn defer_recovery_saves(&mut self, commands: &mut Vec<Command>) {
        let Some(PendingRecovery::Reload { deferred_save, .. }) =
            &mut self.pending_workspace_recovery
        else {
            return;
        };
        commands.retain(|command| {
            let Command::PersistWorkspace { revision, .. } = command else {
                return true;
            };
            // Coalesce requests and keep explicit deletions, but never send the
            // pre-reload snapshot against a baseline containing new drafts.
            let deletions = deferred_save.get_or_insert_default();
            if let Some(ids) = self.pending_sql_deletions.remove(revision) {
                deletions.extend(ids);
            }
            false
        });
    }

    fn resume_recovery_save(&mut self, save: Option<Vec<Uuid>>) -> Vec<Command> {
        match save {
            Some(ids) => vec![self.persist_workspace_command_with_deletions(ids)],
            None => Vec::new(),
        }
    }

    // A startup with no profiles creates one blank editor even when every
    // saved SQL draft was skipped. Keep it once the user has touched it.
    fn untouched_recovery_placeholder(&self) -> bool {
        let [record] = self.sql_editors.as_slice() else {
            return false;
        };
        self.placeholder_console_id == Some(record.id) && self.untouched_placeholder(record.id)
    }

    pub(super) fn untouched_placeholder(&self, id: Uuid) -> bool {
        let Some(record) = self.sql_editors.iter().find(|record| record.id == id) else {
            return false;
        };
        record.name == "console"
            && record.open
            && record.execution_target.is_none()
            && record.transaction_mode == TransactionMode::Auto
            && matches!(self.editor.revision(record.id), Ok(0))
            && self
                .editor_text(record.id)
                .is_ok_and(|text| text.is_empty())
    }

    pub(crate) fn workspace_badge(&self) -> Option<String> {
        let status = &self.workspace_status;
        let memory = match (status.sql_issue.is_some(), status.mongo_issue.is_some()) {
            (true, true) => "SQL + MongoDB",
            (true, false) => "SQL",
            (false, true) => "MongoDB",
            _ if self.workspace_save.status == SaveStatus::Failed => "Drafts",
            _ => "",
        };
        let mut labels = Vec::new();
        if !memory.is_empty() {
            labels.push(format!("{memory} MEMORY ONLY"))
        }
        if let Some((_, missing)) = status.recovery {
            let available =
                self.sql_editors.len() - usize::from(self.untouched_recovery_placeholder());
            labels.push(format!(
                "RECOVERY • {available} available • {missing} missing"
            ));
        }
        (!labels.is_empty()).then(|| format!(" {} • F2 ", labels.join(" • ")))
    }

    pub(super) fn guard_memory_drafts(&mut self, intent: DeferredIntent) -> bool {
        let affected = |id| match intent {
            DeferredIntent::CloseTab(tab) => id == tab,
            DeferredIntent::CloseOtherTabs(keep) => id != keep,
            _ => true,
        };
        let saving_failed = self.workspace_save.status == SaveStatus::Failed
            && !matches!(intent, DeferredIntent::Quit);
        let sql = (saving_failed || self.workspace_status.sql_issue.is_some())
            && self
                .workspace_snapshot()
                .sql
                .iter()
                .any(|(id, _)| affected(*id));
        let mongo = (saving_failed || self.workspace_status.mongo_issue.is_some())
            && self
                .mongo_workspace_snapshot()
                .commands
                .iter()
                .any(|(id, _)| affected(*id));
        if !(sql || mongo) {
            return self.guard_temporary_drafts(intent);
        }
        self.overlay = Some(Overlay::WorkspaceRecovery(Box::new(RecoveryView {
            leave: Some(intent),
            ..Default::default()
        })));
        true
    }

    pub(super) fn persist_before_quit(&mut self) -> Vec<Command> {
        let command = self.persist_workspace_command();
        let revision = self.workspace_save.current_revision;
        self.workspace_save_closing = true;
        self.workspace_quit_save = QuitSaveState::Saving { revision };
        self.workspace_save.begin_closing();
        vec![command, Command::FlushWorkspace { revision }]
    }

    fn leave_memory_workspace(&mut self, intent: DeferredIntent) -> Vec<Command> {
        // Recheck transaction guards even when a backup was in progress.
        self.overlay = None;
        if self.review_before_leaving(intent) || self.guard_temporary_drafts(intent) {
            return Vec::new();
        }
        self.finish_reviewed_leave(intent)
    }

    pub(super) fn finish_reviewed_leave(&mut self, intent: DeferredIntent) -> Vec<Command> {
        match intent {
            DeferredIntent::CloseTab(id) => self.close_tab(id),
            DeferredIntent::CloseOtherTabs(keep) => self.close_other_tabs(keep),
            DeferredIntent::Quit if self.workspace_exit_check() == WorkspaceExitCheck::Ready => {
                self.persist_before_quit()
            }
            DeferredIntent::Restart if self.workspace_exit_check() == WorkspaceExitCheck::Ready => {
                let Some(path) = self
                    .update_inspection()
                    .and_then(|inspection| inspection.launcher_path.clone())
                else {
                    self.notify_error("Update", "The updated launcher path is unavailable");
                    return Vec::new();
                };
                self.restart_path = Some(path);
                self.persist_before_quit()
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn update_recovery(&mut self, action: RecoveryAction) -> Vec<Command> {
        use RecoveryAction::*;
        match action {
            Status(status) => {
                self.workspace_status = status;
                // An earlier in-flight save can discover damage after a quit
                // has already queued its final snapshot.
                let intent = if self.restart_path.is_some() {
                    DeferredIntent::Restart
                } else {
                    DeferredIntent::Quit
                };
                if self.workspace_save_closing && self.guard_memory_drafts(intent) {
                    self.restart_path = None;
                    self.workspace_save_closing = false;
                    self.workspace_quit_save = QuitSaveState::Idle;
                }
                return Vec::new();
            }
            Complete(result) => return self.recovery_complete(*result),
            _ if self.pending_workspace_recovery.is_some() => return Vec::new(),
            Open => self.overlay = Some(Overlay::WorkspaceRecovery(Box::default())),
            Export if matches!(self.overlay, Some(Overlay::WorkspaceSaveFailed { .. })) => {
                self.restart_path = None;
                self.workspace_save_closing = false;
                self.workspace_quit_save = QuitSaveState::Idle;
                self.overlay = Some(Overlay::WorkspaceRecovery(Box::default()));
            }
            _ => {}
        }
        let Some(Overlay::WorkspaceRecovery(view)) = &mut self.overlay else {
            return Vec::new();
        };
        if view.busy {
            return Vec::new();
        }
        let request = match action {
            Open => Request::Inspect,
            Back => {
                if view.export.take().is_none() {
                    if view.detail || view.report.preview.is_some() {
                        view.detail = false;
                        view.report.preview = None;
                        view.scroll = 0;
                    } else {
                        self.overlay = None;
                    }
                }
                return Vec::new();
            }
            Edit(edit) => {
                if let Some(input) = &mut view.export {
                    input.apply(edit);
                }
                return Vec::new();
            }
            Paste(value) => {
                if let Some(input) = &mut view.export {
                    input.paste(value.trim());
                }
                return Vec::new();
            }
            Enter if view.export.is_some() => {
                Request::Export(view.export.as_ref().unwrap().value().into())
            }
            _ if view.export.is_some() => return Vec::new(),
            Export => {
                let mut input = crate::model::text_input::TextInput::default();
                if let Some(dirs) = directories::BaseDirs::new() {
                    input.set(dirs.home_dir().to_string_lossy());
                }
                view.export = Some(input);
                return Vec::new();
            }
            Discard => {
                let Some(intent) = view.leave else {
                    return Vec::new();
                };
                return self.leave_memory_workspace(intent);
            }
            Enter if view.leave.is_some() => {
                self.overlay = None;
                return Vec::new();
            }
            _ if view.leave.is_some() => return Vec::new(),
            Move(delta) => {
                if view.detail || view.report.preview.is_some() {
                    view.scroll = view
                        .scroll
                        .saturating_add_signed(delta)
                        .min(u16::MAX as usize);
                } else {
                    view.selected = view
                        .selected
                        .saturating_add_signed(delta)
                        .min(view.report.rows.len().saturating_sub(1));
                }
                return Vec::new();
            }
            Enter if view.report.preview.is_some() => {
                let (choice, version) = view.report.preview.unwrap();
                Request::Confirm(choice, version)
            }
            Enter => {
                view.detail = !view.detail;
                view.scroll = 0;
                return Vec::new();
            }
            Copy if view.detail => {
                if let Some(row) = view.report.rows.get(view.selected)
                    && !row.mongo
                    && let Some(text) = row.text.clone()
                {
                    let name = format!("Recovered {}", Uuid::new_v4().simple());
                    self.overlay = None;
                    self.open_detached_sql_draft(name, &text);
                    return vec![self.persist_workspace_command()];
                }
                return Vec::new();
            }
            Retry => Request::Retry {
                mongo_profiles: self
                    .profiles
                    .iter()
                    .filter(|profile| profile.kind == DatabaseKind::MongoDb)
                    .map(|profile| profile.id)
                    .collect(),
            },
            Preview(choice) if !view.detail && view.report.preview.is_none() => {
                Request::Preview(choice)
            }
            _ => return Vec::new(),
        };
        if matches!(request, Request::Confirm(..))
            && (self.workspace_exit_check() != WorkspaceExitCheck::Ready
                || self
                    .tabs
                    .iter()
                    .filter_map(WorkspaceTab::as_console)
                    .any(|tab| tab.has_result_changes()))
        {
            let message =
                "Finish pending queries, result edits and transactions before changing workspaces";
            if let Some(Overlay::WorkspaceRecovery(view)) = &mut self.overlay {
                view.report.preview = None;
                view.report.message = message.into();
                view.scroll = 0;
            }
            self.notify_warning("Workspace", message);
            return Vec::new();
        }
        if let Some(Overlay::WorkspaceRecovery(view)) = &mut self.overlay {
            view.busy = true;
        }
        self.pending_workspace_recovery = Some(match request {
            Request::Retry { .. } | Request::Confirm(..) => PendingRecovery::Reload {
                deferred_save: None,
                confirmed_editors: matches!(request, Request::Confirm(..)).then(|| {
                    self.sql_editors
                        .iter()
                        .map(|record| {
                            (
                                record.id,
                                (
                                    record.clone(),
                                    self.editor.revision(record.id).unwrap_or_default(),
                                ),
                            )
                        })
                        .collect()
                }),
            },
            _ => PendingRecovery::ReadOnly,
        });
        vec![Command::RecoverWorkspace {
            request,
            snapshot: self.workspace_snapshot(),
            mongo: self.mongo_workspace_snapshot(),
        }]
    }

    fn recovery_complete(&mut self, result: Result<Response, String>) -> Vec<Command> {
        let Some(pending) = self.pending_workspace_recovery.take() else {
            return Vec::new();
        };
        let (reload, mut save, confirmed_editors) = match pending {
            PendingRecovery::ReadOnly => (false, None, None),
            PendingRecovery::Reload {
                deferred_save,
                confirmed_editors,
            } => (true, deferred_save, confirmed_editors),
        };
        let view = match &mut self.overlay {
            Some(Overlay::WorkspaceRecovery(view)) if view.busy => {
                view.busy = false;
                Some(view)
            }
            _ => None,
        };
        let response = match result {
            Err(error) => {
                if let Some(view) = view {
                    view.report.preview = None;
                    view.report.message = error.clone();
                }
                self.notify_error("Workspace recovery", error);
                return self.resume_recovery_save(save);
            }
            Ok(response) => response,
        };
        if reload {
            if (self.workspace_status.sql_issue.is_some() && response.status.sql_issue.is_none())
                || (self.workspace_status.mongo_issue.is_some()
                    && response.status.mongo_issue.is_none())
            {
                save.get_or_insert_default();
            }
            self.workspace_status = response.status;
        }
        if let Some(path) = response.export {
            let message = format!("Exported drafts to {}", path.display());
            let leave = view.and_then(|view| {
                view.export = None;
                view.report.message = message.clone();
                view.leave
            });
            self.notify_info("Workspace", message);
            if let Some(intent) = leave {
                return self.leave_memory_workspace(intent);
            }
            return Vec::new();
        }
        if let Some(view) = view {
            view.report = response.report;
            view.selected = 0;
            view.detail = false;
            view.scroll = 0;
            if response.completed {
                self.overlay = None;
            }
        }
        if let Some(sql) = response.sql {
            // A replaced modal may have allowed new edits after confirmation.
            // Keep those sessions and include their latest text in the save.
            let mut changed = HashSet::new();
            if let Some(editors) = confirmed_editors {
                for record in &self.sql_editors {
                    if editors.get(&record.id).is_none_or(|(old, revision)| {
                        old != record || self.editor.revision(record.id).ok() != Some(*revision)
                    }) {
                        changed.insert(record.id);
                    }
                }
                if !changed.is_empty() {
                    save.get_or_insert_default();
                }
            }
            self.restore_recovered_sql(sql, response.completed, changed);
        }
        if let Some(mut mongo) = response.mongo {
            let current = self.mongo_workspace_snapshot();
            mongo
                .consoles
                .retain(|c| !current.consoles.iter().any(|e| e.id == c.id));
            self.restore_mongo_workspace(mongo);
        }
        if response.completed {
            self.notify_info(
                "Workspace recovery",
                "Recovery complete. Original and recovery manifests backed up in conflicts/.",
            );
        }
        self.resume_recovery_save(save)
    }

    // Retry only appends newly readable records. A confirmed change replaces
    // the SQL documents without disturbing Mongo, relation or dashboard tabs.
    fn restore_recovered_sql(
        &mut self,
        sql: WorkspaceSnapshot,
        replace: bool,
        mut keep: HashSet<Uuid>,
    ) {
        let active = self.active_tab_id();
        if !sql.sql.is_empty() && self.untouched_recovery_placeholder() {
            self.remove_placeholder_console();
        }
        if replace {
            keep.extend(
                self.sql_editors
                    .iter()
                    .filter(|record| record.temporary)
                    .map(|r| r.id),
            );
            keep.extend(
                sql.consoles
                    .iter()
                    .chain(sql.profiles.iter().flat_map(|p| &p.consoles))
                    .filter(|c| {
                        self.sql_editors.iter().any(|r| {
                            r.id == c.id
                                && r.name == c.name
                                && r.open == c.open
                                && r.execution_target == c.target
                                && r.transaction_mode == c.transaction_mode
                        }) && sql.sql.iter().any(|(id, text)| {
                            *id == c.id && self.editor_text(*id).is_ok_and(|stored| stored == *text)
                        })
                    })
                    .map(|c| c.id),
            );
            self.tabs
                .retain(|tab| !matches!(tab, WorkspaceTab::Sql(_)) || keep.contains(&tab.id()));
            self.sql_editors.retain(|record| {
                if keep.contains(&record.id) {
                    return true;
                }
                self.editor.close_console(record.id);
                self.pending_executions.remove(&record.id);
                false
            });
            for workspace in self.workspaces.values_mut() {
                workspace
                    .sql_editors
                    .retain(|record| keep.contains(&record.id));
                workspace.sql.retain(|(id, _)| keep.contains(id));
                workspace
                    .tabs
                    .retain(|tab| !matches!(tab, WorkspaceTab::Sql(_)) || keep.contains(&tab.id()));
            }
            self.pending_sql_deletions.clear();
            self.recent_targets = sql.recent_targets;
        }
        let mut profiles = sql.profiles;
        profiles.push(PersistedProfileWorkspace {
            profile_id: Uuid::nil(),
            active_tab: None,
            consoles: sql.consoles,
            tabs: sql.tabs,
        });
        for mut profile in profiles {
            profile
                .consoles
                .retain(|c| !self.sql_editors.iter().any(|e| e.id == c.id));
            profile
                .tabs
                .retain(|tab| matches!(tab, PersistedTab::Console { .. }));
            let workspace = self.restore_profile_workspace(&profile, &sql.sql);
            if !profile.profile_id.is_nil() {
                let cached = self
                    .workspaces
                    .entry(profile.profile_id)
                    .or_insert_with(|| ConnectionWorkspace {
                        sql_editors: Vec::new(),
                        sql: Vec::new(),
                        tabs: Vec::new(),
                        active_tab_id: None,
                    });
                cached.sql_editors.extend(workspace.sql_editors.clone());
                cached.sql.extend(workspace.sql.clone());
                cached.tabs.extend(workspace.tabs.clone());
            }
            self.append_workspace(profile.profile_id, workspace);
        }
        self.active_tab = self
            .tabs
            .iter()
            .position(|tab| Some(tab.id()) == active)
            .or_else(|| {
                self.tabs
                    .iter()
                    .position(|tab| tab.id() == sql.active_console)
            })
            .unwrap_or_default();
        self.normalize_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::keymap::Keymap;
    use crate::persistence::workspace::{WorkspaceSession, WorkspaceStore};
    use ratatui::{Terminal, backend::TestBackend};
    use tempfile::TempDir;

    fn render(app: &App) -> String {
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        term.draw(|frame| crate::ui::render(frame, app)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn key(app: &mut App, code: KeyCode) -> Vec<Command> {
        let action = Keymap::default()
            .map(KeyEvent::new(code, KeyModifiers::NONE), app)
            .unwrap();
        app.update(action)
    }

    fn complete(
        app: &mut App,
        store: &mut WorkspaceStore,
        session: &mut WorkspaceSession,
        commands: Vec<Command>,
    ) -> Vec<Command> {
        let [
            Command::RecoverWorkspace {
                request,
                snapshot,
                mongo,
            },
        ] = commands.as_slice()
        else {
            panic!("unexpected commands {commands:?}")
        };
        let result = session
            .recover(store, request.clone(), snapshot.clone(), mongo.clone())
            .map_err(|error| error.to_string());
        app.update(Action::WorkspaceRecovery(RecoveryAction::Complete(
            Box::new(result),
        )))
    }

    #[test]
    fn workspace_retry_rebuilds_pending_saves_even_if_the_modal_is_replaced() {
        let root = TempDir::new().unwrap();
        let mut store =
            WorkspaceStore::new(root.path().join("workspace.toml"), root.path().join("sql"));
        let mut original = App::new(Vec::new());
        let first = original.active_console().id;
        original.update(Action::ReplaceEditor("original".into()));
        let missing = original.open_detached_sql_draft("missing".into(), "repaired");
        store.save(&original.workspace_snapshot()).unwrap();
        let path = root.path().join(format!("sql/{missing}.sql"));
        std::fs::remove_file(&path).unwrap();

        let mut app = App::new(Vec::new());
        app.restore_workspace(store.load_session().unwrap().sql.unwrap(), None);
        app.workspace_status = store.status.clone();
        let mut session = WorkspaceSession::new(app.workspace_snapshot(), Default::default());
        let open = app.update(Action::WorkspaceRecovery(RecoveryAction::Open));
        complete(&mut app, &mut store, &mut session, open);
        std::fs::write(path, "repaired").unwrap();
        let retry = key(&mut app, KeyCode::Char('r'));

        // The worker can change the baseline before a connection event
        // replaces the modal and requests another save on the old surface.
        let [
            Command::RecoverWorkspace {
                request,
                snapshot,
                mongo,
            },
        ] = retry.as_slice()
        else {
            panic!("expected retry");
        };
        let response = session
            .recover(&mut store, request.clone(), snapshot.clone(), mongo.clone())
            .unwrap();
        app.overlay = Some(Overlay::ProfileManager);
        assert!(app.update(Action::Quit).is_empty());
        assert!(
            app.update(Action::WorkspaceRecovery(RecoveryAction::Open))
                .is_empty()
        );
        for text in ["first edit", "last edit"] {
            assert!(
                !app.update(Action::ReplaceEditor(text.into()))
                    .iter()
                    .any(|command| matches!(command, Command::PersistWorkspace { .. }))
            );
        }
        let commands = app.update(Action::WorkspaceRecovery(RecoveryAction::Complete(
            Box::new(Ok(response)),
        )));
        assert!(matches!(app.overlay, Some(Overlay::ProfileManager)));
        assert_eq!(app.editor_text(missing).unwrap(), "repaired");
        assert_eq!(app.workspace_status.recovery, Some((2, 0)));
        let [
            Command::PersistWorkspace {
                snapshot, mongo, ..
            },
        ] = commands.as_slice()
        else {
            panic!("expected one refreshed save");
        };
        session
            .save_active(&mut store, snapshot.clone(), mongo.clone())
            .unwrap();
        let saved = store.load().unwrap().unwrap();
        assert!(saved.sql.contains(&(first, "last edit".into())));
        assert!(saved.sql.contains(&(missing, "repaired".into())));
    }

    #[test]
    fn workspace_failed_retry_releases_deferred_saves() {
        let mut app = App::new(Vec::new());
        app.overlay = Some(Overlay::WorkspaceRecovery(Box::default()));
        let _retry = key(&mut app, KeyCode::Char('r'));
        let id = app.active_console().id;
        let commands = app.update(Action::ReplaceEditor("during retry".into()));
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c, Command::PersistWorkspace { .. }))
        );
        let commands = app.update(Action::WorkspaceRecovery(RecoveryAction::Complete(
            Box::new(Err("workspace save pending".into())),
        )));
        let [Command::PersistWorkspace { snapshot, .. }] = commands.as_slice() else {
            panic!("expected deferred save");
        };
        assert_eq!(snapshot.sql, vec![(id, "during retry".to_owned())]);
        assert!(app.pending_workspace_recovery.is_none());
    }

    #[test]
    fn temporary_sql_survives_recovery_but_is_excluded_from_exports_and_inactive_profiles() {
        let profiles = ["a", "b"].map(|name| {
            crate::profile::import_connection_url(":memory:", Some(name))
                .unwrap()
                .profile
        });
        let mut app = App::new(profiles.to_vec());
        app.activate_profile_workspace(profiles[0].id);
        app.open_detached_sql_draft("ordinary".into(), "SELECT 1");
        let private =
            app.open_temporary_sql_draft("private".into(), "SELECT 'PRIVATE_RECOVERY_TOKEN'");
        app.bind_console_target(private, ExecutionTarget::from_profile(&profiles[0]));
        app.activate_profile_workspace(profiles[1].id);
        let reviewed = app.workspace_snapshot();
        assert!(!format!("{reviewed:?}").contains("PRIVATE_RECOVERY_TOKEN"));
        assert!(!format!("{reviewed:?}").contains(&private.to_string()));
        app.restore_recovered_sql(reviewed, true, HashSet::new());
        assert_eq!(
            app.editor_text(private).unwrap(),
            "SELECT 'PRIVATE_RECOVERY_TOKEN'"
        );
        app.workspace_status.sql_issue = Some("broken".into());
        app.update(Action::Quit);
        app.update(Action::WorkspaceRecovery(RecoveryAction::Export));
        let export = app.update(Action::WorkspaceRecovery(RecoveryAction::Enter));
        let [Command::RecoverWorkspace { snapshot, .. }] = export.as_slice() else {
            panic!("expected export")
        };
        assert!(!format!("{snapshot:?}").contains("PRIVATE_RECOVERY_TOKEN"));
        assert!(snapshot.sql.iter().any(|(_, sql)| sql == "SELECT 1"));
    }

    #[test]
    fn workspace_confirmation_preserves_text_edited_after_the_request() {
        use crate::persistence::workspace::recovery::Finish;
        let mut app = App::new(Vec::new());
        let id = app.active_console().id;
        app.update(Action::ReplaceEditor("reviewed".into()));
        let reviewed = app.workspace_snapshot();
        let mut view = RecoveryView::default();
        view.report.preview = Some((Finish::Merge, [0; 32]));
        app.overlay = Some(Overlay::WorkspaceRecovery(Box::new(view)));
        let commands = key(&mut app, KeyCode::Enter);
        assert!(matches!(
            commands.as_slice(),
            [Command::RecoverWorkspace {
                request: Request::Confirm(..),
                ..
            }]
        ));
        app.overlay = None;
        app.editor.set_text(id, "edited while finishing").unwrap();
        let response = Response {
            status: Default::default(),
            report: Default::default(),
            sql: Some(reviewed),
            mongo: None,
            export: None,
            completed: true,
        };
        let commands = app.update(Action::WorkspaceRecovery(RecoveryAction::Complete(
            Box::new(Ok(response)),
        )));
        let [Command::PersistWorkspace { snapshot, .. }] = commands.as_slice() else {
            panic!("expected a save for the intervening edits");
        };
        assert_eq!(app.editor_text(id).unwrap(), "edited while finishing");
        assert_eq!(
            snapshot.sql,
            vec![(id, "edited while finishing".to_owned())]
        );
    }

    #[test]
    fn workspace_memory_only_keeps_edits_on_failed_export_and_requires_explicit_leave() {
        let root = TempDir::new().unwrap();
        let mut store =
            WorkspaceStore::new(root.path().join("workspace.toml"), root.path().join("sql"));
        std::fs::write(root.path().join("workspace.toml"), "version = 99").unwrap();
        let loaded = store.load_session().unwrap();
        assert!(loaded.sql.is_none());
        let mut app = App::new(Vec::new());
        app.workspace_status = store.status.clone();
        app.update(Action::NewUnboundConsoleNamed("temporary".into()));
        app.update(Action::ReplaceEditor("unsaved draft".into()));
        let id = app.active_console().id;
        assert!(render(&app).contains("SQL MEMORY ONLY"));
        assert!(app.update(Action::CloseActiveTab).is_empty());
        assert!(render(&app).contains("UNSAVED DRAFTS"));
        for modifier in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            assert!(
                Keymap::default()
                    .map(KeyEvent::new(KeyCode::Char('d'), modifier), &app)
                    .is_none()
            );
        }
        assert!(key(&mut app, KeyCode::Enter).is_empty());
        assert_eq!(app.active_console().id, id);
        assert!(app.update(Action::Quit).is_empty());
        assert!(key(&mut app, KeyCode::Char('e')).is_empty());
        let Some(Overlay::WorkspaceRecovery(view)) = app.overlay.as_mut() else {
            panic!()
        };
        view.export
            .as_mut()
            .unwrap()
            .set(root.path().join("absent").to_string_lossy());
        let mut session = WorkspaceSession::default();
        let commands = key(&mut app, KeyCode::Enter);
        assert!(complete(&mut app, &mut store, &mut session, commands).is_empty());
        assert_eq!(app.editor_text(id).unwrap(), "unsaved draft");
        assert!(!app.should_quit);
        let Some(Overlay::WorkspaceRecovery(view)) = app.overlay.as_mut() else {
            panic!()
        };
        view.export
            .as_mut()
            .unwrap()
            .set(root.path().to_string_lossy());
        let commands = key(&mut app, KeyCode::Enter);
        let exiting = complete(&mut app, &mut store, &mut session, commands);
        assert!(matches!(
            exiting.as_slice(),
            [
                Command::PersistWorkspace { .. },
                Command::FlushWorkspace { .. }
            ]
        ));
        let exported = std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("lazydb-drafts-")
            })
            .unwrap()
            .path();
        assert!(
            std::fs::read_dir(&exported)
                .unwrap()
                .flatten()
                .any(|e| std::fs::read_to_string(e.path()).unwrap() == "unsaved draft")
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("workspace.toml")).unwrap(),
            "version = 99"
        );
    }

    #[test]
    fn deferred_restart_checks_temporary_drafts_and_waits_for_the_final_save() {
        use crate::update::{InstallationManager, UpdateChannel, UpdateInspection, UpdateStatus};
        let mut app = App::new(Vec::new());
        app.update_state = crate::model::update::UpdateState::ReadyToRestart(UpdateInspection {
            manager: InstallationManager::Native,
            channel: UpdateChannel::Stable,
            running_version: "1".into(),
            installed_version: Some("2".into()),
            target_version: Some("2".into()),
            status: UpdateStatus::ReadyToRestart,
            action: None,
            launcher_path: Some("lazydb".into()),
        });
        app.update(Action::ReplaceEditor("unsaved draft".into()));
        app.workspace_status.sql_issue = Some("invalid manifest".into());
        assert!(app.replay_deferred(DeferredIntent::Restart).is_empty());
        assert!(render(&app).contains("UNSAVED DRAFTS"));
        assert!(!app.should_quit && app.restart_path.is_none());
        let commands = key(&mut app, KeyCode::Char('d'));
        let [
            Command::PersistWorkspace { revision, .. },
            Command::FlushWorkspace { revision: flush },
        ] = commands.as_slice()
        else {
            panic!("Restart should wait for the healthy side to save")
        };
        assert_eq!(revision, flush);
        let revision = *revision;
        assert!(!app.should_quit && app.restart_path.is_some());
        app.update(Action::WorkspaceSaveFailed {
            revision,
            sql_saved: false,
            message: "save failed".into(),
            retryable: true,
        });
        app.update(Action::DismissOverlay);
        assert!(!app.should_quit && app.restart_path.is_none());

        app.workspace_status = Default::default();
        app.workspace_save.status = SaveStatus::Clean;
        app.update(Action::RestartForUpdate);
        let revision = app.workspace_save.current_revision;
        app.update(Action::WorkspaceSaveSucceeded { revision });
        assert!(!app.should_quit);
        app.update(Action::WorkspaceSaveFlushed { revision });
        assert!(app.should_quit && app.restart_path.is_some());
    }

    #[test]
    fn opening_first_profile_keeps_edited_startup_draft() {
        let mut app = App::new(Vec::new());
        let draft = app.active_console().id;
        app.update(Action::ReplaceEditor("SELECT 'local draft'".into()));
        app.activate_profile_workspace(Uuid::new_v4());
        assert_eq!(app.editor_text(draft).unwrap(), "SELECT 'local draft'");
        assert!(
            app.workspace_snapshot()
                .sql
                .iter()
                .any(|(id, _)| *id == draft)
        );
    }

    #[test]
    fn workspace_retry_replaces_only_an_untouched_startup_placeholder() {
        for edited in [false, true] {
            let root = TempDir::new().unwrap();
            let mut store =
                WorkspaceStore::new(root.path().join("workspace.toml"), root.path().join("sql"));
            let mut original = App::new(Vec::new());
            let missing = original.active_console().id;
            original.update(Action::ReplaceEditor("SELECT 1".into()));
            store.save(&original.workspace_snapshot()).unwrap();
            let path = root.path().join(format!("sql/{missing}.sql"));
            std::fs::remove_file(&path).unwrap();

            let mut app = App::new(Vec::new());
            app.restore_workspace(store.load_session().unwrap().sql.unwrap(), None);
            app.workspace_status = store.status.clone();
            let placeholder = app.active_console().id;
            let mut session = WorkspaceSession::new(app.workspace_snapshot(), Default::default());
            assert!(render(&app).contains("0 available • 1 missing"));
            if edited {
                app.update(Action::ReplaceEditor("unsaved".into()));
                assert!(render(&app).contains("1 available • 1 missing"));
            }
            std::fs::write(path, "restored").unwrap();
            let commands = app.update(Action::WorkspaceRecovery(RecoveryAction::Open));
            complete(&mut app, &mut store, &mut session, commands);
            let commands = key(&mut app, KeyCode::Char('r'));
            complete(&mut app, &mut store, &mut session, commands);
            assert_eq!(app.editor_text(missing).unwrap(), "restored");
            assert_eq!(app.workspace_snapshot().sql.len(), 1 + usize::from(edited));
            if edited {
                assert_eq!(app.editor_text(placeholder).unwrap(), "unsaved");
            } else {
                assert_eq!(app.active_console().id, missing);
                assert!(app.editor_text(placeholder).is_err());
            }
        }
    }

    #[test]
    fn workspace_omni_preview_retry_and_confirm_do_not_execute_or_replace_live_edits() {
        let root = TempDir::new().unwrap();
        let mut store =
            WorkspaceStore::new(root.path().join("workspace.toml"), root.path().join("sql"));
        let mut app = App::new(Vec::new());
        let first = app.active_console().id;
        app.update(Action::ReplaceEditor("SELECT 1".into()));
        let missing = app.open_detached_sql_draft("missing".into(), "SELECT 2");
        store.save(&app.workspace_snapshot()).unwrap();
        let file = root.path().join(format!("sql/{missing}.sql"));
        std::fs::remove_file(&file).unwrap();
        let mut app = App::new(Vec::new());
        app.restore_workspace(store.load_session().unwrap().sql.unwrap(), None);
        app.workspace_status = store.status.clone();
        let mut session = WorkspaceSession::new(app.workspace_snapshot(), Default::default());
        assert_eq!(app.active_console().id, first);
        app.update(Action::ReplaceEditor("SELECT 3".into()));
        assert_eq!(app.editor_text(first).unwrap(), "SELECT 3");
        assert!(render(&app).contains("RECOVERY"));
        app.notify_warning("Workspace recovery", "Startup recovery notice");
        assert!(render(&app).contains("Startup recovery notice"));
        assert!(key(&mut app, KeyCode::F(2)).is_empty());
        app.update(Action::OmniPaste("workspace recovery".into()));
        let commands = key(&mut app, KeyCode::Enter);
        assert!(complete(&mut app, &mut store, &mut session, commands).is_empty());
        assert!(render(&app).contains("WORKSPACE RECOVERY"));
        std::fs::write(file, "SELECT 2 repaired").unwrap();
        let commands = key(&mut app, KeyCode::Char('r'));
        assert!(complete(&mut app, &mut store, &mut session, commands).is_empty());
        assert_eq!(app.editor_text(first).unwrap(), "SELECT 3");
        assert_eq!(app.editor_text(missing).unwrap(), "SELECT 2 repaired");
        let commands = key(&mut app, KeyCode::Char('m'));
        assert!(complete(&mut app, &mut store, &mut session, commands).is_empty());
        let preview = render(&app);
        assert!(preview.contains("MERGE RECOVERY"));
        assert!(!preview.contains("Startup recovery notice"));
        assert!(
            app.notifications
                .history()
                .any(|n| n.body == "Startup recovery notice")
        );
        key(&mut app, KeyCode::Esc);
        assert!(store.status.recovery.is_some());
        let commands = key(&mut app, KeyCode::Char('m'));
        complete(&mut app, &mut store, &mut session, commands);
        let commands = key(&mut app, KeyCode::Enter);
        assert!(complete(&mut app, &mut store, &mut session, commands).is_empty());
        assert!(app.overlay.is_none() && app.workspace_status.recovery.is_none());
        assert!(
            store
                .load()
                .unwrap()
                .unwrap()
                .sql
                .contains(&(first, "SELECT 3".into()))
        );
        let commands = app.update(Action::WorkspaceRecovery(RecoveryAction::Open));
        complete(&mut app, &mut store, &mut session, commands);
        key(&mut app, KeyCode::Enter);
        let copy = key(&mut app, KeyCode::Char('c'));
        assert!(matches!(
            copy.as_slice(),
            [Command::PersistWorkspace { .. }]
        ));
        assert_ne!(app.active_console().id, first);
        assert_ne!(app.active_console().id, missing);
        assert!(app.active_console().execution_target.is_none());
    }
}
