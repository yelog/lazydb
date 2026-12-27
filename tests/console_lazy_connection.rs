use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use lazydb::{
    action::{Action, Command},
    app::App,
    db::ServerInfo,
    input::keymap::Keymap,
    model::workspace::Overlay,
    persistence::workspace::WorkspaceStore,
    profile::import_connection_url,
};
use tempfile::TempDir;

#[test]
fn unbound_console_can_be_saved_restored_bound_and_executed_lazily() {
    let profile = import_connection_url(":memory:", Some("lazy-flow"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let temp = TempDir::new().unwrap();
    let store = WorkspaceStore::new(temp.path().join("workspace.toml"), temp.path().join("sql"));

    let console_id = save_unbound_console(&store, profile.clone());

    let mut restored = App::new(vec![profile]);
    restored.restore_workspace(store.load().unwrap().unwrap(), None);
    assert_eq!(restored.editor_text(console_id).unwrap(), "SELECT 1");
    assert!(restored.active_console().execution_target.is_none());

    let target = lazydb::model::execution_target::ExecutionTarget::from_profile(
        restored.profiles.first().unwrap(),
    );
    restored.update(Action::OpenConsoleTargetSelector { console_id });
    let target_index = match restored.overlay.as_ref().unwrap() {
        Overlay::TargetSelector { candidates, .. } => candidates
            .iter()
            .position(|candidate| candidate.target() == Some(&target))
            .unwrap(),
        overlay => panic!("unexpected overlay: {overlay:?}"),
    };
    restored.update(Action::SelectTargetSelector(target_index));
    assert_eq!(
        restored.active_console().execution_target.as_ref(),
        Some(&target)
    );
    assert!(
        restored
            .update(Action::RunActiveSql)
            .iter()
            .any(|command| matches!(command, Command::Connect { .. }))
    );

    let generation = restored.connection.pending_generation.unwrap();
    let commands = restored.update(Action::ConnectionSucceeded {
        profile_id,
        generation,
        server: ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "3.50".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, Command::RunQueryPage { .. }))
    );
    assert!(!matches!(
        restored.overlay,
        Some(Overlay::ExecutionConfirm { .. })
    ));
}

fn save_unbound_console(
    store: &WorkspaceStore,
    profile: lazydb::profile::ConnectionProfile,
) -> uuid::Uuid {
    let mut app = App::new(vec![profile]);
    app.reveal_startup_profile(None);
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    let console_id = app.active_console().id;
    assert!(app.active_console().execution_target.is_none());
    store.save(&app.workspace_snapshot()).unwrap();
    console_id
}

#[test]
fn cancelling_f5_then_binding_with_space_d_never_connects_or_runs_sql() {
    let profile = import_connection_url(":memory:", Some("bind-only"))
        .unwrap()
        .profile;
    let target = lazydb::model::execution_target::ExecutionTarget::from_profile(&profile);
    let mut app = App::new(vec![profile]);
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    let mut keys = Keymap::default();
    let mut press = |app: &mut App, code| {
        let event = KeyEvent::new(code, KeyModifiers::NONE);
        let action = keys.map(event, app).expect("key should be handled");
        let commands = app.update(action);
        assert!(
            !commands.iter().any(|command| matches!(
                command,
                Command::Connect { .. } | Command::RunQuery { .. } | Command::RunQueryPage { .. }
            )),
            "unexpected database command after {code:?}"
        );
    };

    press(&mut app, KeyCode::Esc); // Enter Normal mode for the editor's Space leader.
    press(&mut app, KeyCode::F(5));
    press(&mut app, KeyCode::Down);
    assert!(matches!(
        &app.overlay,
        Some(Overlay::TargetSelector { execution: Some(pending), .. })
            if pending.sql == "SELECT 1"
    ));
    press(&mut app, KeyCode::Esc);
    assert!(app.overlay.is_none());
    assert!(app.active_console().execution_target.is_none());

    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char('d'));
    assert!(matches!(
        &app.overlay,
        Some(Overlay::TargetSelector {
            execution: None,
            ..
        })
    ));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    assert!(app.overlay.is_none());
    let console = app.active_console();
    assert_eq!(console.execution_target.as_ref(), Some(&target));
    assert!(console.execution_connection.is_none());
    assert!(console.last_execution.is_none());
    assert!(app.connection.pending_generation.is_none());
}

#[test]
fn rebinding_an_inflight_f5_does_not_restore_the_old_target_or_run_sql() {
    use lazydb::model::execution_target::ExecutionTarget;

    for unbind in [false, true] {
        let first = import_connection_url(":memory:", Some("first"))
            .unwrap()
            .profile;
        let second = import_connection_url(":memory:", Some("second"))
            .unwrap()
            .profile;
        let target = ExecutionTarget::from_profile(&first);
        let next = (!unbind).then(|| ExecutionTarget::from_profile(&second));
        let mut app = App::new(vec![first, second]);
        app.update(Action::NewUnboundConsoleNamed("scratch".into()));
        app.update(Action::ReplaceEditor("SELECT 42".into()));
        let console_id = app.active_console().id;
        let select = |app: &mut App, target: Option<&ExecutionTarget>| {
            let Some(Overlay::TargetSelector { candidates, .. }) = &app.overlay else {
                panic!("expected the target selector");
            };
            let index = candidates
                .iter()
                .position(|candidate| candidate.target() == target)
                .unwrap();
            app.update(Action::SelectTargetSelector(index))
        };
        app.update(Action::RunActiveSql);
        let generation = select(&mut app, Some(&target))
            .iter()
            .find_map(|cmd| match cmd {
                Command::Connect { generation, .. } => Some(*generation),
                _ => None,
            })
            .unwrap();
        app.update(Action::OpenTargetSelector);
        select(&mut app, next.as_ref());
        let commands = app.update(Action::ConnectionSucceeded {
            profile_id: target.profile_id,
            generation,
            server: ServerInfo {
                kind: lazydb::profile::DatabaseKind::Sqlite,
                version: "test".into(),
                database: ":memory:".into(),
                current_user: None,
            },
            mutation_capabilities: Default::default(),
        });
        assert!(
            !commands
                .iter()
                .any(|cmd| matches!(cmd, Command::RunQuery { .. } | Command::RunQueryPage { .. }))
        );
        assert_eq!(app.active_console().id, console_id);
        assert_eq!(app.active_console().execution_target, next);
        assert!(app.active_console().last_execution.is_none());
    }
}

#[test]
fn only_an_explicit_second_run_can_replace_sql_while_connecting() {
    for run_again in [false, true] {
        let profile = import_connection_url(":memory:", Some("replace"))
            .unwrap()
            .profile;
        let profile_id = profile.id;
        let mut app = App::new(vec![profile]);
        app.update(Action::NewUnboundConsoleNamed("scratch".into()));
        app.update(Action::ReplaceEditor("SELECT 1".into()));
        app.update(Action::OpenTargetSelector);
        app.update(Action::SelectTargetSelector(1));
        let commands = app.update(Action::RunActiveSql);
        let [Command::Connect { generation, .. }] = commands.as_slice() else {
            panic!("expected a connection attempt: {commands:?}");
        };
        app.update(Action::ReplaceEditor("SELECT 2".into()));
        if run_again {
            assert!(app.update(Action::RunActiveSql).is_empty());
        }
        let commands = app.update(Action::ConnectionSucceeded {
            profile_id,
            generation: *generation,
            server: ServerInfo {
                kind: lazydb::profile::DatabaseKind::Sqlite,
                version: "test".into(),
                database: ":memory:".into(),
                current_user: None,
            },
            mutation_capabilities: Default::default(),
        });
        let queries = commands
            .iter()
            .filter_map(|cmd| match cmd {
                Command::RunQueryPage { source_sql, .. } => Some(source_sql.as_str()),
                Command::RunQuery { sql, .. } => Some(sql.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(queries, if run_again { vec!["SELECT 2"] } else { vec![] });
    }
}

#[test]
fn each_failed_lazy_connection_releases_its_pending_execution() {
    let profile = import_connection_url(":memory:", Some("retry"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 42".into()));
    app.update(Action::OpenTargetSelector);
    app.update(Action::SelectTargetSelector(1));
    for _ in 0..3 {
        let commands = app.update(Action::RunActiveSql);
        let [Command::Connect { generation, .. }] = commands.as_slice() else {
            panic!("expected a fresh connection attempt: {commands:?}");
        };
        app.update(Action::ConnectionFailed {
            profile_id,
            generation: *generation,
            message: "unavailable".into(),
        });
    }
    assert!(app.active_console().last_execution.is_none());
}

#[test]
fn unbound_execution_selects_target_connects_and_resumes_once() {
    let profile = import_connection_url(":memory:", Some("run-unbound"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    let console_id = app.active_console().id;

    assert!(
        app.update(Action::RunActiveSql)
            .iter()
            .all(|command| !matches!(command, Command::Connect { .. }))
    );
    let target = lazydb::model::execution_target::ExecutionTarget::from_profile(
        app.profiles.first().unwrap(),
    );
    let target_index = match app.overlay.as_ref().unwrap() {
        Overlay::TargetSelector { candidates, .. } => candidates
            .iter()
            .position(|candidate| candidate.target() == Some(&target))
            .unwrap(),
        overlay => panic!("unexpected overlay: {overlay:?}"),
    };
    let commands = app.update(Action::SelectTargetSelector(target_index));
    let generation = commands
        .iter()
        .find_map(|command| match command {
            Command::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("selecting a target should connect");
    assert_eq!(
        app.active_console().execution_target.as_ref(),
        Some(&target)
    );

    let commands = app.update(Action::ConnectionSucceeded {
        profile_id,
        generation,
        server: ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "3.50".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    assert_eq!(app.active_console().id, console_id);
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, Command::RunQueryPage { .. }))
    );
}

#[test]
fn unbound_execution_fits_a_two_megabyte_thread_stack() {
    std::thread::Builder::new()
        .name("unbound-console-default-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(unbound_execution_selects_target_connects_and_resumes_once)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn unbound_execution_is_discarded_when_document_changes_before_selection() {
    let profile = import_connection_url(":memory:", Some("stale-run"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile]);
    app.update(Action::NewUnboundConsoleNamed("scratch".into()));
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    app.update(Action::RunActiveSql);
    app.update(Action::ReplaceEditor("SELECT 2".into()));

    let target = lazydb::model::execution_target::ExecutionTarget::from_profile(
        app.profiles.first().unwrap(),
    );
    let target_index = match app.overlay.as_ref().unwrap() {
        Overlay::TargetSelector { candidates, .. } => candidates
            .iter()
            .position(|candidate| candidate.target() == Some(&target))
            .unwrap(),
        overlay => panic!("unexpected overlay: {overlay:?}"),
    };
    let commands = app.update(Action::SelectTargetSelector(target_index));
    assert!(commands.is_empty());
    assert!(app.active_console().execution_connection.is_none());
}
