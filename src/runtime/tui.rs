use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use crossterm::event::EventStream;
use futures_util::StreamExt;
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval},
};
use uuid::Uuid;

use super::{RunOutcome, Runtime, load_startup_profiles};
use crate::{
    action::{Action, Command},
    app::App,
    cli::{Cli, ColorMode, MouseMode},
    input::keymap::{KeySequenceState, Keymap},
    persistence::{
        paths::AppPaths,
        secrets::NativeSecretStore,
        workspace::{WorkspaceSession, WorkspaceStore},
    },
    terminal::TerminalSession,
    ui::{self, UiState, icons::IconSet, theme::Theme},
};

mod drafts;
mod input;
mod viewport;

struct Tui {
    terminal: TerminalSession,
    keymap: Keymap,
    icons: IconSet,
    theme: Theme,
    state: UiState,
    rendered_sequence: Option<KeySequenceState>,
    cursor_style: Option<ui::CursorStyle>,
}

impl Tui {
    fn draw(&mut self, app: &mut App, runtime: &mut Runtime) -> std::io::Result<()> {
        self.keymap.set_sequence_width(self.terminal.size()?.width);
        self.rendered_sequence = self.keymap.sequence_state(app, Instant::now());
        viewport::draw_with_editor_viewport_sync(app, runtime, &mut self.state, |app, state| {
            self.terminal.draw(|frame| {
                ui::render_with_state_using_icons_sequence_and_theme(
                    frame,
                    app,
                    state,
                    self.icons,
                    self.rendered_sequence.as_ref(),
                    self.theme,
                )
            })
        })?;
        let style = self.state.cursor.map(|cursor| cursor.style);
        if let Some(style) = style
            && self.cursor_style != Some(style)
        {
            self.terminal.set_cursor_style(style)?;
        }
        self.cursor_style = style;
        viewport::sync(app, runtime, &self.state);
        Ok(())
    }

    fn sequence_changed(&mut self, app: &App, now: Instant) -> bool {
        sequence_redraw_needed(
            &self.rendered_sequence,
            &self.keymap.sequence_state(app, now),
        )
    }

    fn tick(&mut self, app: &mut App, runtime: &mut Runtime) -> bool {
        let now = Instant::now();
        let mut redraw = app.advance_profile_url_parse(now);
        // Read at most once per frame, including with animations disabled.
        redraw |= runtime.poll_query_preview(app);
        redraw |= self.keymap.expire_pending(app, now);
        let now_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let refresh_commands = app.dashboard_refresh_commands(now_millis);
        redraw |= !refresh_commands.is_empty();
        for command in refresh_commands {
            runtime.dispatch(command);
        }
        for command in app.update(Action::RedisPreviewTick) {
            runtime.dispatch(command);
        }
        // A held text-selection drag keeps scrolling after its pointer,
        // so one gesture can select text off screen.
        if let Some((session_id, rows)) = self
            .state
            .follow_text_drag()
            .filter(|(session_id, rows)| app.text_drag_can_scroll(*session_id, *rows))
        {
            apply_action(
                app,
                runtime,
                Action::ReadOnlyEditorScroll {
                    session_id,
                    rows,
                    columns: 0,
                },
            );
            redraw = true;
        }
        redraw |= app.notifications.expire(now);
        redraw |= self.state.advance_animations(now);
        redraw || self.sequence_changed(app, now)
    }
}

#[derive(Clone, Debug)]
enum ThemeUpdate {
    Theme(Theme),
    Error(String),
}

fn apply_theme_update(theme: &mut Theme, update: ThemeUpdate) -> (bool, Option<String>) {
    match update {
        ThemeUpdate::Theme(next) => {
            let changed = *theme != next;
            *theme = next;
            (changed, None)
        }
        ThemeUpdate::Error(error) => (false, Some(error)),
    }
}

async fn poll_external_theme(
    path: std::path::PathBuf,
    sender: tokio::sync::watch::Sender<ThemeUpdate>,
) {
    let mut source = crate::ui::theme::external::ExternalThemeSource::new(path);
    let mut ticker = interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let update = match source.check().await {
            crate::ui::theme::external::SourceOutcome::ThemeChanged(theme) => {
                ThemeUpdate::Theme(theme)
            }
            crate::ui::theme::external::SourceOutcome::Error(error) => {
                ThemeUpdate::Error(error.to_string())
            }
            crate::ui::theme::external::SourceOutcome::Unchanged => continue,
        };
        if sender.send(update).is_err() {
            break;
        }
    }
}

pub async fn run_tui(cli: Cli) -> Result<RunOutcome> {
    run_tui_with_drafts(cli, None).await
}

pub async fn run_tui_with_drafts(cli: Cli, bridge: Option<String>) -> Result<RunOutcome> {
    let project = crate::project::ProjectContext::resolve_current()
        .context("failed to resolve current project")?;
    let startup = load_startup_profiles(&cli)?;
    let paths = AppPaths::discover()?;
    let mut settings = crate::persistence::settings::AppSettings::load(paths.settings_file())
        .context("failed to load application settings")?;
    settings.apply_cli_overrides(
        cli.mouse,
        cli.color,
        cli.icons,
        cli.motion,
        cli.confirm_execution,
    );
    let mut workspace_store =
        WorkspaceStore::new(paths.workspace_file(), paths.workspace_sql_dir());
    let workspace = workspace_store
        .load_session()
        .context("failed to load workspace")?;
    let mut app = App::with_startup_project(
        startup.profiles.clone(),
        startup.persisted.clone(),
        settings.execution.confirmation,
        project,
    );
    if cli.read_only {
        app.set_data_operation_write_policy(crate::agent::policy::WritePolicy::Deny);
    }
    app.set_default_connection_access(settings.connections.default_access);
    app.set_explorer_auto_reveal_active_tab(settings.explorer.auto_reveal_active_tab);
    app.connection_groups = startup.collection.groups.clone();
    app.explorer.normalized.sync_organization(
        startup.collection.groups.clone(),
        app.profiles.iter().map(|profile| profile.id).collect(),
        &app.profiles
            .iter()
            .map(|profile| (profile.id, profile.group_id))
            .collect(),
    );
    app.add_unavailable_profiles(&startup.unavailable);
    if !startup.unavailable.is_empty() {
        app.notify_warning(
            "Profile",
            format!(
                "{} connection profile(s) are not supported by this version",
                startup.unavailable.len()
            ),
        );
    }
    app.workspace_status = workspace_store.status.clone();
    if let Some(sql) = workspace.sql {
        app.restore_workspace(sql, startup.selected);
    }
    if let Some(mongo) = workspace.mongo {
        app.restore_mongo_workspace(mongo);
    }
    if let Some(warning) = workspace.warning {
        app.notify_warning("Workspace recovery", warning);
    }
    app.set_dashboard_refresh_interval_millis(settings.dashboard_refresh_interval_millis());
    app.sql_history = settings.history.sql;
    app.set_help_panel_view(settings.ui.help_panel);
    app.set_record_view_mode(settings.ui.record_view);
    app.set_key_bindings(settings.keybindings.key_bindings()?);
    app.reveal_startup_profile(startup.selected);
    app.focus = crate::model::workspace::Focus::Explorer;
    let (event_sender, mut event_receiver) = mpsc::unbounded_channel();
    let mut runtime = Runtime::new_with_collection(
        startup.collection,
        startup.persisted,
        startup.session_secrets,
        startup.startup_password,
        startup.profile_store,
        Arc::new(NativeSecretStore),
        event_sender,
    );
    app.catalog_cache =
        crate::catalog_cache::CatalogCache::open(settings.explorer.catalog_cache, &paths.state_dir);
    runtime.catalog_cache = app.catalog_cache.clone();
    runtime.set_data_operation_project_root(app.project.root.clone());
    runtime.favorites = Some(crate::persistence::favorites::Library {
        personal: paths.data_dir.clone(),
        project: app.project.root.clone(),
        project_dirs: settings.favorites.project_dirs.clone(),
    });
    if cli.read_only {
        runtime.set_data_operation_write_policy(crate::agent::policy::WritePolicy::Deny);
    }
    if let Err(error) = runtime.open_tui_history(paths.history_file()).await {
        app.notify_warning(
            "SQL history",
            format!("History unavailable. Queries will not be recorded. Open F7 to retry. {error}"),
        );
    } else {
        runtime.dispatch(Command::CleanupSqlHistory {
            overlay_id: None,
            request: crate::persistence::sql_history::CleanupRequest::Startup(
                settings.history.sql.retention_days,
            ),
        });
    }
    runtime.install_workspace_store(
        workspace_store,
        WorkspaceSession::new(app.workspace_snapshot(), app.mongo_workspace_snapshot()),
    );
    runtime.set_settings_store(crate::persistence::settings::SettingsStore::new(
        paths.settings_file(),
    ));
    app.export_clipboard = settings.terminal.clipboard;
    runtime.set_clipboard_config(settings.terminal.clipboard);
    let terminal = TerminalSession::enter(settings.terminal.mouse != MouseMode::Off)
        .context("failed to initialize terminal")?;
    let icons = IconSet::new(settings.ui.icons);
    let mut theme = Theme::for_color_mode(settings.terminal.color);
    let mut external_theme_source = cli
        .theme_file
        .clone()
        .filter(|_| settings.terminal.color != ColorMode::Never)
        .map(crate::ui::theme::external::ExternalThemeSource::new);
    if let Some(source) = external_theme_source.as_mut() {
        match source.check().await {
            crate::ui::theme::external::SourceOutcome::ThemeChanged(next) => theme = next,
            crate::ui::theme::external::SourceOutcome::Error(error) => {
                app.notify_warning("Theme", error.to_string());
            }
            crate::ui::theme::external::SourceOutcome::Unchanged => {}
        }
    }
    let mut terminal_events = EventStream::new().peekable();
    let keymap = Keymap::with_sequence_timeout_and_bindings(
        Duration::from_millis(settings.keybindings.sequence_timeout_ms),
        settings
            .keybindings
            .key_bindings()
            .context("failed to parse application keybindings")?,
    );
    let mut ticker = interval(Duration::from_millis(33));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let (theme_sender, mut theme_receiver) = tokio::sync::watch::channel(ThemeUpdate::Theme(theme));
    let mut theme_task = cli
        .theme_file
        .clone()
        .filter(|_| settings.terminal.color != ColorMode::Never)
        .map(|path| tokio::spawn(poll_external_theme(path, theme_sender)));

    let mut drafts = drafts::listen(bridge, &app.project.root);
    let mut tui = Tui {
        terminal,
        keymap,
        icons,
        theme,
        state: UiState::with_motion(settings.ui.motion),
        rendered_sequence: None,
        cursor_style: None,
    };
    let result: Result<Option<std::path::PathBuf>> = async {
        apply_startup_action_with_runtime(&mut app, &mut runtime, startup.selected);
        runtime.dispatch(Command::CheckSecretStoreAvailability);
        tui.draw(&mut app, &mut runtime)?;
        let startup_check_due =
            crate::persistence::update_check::UpdateCheckCache::read(&paths.update_check_file())
                .is_none_or(|cache| {
                    !cache.is_fresh(
                        std::time::SystemTime::now(),
                        Duration::from_secs(settings.update_check_interval_hours() * 60 * 60),
                    )
                });
        if settings.updates.check_on_startup && startup_check_due {
            runtime.dispatch(Command::ScheduleUpdateCheck { delay_ms: 1_500 });
        }

        while !app.should_quit {
            let redraw = tokio::select! {
                Some(request) = drafts.recv() => {
                    request.deliver(&mut app);
                    tui.keymap.expire_pending(&app, Instant::now());
                    true
                }
                terminal_event = terminal_events.next() => {
                    let Some(event) = terminal_event else { break };
                    tui.handle_input(
                        event.context("terminal input failed")?,
                        &mut app,
                        &mut runtime,
                        &mut terminal_events,
                    ).await
                }
                Some(action) = event_receiver.recv() => {
                    let saving_temporary = matches!(app.overlay, Some(crate::model::workspace::Overlay::TemporaryClose { saving: Some(_), .. }));
                    let deadline = tokio::time::Instant::now() + BACKGROUND_BATCH_BUDGET;
                    apply_ready_actions(action, &mut event_receiver, deadline, |action| {
                        if let Action::Osc52Clipboard { payload } = action {
                            match tui.terminal.write_osc52(&payload.text, settings.terminal.clipboard.max_bytes) {
                                Ok(()) => app.notify_info(
                                    "Clipboard",
                                    format!("Sent {} to terminal clipboard", payload.description),
                                ),
                                Err(error) => app.notify_error("Clipboard", error.to_string()),
                            }
                        } else {
                            apply_action(&mut app, &mut runtime, action);
                        }
                        // A focus change can invalidate a key prefix even if a
                        // subsequent action in this batch changes it back.
                        tui.keymap.expire_pending(&app, Instant::now());
                        app.should_quit
                    }) || saving_temporary || tui.sequence_changed(&app, Instant::now())
                }
                changed = theme_receiver.changed(), if theme_task.is_some() => {
                    if changed.is_ok() {
                        let (changed, error) = apply_theme_update(&mut tui.theme, theme_receiver.borrow_and_update().clone());
                        if let Some(error) = error {
                            app.notify_warning("Theme", error);
                            true
                        } else {
                            changed
                        }
                    } else {
                        theme_task.take();
                        false
                    }
                }
                _ = ticker.tick() => tui.tick(&mut app, &mut runtime),
            };
            if redraw && !app.should_quit {
                tui.draw(&mut app, &mut runtime)?;
            }
        }

        Ok(app.restart_path.take())
    }
    .await;

    drop(tui);
    if let Some(theme_task) = theme_task.take() {
        theme_task.abort();
        let _ = theme_task.await;
    }
    runtime.shutdown().await;
    app.catalog_cache.flush();
    result.map(|restart_path| match restart_path {
        Some(executable) => RunOutcome::Restart { executable },
        None => RunOutcome::Exit,
    })
}

pub fn apply_startup_action(app: &mut App, selected: Option<Uuid>) {
    if let Some(action) = startup_action(selected) {
        app.update(action);
    }
}

fn apply_startup_action_with_runtime(app: &mut App, runtime: &mut Runtime, selected: Option<Uuid>) {
    if let Some(action) = startup_action(selected) {
        apply_action(app, runtime, action);
    }
}

fn startup_action(selected: Option<Uuid>) -> Option<Action> {
    selected.map(|profile_id| Action::RequestProfileConnect { profile_id })
}

fn apply_action(app: &mut App, runtime: &mut Runtime, action: Action) {
    let finished_search = match &action {
        Action::CatalogSearchSucceeded { owner, page } => {
            Some((*owner, page.session_id, page.generation))
        }
        Action::CatalogSearchFailed {
            owner,
            session_id,
            generation,
            ..
        } => Some((*owner, *session_id, *generation)),
        _ => None,
    };
    for command in app.update(action) {
        runtime.dispatch(command);
    }
    if let Some((owner, session_id, generation)) = finished_search {
        let key = (owner, session_id);
        if runtime
            .catalog_search_tasks
            .get(&key)
            .is_some_and(|(_, current_generation, _)| *current_generation == generation)
        {
            runtime.catalog_search_tasks.remove(&key);
        }
    }
}

fn sequence_redraw_needed(
    previous: &Option<KeySequenceState>,
    current: &Option<KeySequenceState>,
) -> bool {
    previous != current
}

const BACKGROUND_BATCH_MAX_EVENTS: usize = 32;
const BACKGROUND_BATCH_BUDGET: Duration = Duration::from_millis(2);

// Coalesce draws, never actions or commands. Snapshot the backlog so responses
// queued by dispatch cannot keep the loop busy or starve terminal input.
fn apply_ready_actions(
    first: Action,
    receiver: &mut mpsc::UnboundedReceiver<Action>,
    deadline: tokio::time::Instant,
    mut dispatch_and_should_quit: impl FnMut(Action) -> bool,
) -> bool {
    let queued = receiver.len().min(BACKGROUND_BATCH_MAX_EVENTS - 1);
    let mut redraw = false;
    let mut apply = |action| {
        // Success and flush acknowledgements update persistence bookkeeping
        // and may complete a quit. Failures and warnings remain visible.
        redraw |= !matches!(
            action,
            Action::WorkspaceSaveSucceeded { .. } | Action::WorkspaceSaveFlushed { .. }
        );
        dispatch_and_should_quit(action)
    };
    if !apply(first) {
        for _ in 0..queued {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let Ok(action) = receiver.try_recv() else {
                break;
            };
            if apply(action) {
                break;
            }
        }
    }
    redraw
}

#[cfg(test)]
mod startup_console_connection_tests {
    use super::startup_action;
    use crate::action::Action;
    use uuid::Uuid;

    #[test]
    fn startup_without_explicit_profile_does_not_prepare_a_restored_console() {
        assert_eq!(startup_action(None), None);
    }

    #[test]
    fn startup_with_explicit_profile_requests_that_profile() {
        let profile_id = Uuid::new_v4();

        assert_eq!(
            startup_action(Some(profile_id)),
            Some(Action::RequestProfileConnect { profile_id })
        );
    }
}

#[cfg(test)]
mod key_sequence_redraw_tests {
    use super::*;

    fn state(display: &str) -> KeySequenceState {
        KeySequenceState {
            prefix: crate::help::ShortcutPrefix::Leader,
            display: display.to_owned(),
            selected: 0,
            candidates: Vec::new(),
        }
    }

    #[test]
    fn sequence_redraw_needed_for_visible_state_transitions_only() {
        assert!(sequence_redraw_needed(&None, &Some(state("Space"))));
        assert!(sequence_redraw_needed(&Some(state("Space")), &None));
        assert!(!sequence_redraw_needed(&None, &None));
        assert!(!sequence_redraw_needed(
            &Some(state("Space")),
            &Some(state("Space"))
        ));
    }

    #[test]
    fn sequence_redraw_needed_is_used_for_completion_and_timeout_clear() {
        let prefix = Some(state("Space"));
        assert!(sequence_redraw_needed(&prefix, &None));
        assert!(!sequence_redraw_needed(&None, &None));
    }
}

#[cfg(test)]
mod theme_update_tests {
    use ratatui::style::Color;

    use super::{ThemeUpdate, apply_theme_update};
    use crate::ui::theme::Theme;

    #[test]
    fn applies_latest_theme_without_resetting_runtime_state() {
        let mut current = Theme::deep_space();
        let mut next = current;
        next.background = Color::Rgb(1, 2, 3);

        assert_eq!(
            apply_theme_update(&mut current, ThemeUpdate::Theme(next)),
            (true, None)
        );
        assert_eq!(current.background, Color::Rgb(1, 2, 3));
        assert_eq!(
            apply_theme_update(&mut current, ThemeUpdate::Theme(next)),
            (false, None)
        );
    }

    #[test]
    fn theme_errors_keep_the_current_theme() {
        let mut current = Theme::deep_space();
        let original = current;

        assert_eq!(
            apply_theme_update(&mut current, ThemeUpdate::Error("invalid".to_owned())),
            (false, Some("invalid".to_owned()))
        );
        assert_eq!(current, original);
    }
}

#[cfg(test)]
mod background_batch_tests {
    use super::*;
    use tokio::time::Instant;

    fn deadline() -> Instant {
        Instant::now() + BACKGROUND_BATCH_BUDGET
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_preserves_order_and_requests_one_draw_per_bounded_batch() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let count = 2 * BACKGROUND_BATCH_MAX_EVENTS + 1;
        for index in 0..count {
            sender
                .send(Action::WorkspaceSaveWarning(index.to_string()))
                .unwrap();
        }

        let mut seen = Vec::new();
        let mut draws = 0;
        while let Ok(first) = receiver.try_recv() {
            let redraw = apply_ready_actions(first, &mut receiver, deadline(), |action| {
                let Action::WorkspaceSaveWarning(value) = action else {
                    panic!()
                };
                seen.push(value.parse::<usize>().unwrap());
                false
            });
            draws += usize::from(redraw);
        }
        assert_eq!(seen, (0..count).collect::<Vec<_>>());
        assert_eq!(draws, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn acknowledgements_dispatch_completion_and_quit_without_a_draw_or_overreading() {
        let mut app = App::new(Vec::new());
        let commands = app.update(Action::Quit);
        let [
            Command::PersistWorkspace { revision, .. },
            Command::FlushWorkspace { .. },
        ] = commands.as_slice()
        else {
            panic!("expected a save and flush");
        };
        let revision = *revision;
        let (sender, mut receiver) = mpsc::unbounded_channel();
        sender
            .send(Action::WorkspaceSaveFlushed { revision })
            .unwrap();
        sender
            .send(Action::WorkspaceSaveWarning("later".into()))
            .unwrap();

        let mut dispatches = Vec::new();
        let redraw = apply_ready_actions(
            Action::WorkspaceSaveSucceeded { revision },
            &mut receiver,
            deadline(),
            |action| {
                dispatches.extend(app.update(action));
                app.should_quit
            },
        );
        assert!(!redraw);
        assert!(app.should_quit);
        assert!(matches!(dispatches.as_slice(), [
            Command::CompleteWorkspaceSave { revision: saved, succeeded: true },
            Command::Quit
        ] if *saved == revision));
        assert_eq!(
            receiver.try_recv().unwrap(),
            Action::WorkspaceSaveWarning("later".into())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_visible_event_between_acknowledgements_is_not_suppressed() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let clipboard = Action::Osc52Clipboard {
            payload: crate::clipboard::ClipboardPayload {
                text: "abc".into(),
                description: "cell".into(),
                sensitive: false,
            },
        };
        sender.send(clipboard.clone()).unwrap();
        sender
            .send(Action::WorkspaceSaveFlushed { revision: 1 })
            .unwrap();
        let mut seen = Vec::new();
        let redraw = apply_ready_actions(
            Action::WorkspaceSaveSucceeded { revision: 1 },
            &mut receiver,
            deadline(),
            |action| {
                seen.push(action);
                sender.send(Action::WorkspaceSaveRetry).unwrap();
                false
            },
        );
        assert!(redraw);
        assert_eq!(
            seen,
            vec![
                Action::WorkspaceSaveSucceeded { revision: 1 },
                clipboard,
                Action::WorkspaceSaveFlushed { revision: 1 },
            ]
        );
        assert_eq!(
            receiver.len(),
            3,
            "responses generated by this batch must wait"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_budget_still_dispatches_the_received_action() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        sender.send(Action::WorkspaceSaveRetry).unwrap();
        let mut seen = Vec::new();
        let redraw = apply_ready_actions(
            Action::WorkspaceSaveWarning("error".into()),
            &mut receiver,
            Instant::now(),
            |action| {
                seen.push(action);
                false
            },
        );
        assert!(redraw);
        assert_eq!(seen, vec![Action::WorkspaceSaveWarning("error".into())]);
        assert_eq!(receiver.try_recv().unwrap(), Action::WorkspaceSaveRetry);
    }
}
