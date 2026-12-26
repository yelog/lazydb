use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use lazydb::{
    action::{Action, Command},
    app::App,
    cli::{Cli, ConfirmationPolicy},
    db::ServerInfo,
    model::workspace::{ConnectionIdentity, Overlay},
    profile::import_connection_url,
    sql::{ExecutionDraft, ScopeKind, ScopeSource, SqlDialect, SqlRisk, TextRange},
};

fn connected_app(policy: ConfirmationPolicy) -> App {
    let profile = import_connection_url(":memory:", Some("test"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::with_confirmation_policy(vec![profile], policy);
    app.update(Action::NewConsole);
    let generation = match app
        .update(Action::RequestProfileConnect { profile_id })
        .as_slice()
    {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected connect commands: {commands:?}"),
    };
    let identity = ConnectionIdentity {
        profile_id,
        generation,
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: identity.profile_id,
        generation: identity.generation,
        server: ServerInfo {
            kind: lazydb::profile::DatabaseKind::Sqlite,
            version: "3.50".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    app.connection.target = app.active_console().execution_target.clone();
    app
}

fn oracle_connected_app(policy: ConfirmationPolicy) -> App {
    let profile = import_connection_url(
        "jdbc:oracle:thin:@localhost:1521/XEPDB1?user=test_user",
        Some("oracle-test"),
    )
    .unwrap()
    .profile;
    let profile_id = profile.id;
    let mut app = App::with_confirmation_policy(vec![profile], policy);
    app.update(Action::NewConsole);
    let generation = match app
        .update(Action::RequestProfileConnect { profile_id })
        .as_slice()
    {
        [Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected connect commands: {commands:?}"),
    };
    let identity = ConnectionIdentity {
        profile_id,
        generation,
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: identity.profile_id,
        generation: identity.generation,
        server: ServerInfo {
            kind: lazydb::profile::DatabaseKind::Oracle,
            version: "19c".into(),
            database: "XEPDB1".into(),
            current_user: Some("TEST_USER".into()),
        },
        mutation_capabilities: Default::default(),
    });
    app.connection.target = app.active_console().execution_target.clone();
    app
}

fn dispatch_editor_key(app: &mut App, keymap: &mut lazydb::input::keymap::Keymap, event: KeyEvent) {
    if let Some(action) = keymap.map(event, app) {
        app.update(action);
    }
}

#[test]
fn current_run_does_not_fall_back_to_the_whole_buffer() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1; SELECT 2;".into()));

    let commands = app.update(Action::RunActiveSql);
    assert!(
        matches!(commands.as_slice(), [Command::RunQueryPage { source_sql, page, .. }] if source_sql == "SELECT 1;" && *page == lazydb::model::pagination::PageRequest::first(lazydb::model::pagination::PageSize::default()))
    );
}

#[test]
fn oracle_editor_dispatch_keeps_source_and_uses_oracle_pagination() {
    let mut app = oracle_connected_app(ConfirmationPolicy::RiskyOnly);
    let source = "SELECT 1 FROM dual;";
    app.update(Action::ReplaceEditor(source.into()));

    let commands = app.update(Action::RunActiveSql);
    let [
        Command::RunQueryPage {
            source_sql,
            dialect,
            page,
            ..
        },
    ] = commands.as_slice()
    else {
        panic!("Oracle SELECT should dispatch through the paginated query path");
    };
    assert_eq!(source_sql, source);
    assert_eq!(*dialect, SqlDialect::Oracle);
    assert_eq!(
        *page,
        lazydb::model::pagination::PageRequest::first(
            lazydb::model::pagination::PageSize::default()
        )
    );

    let query = lazydb::sql::build_paginated_query(source_sql, *dialect, *page).unwrap();
    assert!(
        query
            .page_sql
            .contains("OFFSET 0 ROWS FETCH NEXT 501 ROWS ONLY")
    );
    assert!(query.page_sql.contains(") lazydb_page"));
    assert!(!query.page_sql.contains(" LIMIT "));
    assert!(query.count_sql.contains(") lazydb_count"));
}

#[test]
fn current_run_executes_statement_when_cursor_is_on_internal_space() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1; SELECT 2;".into()));
    for _ in 0.."SELECT".len() {
        app.update(Action::EditorKey(KeyEvent::new(
            KeyCode::Char('l'),
            KeyModifiers::NONE,
        )));
    }

    let commands = app.update(Action::RunActiveSql);
    assert!(
        matches!(commands.as_slice(), [Command::RunQueryPage { source_sql, .. }] if source_sql == "SELECT 1;")
    );
}

#[test]
fn normal_r_runs_current_statement_through_keymap() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1; SELECT 2;".into()));
    let mut keymap = lazydb::input::keymap::Keymap::default();

    let commands = {
        let event = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE);
        let action = keymap.map(event, &app).expect("R should route to editor");
        app.update(action)
    };
    assert!(
        matches!(commands.as_slice(), [Command::RunQueryPage { source_sql, .. }] if source_sql == "SELECT 1;")
    );
}

#[test]
fn visual_r_runs_exact_selection_through_keymap() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1; SELECT 2;".into()));
    let mut keymap = lazydb::input::keymap::Keymap::default();

    for event in [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('7'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE),
    ] {
        dispatch_editor_key(&mut app, &mut keymap, event);
    }

    let commands = {
        let event = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE);
        let action = keymap.map(event, &app).expect("R should route to editor");
        app.update(action)
    };
    assert!(
        matches!(
            commands.as_slice(),
        [Command::RunQueryPage { source_sql, .. }] if source_sql == "SELECT 1"
        ),
        "unexpected commands: {commands:?}"
    );
}

#[test]
fn full_run_is_explicit_and_starts_with_cancel_focused() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1; SELECT 2;".into()));

    assert!(app.update(Action::RunAllSql).is_empty());
    assert!(matches!(
        app.overlay,
        Some(Overlay::ExecutionConfirm { ref draft, focus: lazydb::model::workspace::ExecutionConfirmFocus::Cancel, .. })
            if draft.scope == ScopeKind::FullBuffer && draft.sql == "SELECT 1; SELECT 2;"
    ));
}

#[test]
fn confirmation_uses_the_immutable_sql_snapshot() {
    let mut app = connected_app(ConfirmationPolicy::Always);
    app.update(Action::ReplaceEditor(
        "UPDATE users SET name = 'raw';".into(),
    ));
    app.update(Action::RunActiveSql);

    app.update(Action::ToggleExecutionConfirmationFocus);
    let commands = app.update(Action::ConfirmExecution);
    assert!(
        matches!(commands.as_slice(), [Command::RunQuery { sql, .. }] if sql == "UPDATE users SET name = 'raw';")
    );
    assert_eq!(
        app.active_console()
            .last_execution
            .as_ref()
            .unwrap()
            .draft
            .sql,
        "UPDATE users SET name = 'raw';"
    );
}

#[test]
fn bare_begin_enters_manual_without_pool_sql() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("BEGIN;".into()));
    let commands = app.update(Action::RunActiveSql);
    assert!(matches!(commands.as_slice(), [Command::ManualBegin { .. }]));
    assert_eq!(
        app.active_console().transaction_mode,
        lazydb::model::transaction::TransactionMode::Manual
    );
    assert_eq!(
        app.active_console().transaction_state,
        lazydb::model::transaction::TransactionState::Starting
    );
}

#[test]
fn manual_select_keeps_original_sql_alongside_the_generated_page() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    let source = "SELECT 1 AS __lazydb_page;";
    app.update(Action::ReplaceEditor(source.into()));

    let commands = app.update(Action::RunActiveSql);
    assert!(matches!(
        commands.as_slice(),
        [Command::ManualExecute { sql, source_sql: Some(original), .. }]
            if original == source && sql.contains(") AS __lazydb_page LIMIT")
    ));
}

#[test]
fn savepoint_execution_uses_current_scope_instead_of_full_buffer() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor(
        "SAVEPOINT checkpoint; SELECT 99;".into(),
    ));
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;

    let commands = app.update(Action::RunActiveSql);
    assert!(matches!(
        commands.as_slice(),
        [Command::ManualExecute { sql, source_sql: None, .. }] if sql == "SAVEPOINT checkpoint;"
    ));
}

#[test]
fn cli_exposes_risky_and_always_execution_confirmation() {
    let risky =
        <Cli as clap::Parser>::try_parse_from(["lazydb", "--confirm-execution", "risky"]).unwrap();
    let always =
        <Cli as clap::Parser>::try_parse_from(["lazydb", "--confirm-execution", "always"]).unwrap();
    assert_eq!(risky.confirm_execution, Some(ConfirmationPolicy::RiskyOnly));
    assert_eq!(always.confirm_execution, Some(ConfirmationPolicy::Always));
}

#[test]
fn execution_draft_classifies_and_preserves_exact_sql() {
    let sql = "UPDATE t SET value = 'x';".to_owned();
    let draft = ExecutionDraft::new(
        uuid::Uuid::nil(),
        4,
        ConnectionIdentity {
            profile_id: uuid::Uuid::nil(),
            generation: 2,
        },
        lazydb::model::execution_target::ExecutionTarget {
            profile_id: uuid::Uuid::nil(),
            database: "db".into(),
            schema: Some("main".into()),
        },
        0,
        7,
        ScopeKind::CurrentStatement,
        ScopeSource::Contiguous(TextRange::new(0, sql.len())),
        sql.clone(),
        SqlDialect::Sqlite,
        Default::default(),
        Default::default(),
    );
    assert_eq!(draft.sql, sql);
    assert_eq!(draft.risks, vec![SqlRisk::Dml]);
    assert!(draft.requires_confirmation(false));
}

#[test]
fn execution_draft_carries_catalog_change_impact_but_not_select_impact() {
    let draft = ExecutionDraft::new(
        uuid::Uuid::nil(),
        4,
        ConnectionIdentity {
            profile_id: uuid::Uuid::nil(),
            generation: 2,
        },
        lazydb::model::execution_target::ExecutionTarget {
            profile_id: uuid::Uuid::nil(),
            database: "db".into(),
            schema: Some("main".into()),
        },
        0,
        7,
        ScopeKind::CurrentStatement,
        ScopeSource::Contiguous(TextRange::new(0, 38)),
        "ALTER TABLE users RENAME TO accounts;".into(),
        SqlDialect::Sqlite,
        Default::default(),
        Default::default(),
    );
    assert!(matches!(
        draft.catalog_change_impact,
        lazydb::sql::CatalogChangeImpact::Changed(_)
    ));

    let select = ExecutionDraft::new(
        draft.console_id,
        draft.query_generation,
        draft.connection,
        draft.target,
        draft.transaction_generation,
        draft.document_revision,
        draft.scope,
        draft.source,
        "SELECT 1;".into(),
        draft.dialect,
        draft.transaction_mode,
        draft.transaction_state,
    );
    assert!(select.catalog_change_impact.is_none());
}

#[test]
fn confirmation_defaults_to_cancel_and_enter_does_not_execute() {
    let mut app = connected_app(ConfirmationPolicy::Always);
    app.update(Action::ReplaceEditor(
        "UPDATE users SET name = 'raw';".into(),
    ));
    app.update(Action::RunActiveSql);
    let mut keymap = lazydb::input::keymap::Keymap::default();
    assert!(app.overlay.is_some());
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &app),
        Some(Action::ConfirmExecution)
    );
    assert!(app.update(Action::ConfirmExecution).is_empty());
    assert!(app.overlay.is_none());
}

#[test]
fn cancelling_confirmation_records_a_cancelled_output_entry() {
    let mut app = connected_app(ConfirmationPolicy::Always);
    app.update(Action::ReplaceEditor(
        "CREATE TABLE users (id INTEGER);".into(),
    ));
    app.update(Action::RunActiveSql);
    assert!(app.update(Action::CancelExecution).is_empty());
    assert_eq!(app.active_console().output.len(), 1);
    assert_eq!(
        app.active_console().output[0].kind,
        lazydb::model::tab::OutputKind::Cancelled
    );
    assert!(app.active_console().output[0].message.contains("not sent"));
}

#[test]
fn confirmation_focus_then_enter_dispatches_exact_snapshot() {
    let mut app = connected_app(ConfirmationPolicy::Always);
    let sql = "UPDATE users SET name = 'raw';";
    app.update(Action::ReplaceEditor(sql.into()));
    app.update(Action::RunActiveSql);
    app.update(Action::ToggleExecutionConfirmationFocus);
    let mut keymap = lazydb::input::keymap::Keymap::default();
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &app),
        Some(Action::ConfirmExecution)
    );
    let commands = app.update(Action::ConfirmExecution);
    assert!(
        matches!(commands.as_slice(), [Command::RunQuery { sql: source, .. }] if source == sql)
    );
}

#[test]
fn visual_create_table_confirmation_dispatches_selected_sql() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    let sql = "SELECT 1;\nCREATE TABLE users (id INTEGER);\nSELECT 2;";
    app.update(Action::ReplaceEditor(sql.into()));
    let mut keymap = lazydb::input::keymap::Keymap::default();

    for event in [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('V'), KeyModifiers::NONE),
    ] {
        dispatch_editor_key(&mut app, &mut keymap, event);
    }
    let run = keymap
        .map(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE), &app)
        .expect("R should route to editor");
    app.update(run);
    assert!(matches!(
        app.overlay,
        Some(Overlay::ExecutionConfirm { .. })
    ));

    app.update(Action::ToggleExecutionConfirmationFocus);
    let commands = app.update(Action::ConfirmExecution);
    assert!(matches!(
        commands.as_slice(),
        [Command::RunQuery { sql: source, .. }]
            if source.trim() == "CREATE TABLE users (id INTEGER);"
    ));
}

#[test]
fn confirmation_e_and_y_are_consumed_without_changing_state() {
    let mut app = connected_app(ConfirmationPolicy::Always);
    app.update(Action::ReplaceEditor(
        "UPDATE users SET name = 'raw';".into(),
    ));
    app.update(Action::RunActiveSql);
    let mut keymap = lazydb::input::keymap::Keymap::default();
    for key in ['e', 'y'] {
        assert_eq!(
            keymap.map(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE), &app),
            None
        );
        assert!(app.overlay.is_some());
    }
}

#[test]
fn confirmation_backtab_and_scroll_only_update_overlay_state() {
    let mut app = connected_app(ConfirmationPolicy::Always);
    app.update(Action::ReplaceEditor(
        "UPDATE users SET name = 'raw';".into(),
    ));
    app.update(Action::RunActiveSql);
    let mut keymap = lazydb::input::keymap::Keymap::default();
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &app),
        Some(Action::ToggleExecutionConfirmationFocus)
    );
    assert!(
        keymap
            .map(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), &app)
            .is_some()
    );
    assert!(
        app.update(Action::ScrollExecutionConfirmation { rows: 10 })
            .is_empty()
    );
    assert!(app.overlay.is_some());
}

#[test]
fn execution_fails_closed_when_console_target_is_missing_or_stale() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    app.active_console_mut().execution_target = None;
    assert!(app.update(Action::RunActiveSql).is_empty());
    assert!(app.active_console().execution_target.is_none());

    let profile_id = app.connection.profile_id.unwrap();
    app.active_console_mut().execution_target =
        Some(lazydb::model::execution_target::ExecutionTarget {
            profile_id,
            database: ":memory:".into(),
            schema: Some("other".into()),
        });
    assert!(app.update(Action::RunActiveSql).is_empty());
    assert_eq!(
        app.active_console()
            .execution_target
            .as_ref()
            .unwrap()
            .schema,
        Some("other".into())
    );
}

#[test]
fn target_mismatch_requests_the_console_target_before_query_dispatch() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    let profile_id = app.connection.profile_id.unwrap();
    app.profiles[0].catalog_scope.databases = lazydb::profile::CatalogSelection::All;
    app.active_console_mut().execution_target =
        Some(lazydb::model::execution_target::ExecutionTarget {
            profile_id,
            database: ":memory:".into(),
            schema: Some("other".into()),
        });
    app.update(Action::ReplaceEditor("SELECT 1".into()));

    let commands = app.update(Action::RunActiveSql);

    assert!(matches!(
        commands.as_slice(),
        [Command::Connect { target, .. }] if target.schema.as_deref() == Some("other")
    ));
    assert!(app.overlay.is_none());
    assert!(
        !app.notifications
            .history()
            .any(|notification| { notification.body.contains("SQL was not executed") })
    );

    app.update(Action::ReplaceEditor("BEGIN;".into()));
    let commands = app.update(Action::RunActiveSql);
    assert!(commands.is_empty());
    assert_eq!(
        app.active_console().transaction_state,
        lazydb::model::transaction::TransactionState::Idle
    );
}

#[test]
fn executing_an_offline_target_connects_and_resumes_the_original_sql() {
    let profile = import_connection_url(":memory:", Some("lazy-execution"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.reveal_startup_profile(None);
    app.update(Action::NewConsole);
    app.update(Action::ReplaceEditor("SELECT 1".into()));

    let commands = app.update(Action::RunActiveSql);
    let generation = match commands.as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        other => panic!("expected lazy connection request, got {other:?}"),
    };
    assert!(app.overlay.is_none());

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

    assert!(
        commands.iter().any(|command| {
            matches!(command, Command::RunQueryPage { source_sql, .. } if source_sql == "SELECT 1")
        }),
        "commands: {commands:?}"
    );
}

#[test]
fn lazy_execution_reuses_the_normal_confirmation_policy_after_connecting() {
    let profile = import_connection_url(":memory:", Some("lazy-confirm"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let mut app = App::with_confirmation_policy(vec![profile], ConfirmationPolicy::Always);
    app.reveal_startup_profile(None);
    app.update(Action::NewConsole);
    app.update(Action::ReplaceEditor("DELETE FROM users".into()));

    let generation = match app.update(Action::RunActiveSql).as_slice() {
        [Command::Connect { generation, .. }] => *generation,
        other => panic!("expected lazy connection request, got {other:?}"),
    };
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

    assert!(
        commands.iter().all(|command| {
            matches!(
                command,
                Command::LoadCatalogPage { .. } | Command::ScheduleDiagnostics(_)
            )
        }),
        "commands: {commands:?}"
    );
    assert!(matches!(
        app.overlay,
        Some(Overlay::ExecutionConfirm { .. })
    ));
}

#[test]
fn base_execution_resets_page_and_invalidates_total() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    app.active_console_mut().pagination.offset = 500;
    app.active_console_mut().pagination.total = lazydb::model::pagination::TotalRows::Exact(501);
    let commands = app.update(Action::RunActiveSql);
    assert!(
        matches!(commands.as_slice(), [Command::RunQueryPage { page, .. }] if page.offset == 0 && !page.resolve_total)
    );
    assert_eq!(app.active_console().pagination.offset, 0);
    assert_eq!(
        app.active_console().pagination.total,
        lazydb::model::pagination::TotalRows::LowerBound(0)
    );
}

#[test]
fn stale_page_response_preserves_result_and_result_view() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    let tab_id = app.active_console().id;
    let connection = app.connection.active_identity().unwrap();
    app.active_console_mut().result_view = lazydb::model::tab::ResultView::Data;
    let before = app.active_console().clone();
    app.update(Action::QueryPageFailed {
        tab_id,
        generation: app.active_console().generation.saturating_add(1),
        connection,
        message: "stale".into(),
    });
    assert_eq!(app.active_console(), &before);
}

#[test]
fn page_size_change_requests_a_new_page_without_recounting_exact_total() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    let commands = app.update(Action::RunActiveSql);
    let (tab_id, generation, connection) = match commands.as_slice() {
        [
            Command::RunQueryPage {
                tab_id,
                generation,
                connection,
                ..
            },
        ] => (*tab_id, *generation, *connection),
        other => panic!("unexpected commands: {other:?}"),
    };
    app.update(Action::QueryPageFinished {
        tab_id,
        generation,
        connection,
        outcome: lazydb::db::query::QueryOutcome {
            result_sets: Vec::new(),
            stats: lazydb::db::query::QueryStats::new(
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
                0,
            ),
        },
        pagination: lazydb::model::pagination::ResultPagination {
            page_size: lazydb::model::pagination::PageSize::FiveHundred,
            offset: 0,
            visible_rows: 500,
            has_next: false,
            total: lazydb::model::pagination::TotalRows::Exact(500),
        },
    });
    let commands = app.update(Action::SetResultPageSize(
        lazydb::model::pagination::PageSize::Ten,
    ));
    assert_eq!(
        app.active_console().pagination.page_size,
        lazydb::model::pagination::PageSize::FiveHundred
    );
    assert_eq!(app.active_console().pagination.offset, 0);
    assert!(matches!(
        commands.as_slice(),
        [Command::RunQueryPage { page, .. }] if page.size == lazydb::model::pagination::PageSize::Ten && !page.resolve_total
    ));
}

#[test]
fn failed_page_request_keeps_the_displayed_page() {
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    let commands = app.update(Action::RunActiveSql);
    let (tab_id, generation, connection) = match commands.as_slice() {
        [
            Command::RunQueryPage {
                tab_id,
                generation,
                connection,
                ..
            },
        ] => (*tab_id, *generation, *connection),
        other => panic!("unexpected commands: {other:?}"),
    };
    let first_page = lazydb::model::pagination::ResultPagination {
        page_size: lazydb::model::pagination::PageSize::Ten,
        offset: 10,
        visible_rows: 10,
        has_next: true,
        total: lazydb::model::pagination::TotalRows::LowerBound(21),
    };
    app.update(Action::QueryPageFinished {
        tab_id,
        generation,
        connection,
        outcome: lazydb::db::query::QueryOutcome {
            result_sets: Vec::new(),
            stats: lazydb::db::query::QueryStats::new(
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
                0,
            ),
        },
        pagination: first_page,
    });

    let before = app.active_console().pagination;
    app.active_console_mut().grid.selected_row = 3;
    app.active_console_mut().grid.row_offset = 2;
    let before_grid = app.active_console().grid.clone();
    let commands = app.update(Action::ResultNextPage);

    assert!(
        matches!(commands.as_slice(), [Command::RunQueryPage { page, .. }] if page.offset == 20)
    );
    assert_eq!(app.active_console().pagination, before);
    assert_eq!(app.active_console().grid, before_grid);

    app.update(Action::QueryPageFailed {
        tab_id,
        generation: app.active_console().generation,
        connection,
        message: "page failed".into(),
    });
    assert_eq!(app.active_console().pagination, before);
    assert_eq!(app.active_console().grid, before_grid);
}
