use super::*;
use crate::{
    model::{
        favorites::{FavoriteAction, SaveFavorite},
        omni::{OmniFilter, OmniItem, OmniItemAction, OmniItemId, OmniState, OmniStep},
        sql_history_view::SqlHistoryMode,
    },
    persistence::favorites::{Entry, Job, Location, Request, Response},
};

fn request(slot: &mut Option<Uuid>, request: Request) -> Vec<Command> {
    let id = Uuid::new_v4();
    *slot = Some(id);
    vec![Command::Favorite(Box::new(Job { id, request }))]
}

fn favorite_item(entry: Entry) -> OmniItem {
    let file = entry
        .relative
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let folder = entry
        .relative
        .parent()
        .expect("relative SQL path")
        .display();
    let location = match entry.location {
        Location::Personal => "Personal",
        Location::Project => "Project",
    };
    let mut item = OmniItem::new(
        OmniItemId::Favorite(entry.location, entry.relative.clone()),
        file,
        format!("{location} / {folder}"),
        "SQL",
        OmniItemAction::OpenFavorite {
            entry: entry.clone(),
            preview: None,
        },
    );
    item.keywords
        .push(entry.relative.to_string_lossy().into_owned());
    item
}

impl App {
    pub(super) fn finish_omni_input(&mut self, previous: Option<Command>) -> Vec<Command> {
        if self
            .omni
            .as_ref()
            .is_some_and(|omni| omni.step == OmniStep::Root && omni.filter == OmniFilter::Favorites)
        {
            let omni = self.omni.take().expect("omni root");
            let mut commands = self.enter_favorites(omni);
            commands.extend(self.replace_omni_search(previous));
            return commands;
        }
        self.refresh_omni_items();
        self.replace_omni_search(previous)
    }

    // The prefix is a local-only step, not a token in a remote query. Editing
    // the input (including clearing or undoing it) cannot switch to the catalog.
    pub(super) fn enter_favorites(&mut self, mut omni: OmniState) -> Vec<Command> {
        let query = if omni.filter == OmniFilter::Favorites {
            let text = omni.parsed_query();
            omni.query = Default::default();
            text
        } else {
            String::new()
        };
        omni.push_step(OmniStep::Favorites);
        omni.query.set(query);
        self.omni = Some(omni);
        self.refresh_favorites()
    }

    fn refresh_favorites(&mut self) -> Vec<Command> {
        let Some(omni) = self.omni.as_mut().filter(|o| o.step == OmniStep::Favorites) else {
            return vec![];
        };
        if omni.favorite_request.is_some() {
            return vec![];
        }
        omni.status = Some("Reading local SQL files…".into());
        omni.items.clear();
        request(&mut omni.favorite_request, Request::List)
    }

    pub(super) fn read_favorite(&mut self, mut omni: OmniState) -> Vec<Command> {
        let commands = if omni.favorite_request.is_none()
            && let Some(OmniItemAction::OpenFavorite { entry, .. }) =
                omni.selected_item().map(|i| i.action.clone())
        {
            omni.status = Some("Reading SQL file…".into());
            request(&mut omni.favorite_request, Request::Read(entry))
        } else {
            vec![]
        };
        self.omni = Some(omni);
        commands
    }

    fn finish_favorite_read(&mut self, result: Result<Response, String>) -> Vec<Command> {
        let Some(mut omni) = self.omni.take() else {
            return vec![];
        };
        omni.favorite_request = None;
        match result {
            Ok(Response::Listed { entries, warning }) => {
                omni.set_items(entries.into_iter().map(favorite_item).collect());
                omni.status = warning;
            }
            Ok(Response::Changed { entry, preview }) => {
                // Show a local preview. Opening requires a second explicit read,
                // which checks the revised identity again.
                omni.status = None;
                if let Some(item) = omni
                    .items
                    .iter_mut()
                    .find(|item| Some(&item.id) == omni.selected.as_ref())
                    && matches!(&item.action, OmniItemAction::OpenFavorite { entry: old, .. }
                        if entry.relative == old.relative && entry.location == old.location)
                {
                    item.action = OmniItemAction::OpenFavorite {
                        entry,
                        preview: Some(format!("Changed · Enter to reopen · {preview}")),
                    };
                }
            }
            Ok(Response::Read(entry, sql)) => {
                omni.status = None;
                if matches!(omni.selected_item().map(|i| &i.action),
                    Some(OmniItemAction::OpenFavorite { entry: current, .. }) if current == &entry)
                {
                    let history_id = match &omni.origin_overlay {
                        Some(Overlay::SqlHistory(view)) => Some(view.editor_session_id),
                        _ => None,
                    };
                    if self.suspend_omni_origin(&mut omni) {
                        if let Some(id) = history_id {
                            self.editor.close_console(id);
                        }
                        self.help_panel_session = None;
                        self.record_active_location();
                        self.open_detached_sql_draft(self.next_console_name(), &sql);
                        self.notify_info(
                            "SQL favorites",
                            "Opened an unbound copy. The original file is unchanged.",
                        );
                        return vec![self.persist_workspace_command()];
                    }
                }
            }
            Err(message) => omni.status = Some(format!("{message} · Ctrl-r refresh")),
            _ => {}
        }
        self.omni = Some(omni);
        vec![]
    }

    pub(super) fn open_save_favorite(&mut self) -> Vec<Command> {
        let mut save = SaveFavorite::default();
        match &self.overlay {
            Some(Overlay::SqlHistory(view)) => {
                let Some(item) = view.selected_item().filter(|i| {
                    view.mode == SqlHistoryMode::Browse
                        && !view.loading
                        && i.draft_sql(view.selected_detail).is_some()
                }) else {
                    self.notify_warning(
                        "SQL favorites",
                        "Select a visible SQL history entry first",
                    );
                    return vec![];
                };
                save.source = if item.source_sql.is_none() {
                    "Archived SQL · may include pagination"
                } else {
                    item.source_label(view.selected_detail)
                };
                save.statement = item.draft_sql(view.selected_detail).map(str::to_owned);
                if let Some(Overlay::SqlHistory(view)) = self.overlay.take() {
                    save.history = Some(view);
                }
            }
            None if self.active_console_opt().is_some()
                && !self.active_console_is_search_rest() =>
            {
                let id = self.active_console().id;
                let Ok(buffer) = self.editor_text(id) else {
                    return vec![];
                };
                save.buffer = Some(buffer);
                save.source = "No SQL at cursor";
                if let Ok(Some(scope)) = self.editor.current_scope(id, self.editor_sql_dialect()) {
                    save.source = match scope.kind {
                        sql::ScopeKind::CurrentStatement => "Current statement",
                        _ => "Selected SQL",
                    };
                    save.statement = Some(scope.sql);
                }
            }
            _ => {
                self.notify_warning(
                    "SQL favorites",
                    "Choose a SQL console or a SQL history entry",
                );
                return vec![];
            }
        }
        self.overlay = Some(Overlay::SaveFavorite(Box::new(save)));
        vec![]
    }

    pub(super) fn update_favorite(&mut self, action: FavoriteAction) -> Vec<Command> {
        use FavoriteAction::*;
        match action {
            OpenSave => return self.open_save_favorite(),
            Refresh => return self.refresh_favorites(),
            Complete(id, result)
                if self.omni.as_ref().is_some_and(|o| {
                    o.step == OmniStep::Favorites && o.favorite_request == Some(id)
                }) =>
            {
                return self.finish_favorite_read(*result);
            }
            _ => {}
        }
        let Some(Overlay::SaveFavorite(view)) = &mut self.overlay else {
            return vec![];
        };
        match action {
            Complete(id, result) if view.pending == Some(id) => {
                view.pending = None;
                match *result {
                    Ok(Response::Reviewed(plan)) => view.review = Some(plan),
                    Ok(Response::Saved) => {
                        self.overlay = view.history.take().map(Overlay::SqlHistory);
                        self.notify_success("SQL favorites", "SQL file saved");
                    }
                    Err(message) => {
                        view.error = Some(message);
                        view.review = None;
                    }
                    _ => {}
                }
            }
            _ if view.pending.is_some() => {}
            Back => {
                if view.review.take().is_none() {
                    self.overlay = view.history.take().map(Overlay::SqlHistory);
                }
            }
            Enter => {
                let Some(sql) = view.sql() else {
                    view.error = Some("No SQL selected. Use Ctrl-f for the whole buffer".into());
                    return vec![];
                };
                let operation = match &view.review {
                    Some(plan) => Request::Save(plan.clone(), sql.to_owned()),
                    None => Request::Review(view.location(), view.name.value().to_owned()),
                };
                view.error = None;
                return request(&mut view.pending, operation);
            }
            _ if view.review.is_some() => {}
            ToggleLocation => {
                view.project = !view.project;
                view.error = None;
            }
            ToggleBuffer if view.buffer.is_some() => {
                view.full_buffer = !view.full_buffer;
                view.error = None;
            }
            Edit(edit) => {
                view.name.apply(edit);
                view.error = None;
            }
            Paste(name) => {
                if name.contains(char::is_control) || name.len() > 244 {
                    view.error =
                        Some("Paste only a short file name, without control characters".into());
                } else {
                    view.name.paste(name);
                    view.error = None;
                }
            }
            _ => {}
        }
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        action::CatalogSearchOwner,
        input::keymap::{Keymap, map_paste},
        model::{
            execution_target::ExecutionTarget,
            sql_history::{ExecutionHistory, HistoryLanguage},
            sql_history_view::SqlHistoryState,
            text_input::TextInputEdit,
        },
        persistence::favorites::Library,
        profile::import_connection_url,
    };
    use std::fs;
    use tempfile::TempDir;

    fn library() -> (TempDir, Library) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib = Library {
            project: root.join("project"),
            personal: root.join("app"),
            project_dirs: vec!["queries".into()],
        };
        fs::create_dir(&lib.project).unwrap();
        (tmp, lib)
    }

    fn action_for(lib: &Library, commands: Vec<Command>) -> Action {
        assert_eq!(commands.len(), 1);
        let Command::Favorite(job) = commands.into_iter().next().unwrap() else {
            panic!("expected a local file operation")
        };
        Action::Favorite(FavoriteAction::Complete(
            job.id,
            Box::new(lib.execute(job.request).map_err(|e| e.to_string())),
        ))
    }

    fn key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Vec<Command> {
        use crossterm::event::KeyEvent;
        let action = Keymap::default()
            .map(KeyEvent::new(code, modifiers), app)
            .unwrap();
        app.update(action)
    }

    fn enter(app: &mut App, lib: &Library) -> Vec<Command> {
        let commands = key(app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(action_for(lib, commands))
    }

    fn save(app: &App) -> &SaveFavorite {
        let Some(Overlay::SaveFavorite(form)) = &app.overlay else {
            panic!("missing save form")
        };
        form
    }

    fn history(language: HistoryLanguage, source: Option<&str>) -> App {
        let mut app = App::new(vec![]);
        let profile = import_connection_url(":memory:", Some("orders"))
            .unwrap()
            .profile;
        let item = ExecutionHistory::running(
            Uuid::new_v4(),
            None,
            &ExecutionTarget::from_profile(&profile),
            "select * from (select 1) as __lazydb_page LIMIT 501".into(),
            source.map(str::to_string),
            language,
        );
        app.overlay = Some(Overlay::SqlHistory(SqlHistoryState {
            selected_execution: Some(item.execution_id),
            items: vec![item],
            ..Default::default()
        }));
        app
    }

    #[test]
    fn history_saves_only_original_sql_after_review_and_restores_the_list() {
        let (_tmp, lib) = library();
        let source = "select '订单';\n";
        let mut app = history(HistoryLanguage::Sql, Some(source));
        let original = app.overlay.clone();
        assert!(key(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL).is_empty());
        assert_eq!(save(&app).sql(), Some(source));
        for action in map_paste("订单".into(), &app) {
            assert!(app.update(action).is_empty());
        }
        assert!(enter(&mut app, &lib).is_empty());
        assert!(!lib.personal.exists());
        assert!(map_paste("cannot change".into(), &app).is_empty());
        let mut repeat = crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        repeat.kind = crossterm::event::KeyEventKind::Repeat;
        assert!(Keymap::default().map(repeat, &app).is_none());
        assert!(enter(&mut app, &lib).is_empty());
        assert_eq!(
            fs::read_to_string(lib.personal.join("favorites/订单.sql")).unwrap(),
            source
        );
        assert_eq!(app.overlay, original);
        key(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        app.update(Action::Favorite(FavoriteAction::Paste("订单".into())));
        enter(&mut app, &lib);
        assert!(save(&app).error.is_some());
        assert_eq!(save(&app).name.value(), "订单");
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.overlay, original);
    }

    #[test]
    fn favorite_excludes_hidden_failed_non_sql_and_detail_history_entries() {
        for language in [HistoryLanguage::Rest, HistoryLanguage::Mongo] {
            let mut app = history(language, None);
            app.update(Action::Favorite(FavoriteAction::OpenSave));
            assert!(matches!(app.overlay, Some(Overlay::SqlHistory(_))));
        }
        let mut app = history(HistoryLanguage::Sql, None);
        let Some(Overlay::SqlHistory(view)) = &mut app.overlay else {
            unreachable!()
        };
        view.error = Some("page failed".into());
        app.update(Action::Favorite(FavoriteAction::OpenSave));
        assert!(matches!(app.overlay, Some(Overlay::SqlHistory(_))));
        let mut app = history(HistoryLanguage::Sql, None);
        let Some(Overlay::SqlHistory(view)) = &mut app.overlay else {
            unreachable!()
        };
        view.mode = SqlHistoryMode::Sql;
        app.update(Action::Favorite(FavoriteAction::OpenSave));
        assert!(matches!(app.overlay, Some(Overlay::SqlHistory(_))));
        let mut app = history(HistoryLanguage::Sql, None);
        app.update(Action::OpenOmni);
        app.update(Action::OmniPaste(">save sql as favorite".into()));
        app.update(Action::OmniConfirm);
        assert!(save(&app).source.contains("Archived"));
        assert!(save(&app).sql().unwrap().contains("__lazydb_page"));
    }

    #[test]
    fn blank_selection_never_saves_the_buffer_without_explicit_choice() {
        let mut app = App::new(vec![]);
        let sql = "SELECT 1;\n   \nSELECT 2;";
        app.update(Action::ReplaceEditor(sql.into()));
        for code in [
            KeyCode::Esc,
            KeyCode::Char('g'),
            KeyCode::Char('g'),
            KeyCode::Char('j'),
            KeyCode::Char('V'),
        ] {
            app.update(Action::EditorKey(crossterm::event::KeyEvent::new(
                code,
                KeyModifiers::NONE,
            )));
        }
        app.update(Action::Favorite(FavoriteAction::OpenSave));
        assert!(save(&app).sql().is_none());
        assert!(key(&mut app, KeyCode::Enter, KeyModifiers::NONE).is_empty());
        key(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert_eq!(save(&app).sql(), Some(sql));
        assert!(key(&mut app, KeyCode::Tab, KeyModifiers::NONE).is_empty());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(56, 16)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(
            text.contains("Full buffer")
                && text.contains("may enter Git")
                && text.contains("Esc cancel")
        );
    }

    #[test]
    fn editor_retains_scope_and_buffer_requires_explicit_opt_in() {
        let (_tmp, lib) = library();
        let mut app = App::new(vec![]);
        let sql = "SELECT 1;\nSELECT 2;\nDELETE FROM orders;";
        app.update(Action::ReplaceEditor(sql.into()));
        let saved_position = app.active_editor_position();
        app.update(Action::OpenOmni);
        app.update(Action::OmniPaste(">save sql as favorite".into()));
        app.update(Action::OmniConfirm);
        assert_eq!(save(&app).sql(), Some("SELECT 1;"));
        key(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert_eq!(save(&app).sql(), Some(sql));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.active_editor_position(), saved_position);
        for code in [
            KeyCode::Esc,
            KeyCode::Char('g'),
            KeyCode::Char('g'),
            KeyCode::Char('j'),
            KeyCode::Char('V'),
        ] {
            app.update(Action::EditorKey(crossterm::event::KeyEvent::new(
                code,
                KeyModifiers::NONE,
            )));
        }
        app.update(Action::OpenOmni);
        app.update(Action::OmniPaste(">save sql as favorite".into()));
        app.update(Action::OmniConfirm);
        assert_eq!(save(&app).sql().unwrap().trim(), "SELECT 2;");
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        app.update(Action::Favorite(FavoriteAction::Paste("query".into())));
        enter(&mut app, &lib);
        assert!(!lib.project.join(".lazydb").exists());
        enter(&mut app, &lib);
        assert_eq!(
            fs::read_to_string(lib.project.join(".lazydb/queries/query.sql"))
                .unwrap()
                .trim(),
            "SELECT 2;"
        );
        assert_eq!(app.active_editor_text().unwrap(), sql);
    }

    #[test]
    fn favorite_input_owns_mongo_keys_and_survives_help_toggles() {
        let (_tmp, lib) = library();
        let mut app = App::new(vec![]);
        app.tabs.push(WorkspaceTab::MongoDashboard(Box::default()));
        app.active_tab = app.tabs.len() - 1;
        app.update(Action::OpenOmni);
        let commands = key(&mut app, KeyCode::Char('#'), KeyModifiers::SHIFT);
        let listed = action_for(&lib, commands);
        assert!(app.update(Action::ToggleHelpPanel).is_empty());
        assert!(app.omni.as_ref().unwrap().favorite_request.is_some());
        app.update(listed);
        for ch in "run".chars() {
            assert!(key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE).is_empty());
        }
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(matches!(app.overlay, Some(Overlay::Help(_))));
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        let omni = app.omni.as_ref().unwrap();
        assert_eq!(omni.query(), "run");
        assert_eq!(omni.step, OmniStep::Favorites);
        assert!(omni.favorite_request.is_none());
    }

    #[test]
    fn favorite_search_cancels_remote_catalog_and_opens_only_current_selection_unbound() {
        let (_tmp, lib) = library();
        let dir = lib.project.join("queries");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("daily.sql"), "SELECT 'do not index';").unwrap();
        let profile = import_connection_url(":memory:", Some("local"))
            .unwrap()
            .profile;
        let mut app = App::new(vec![profile.clone()]);
        app.update(Action::ConnectionSucceeded {
            profile_id: profile.id,
            generation: 1,
            server: crate::db::ServerInfo {
                kind: profile.kind,
                version: "test".into(),
                database: ":memory:".into(),
                current_user: None,
            },
            mutation_capabilities: Default::default(),
        });
        app.update(Action::OpenOmni);
        app.update(Action::OmniPaste("sql favorites".into()));
        assert!(matches!(
            app.update(Action::OmniConfirm).as_slice(),
            [Command::Favorite(_), Command::CancelCatalogSearch { .. }]
        ));
        app.update(Action::OmniDismiss);
        app.update(Action::OpenOmni);
        let old = app.update(Action::OmniPaste("daily".into()));
        let [Command::SearchCatalog { request, .. }] = old.as_slice() else {
            panic!("missing catalog search")
        };
        app.update(Action::OmniEdit(TextInputEdit::MoveHome));
        let mut commands = app.update(Action::OmniEdit(TextInputEdit::Insert('#')));
        assert_eq!(commands.len(), 2);
        assert!(matches!(
            commands.pop(),
            Some(Command::CancelCatalogSearch { .. })
        ));
        let listed = action_for(&lib, commands);
        app.update(Action::CatalogSearchFailed {
            owner: CatalogSearchOwner::Omni,
            connection: request.connection,
            session_id: request.session_id,
            generation: request.generation,
            message: "stale".into(),
        });
        assert!(
            !app.omni
                .as_ref()
                .unwrap()
                .status
                .as_deref()
                .unwrap()
                .contains("stale")
        );
        app.update(listed);
        assert_eq!(app.omni.as_ref().unwrap().visible_items().len(), 1);
        assert!(
            app.update(Action::OmniEdit(TextInputEdit::Clear))
                .is_empty()
        );
        assert!(
            app.update(Action::OmniPaste("do not index".into()))
                .is_empty()
        );
        assert!(app.omni.as_ref().unwrap().visible_items().is_empty());
        app.update(Action::OmniEdit(TextInputEdit::Clear));
        let current = app.active_tab_id();
        let read = action_for(&lib, app.update(Action::OmniConfirm));
        app.update(Action::OmniCancel);
        assert!(app.update(read).is_empty());
        assert_eq!(app.active_tab_id(), current);
        app.update(Action::OmniDismiss);
        app.update(Action::OpenOmni);
        assert!(
            app.update(Action::OmniPaste(">sql favorites".into()))
                .is_empty()
        );
        enter(&mut app, &lib);
        fs::write(dir.join("daily.sql"), "SELECT 2;").unwrap();
        assert!(enter(&mut app, &lib).is_empty());
        assert_eq!(app.active_tab_id(), current);
        assert!(
            app.omni
                .as_ref()
                .unwrap()
                .visible_status()
                .unwrap()
                .contains("Changed · Enter to reopen · SELECT 2;")
        );
        app.update(Action::OmniPaste("no matches".into()));
        assert!(app.omni.as_ref().unwrap().visible_status().is_none());
        app.update(Action::OmniEdit(TextInputEdit::Clear));
        assert!(
            app.omni
                .as_ref()
                .unwrap()
                .visible_status()
                .unwrap()
                .contains("SELECT 2;")
        );
        let mut repeat = crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        repeat.kind = crossterm::event::KeyEventKind::Repeat;
        assert!(Keymap::default().map(repeat, &app).is_none());
        let refresh = action_for(
            &lib,
            key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        app.update(refresh);
        assert!(matches!(
            enter(&mut app, &lib).as_slice(),
            [Command::PersistWorkspace { .. }]
        ));
        assert_eq!(app.active_editor_text().unwrap(), "SELECT 2;");
        let id = app.active_console().id;
        assert!(app.active_console().execution_target.is_none());
        let mut restored = App::new(vec![profile]);
        restored.restore_workspace(app.workspace_snapshot(), None);
        assert!(
            restored
                .sql_editors
                .iter()
                .any(|s| s.id == id && s.execution_target.is_none())
        );
        app.update(Action::ReplaceEditor("changed".into()));
        assert_eq!(
            fs::read_to_string(dir.join("daily.sql")).unwrap(),
            "SELECT 2;"
        );
    }
}
