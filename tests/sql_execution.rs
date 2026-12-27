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

fn manual_result() -> App {
    use lazydb::{
        db::query::{ColumnMeta, QueryOutcome, QueryStats, ResultSet},
        db::value::CellValue,
        model::{pagination::PageSize, transaction::TransactionMode, workspace::Focus},
    };
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::SetTransactionMode(TransactionMode::Manual));
    app.active_console_mut().pagination.page_size = PageSize::Ten;
    app.update(Action::ReplaceEditor("SELECT id FROM orders".into()));
    let Some(Command::ManualExecute {
        tab_id,
        query_generation,
        transaction_generation,
        connection,
        ..
    }) = app.update(Action::RunActiveSql).pop()
    else {
        panic!("manual SELECT")
    };
    app.update(Action::ManualStarted {
        tab_id,
        query_generation,
        transaction_generation,
        connection,
    });
    app.update(Action::ManualQueryFinished {
        tab_id,
        query_generation,
        transaction_generation,
        connection,
        outcome: QueryOutcome {
            result_sets: vec![ResultSet {
                columns: vec![ColumnMeta {
                    name: "id".into(),
                    type_name: "INT".into(),
                }],
                rows: (1..=11).map(|id| vec![CellValue::Integer(id)]).collect(),
                ..ResultSet::default()
            }],
            stats: QueryStats::new(Default::default(), Default::default(), 11),
        },
    });
    app.update(Action::Focus(Focus::Results));
    app
}

#[test]
fn manual_current_value_filter_and_sort_stay_on_the_transaction_worker() {
    use lazydb::{
        config::SqlHistoryMode,
        model::{
            data_query::DataQueryCapability, pagination::ResultPagination,
            transaction::TransactionMode,
        },
    };
    let mut app = manual_result();
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste(">filter by current value".into()));
    assert!(app.update(Action::OmniConfirm).is_empty());
    assert!(app.update(Action::CycleDataColumnSort(0)).is_empty());
    let Some(Command::ManualExecutePage {
        tab_id,
        query_generation,
        transaction_generation,
        connection,
        filter: Some(filter),
        count_sql,
        page,
        history_mode,
        ..
    }) = app.update(Action::SubmitDataQuery).pop()
    else {
        panic!("must use the active transaction")
    };
    assert_eq!(history_mode, SqlHistoryMode::Off);
    assert_eq!(filter.where_clause.as_deref(), Some("\"id\" = 1"));
    assert_eq!(filter.order_by_clause.as_deref(), Some("\"id\" DESC"));
    assert!(count_sql.contains("WHERE \"id\" = 1"));
    assert!(app.update(Action::CommitTransaction).is_empty());
    assert!(app.update(Action::RollbackTransaction).is_empty());
    let mut outcome = app.active_console().outcome.clone().unwrap();
    outcome.result_sets[0].rows.truncate(1);
    app.update(Action::ManualQueryPageFinished {
        tab_id,
        query_generation,
        transaction_generation,
        connection,
        outcome,
        pagination: ResultPagination::from_page(page, 1),
    });
    let tab = app.active_console();
    assert_eq!(tab.query.submitted, filter);
    assert_eq!(tab.displayed_result_page().unwrap().1.visible_rows, 1);
    assert_eq!(tab.outcome.as_ref().unwrap().result_sets[0].rows.len(), 10);
    let Some(Command::ManualRollback {
        query_generation, ..
    }) = app.update(Action::RollbackTransaction).pop()
    else {
        panic!("rollback")
    };
    app.update(Action::ManualRolledBack {
        tab_id,
        query_generation,
        transaction_generation,
        connection,
    });
    app.update(Action::SetTransactionMode(TransactionMode::Auto));
    assert!(matches!(
        app.active_console().query.capability,
        DataQueryCapability::Unavailable(_)
    ));
    assert!(app.update(Action::SubmitDataQuery).is_empty());
    assert!(app.update(Action::SetResultPageSize(page.size)).is_empty());
}

#[test]
fn manual_filter_failure_or_cancellation_keeps_last_page_and_clears_running_state() {
    use lazydb::model::transaction::{ManualInterruption, TransactionState};
    for cancelled in [false, true] {
        let mut app = manual_result();
        app.active_console_mut().query.where_input.set("id > 1");
        let Some(Command::ManualExecutePage {
            tab_id,
            query_generation,
            transaction_generation,
            connection,
            ..
        }) = app.update(Action::SubmitDataQuery).pop()
        else {
            panic!("manual page")
        };
        if cancelled {
            assert!(app.update(Action::CancelActiveQuery).is_empty());
            assert!(
                matches!(app.update(Action::ConfirmManualCancellation).as_slice(),
                [Command::CancelManual { query_generation: current, .. }] if *current == query_generation)
            );
        }
        app.update(Action::ManualQueryPageFailed {
            tab_id,
            query_generation,
            transaction_generation,
            connection,
            interruption: cancelled.then_some(ManualInterruption::RolledBack),
            message: "failed".into(),
        });
        let tab = app.active_console();
        assert!(!tab.query_running() && tab.derived.is_none());
        assert_eq!(tab.displayed_result_page().unwrap().1.visible_rows, 10);
        assert!(tab.query.submitted.where_clause.is_none());
        if cancelled {
            assert_eq!(tab.transaction_state, TransactionState::Idle);
            assert!(app.update(Action::ResultNextPage).is_empty());
        } else {
            assert_eq!(tab.transaction_state, TransactionState::Active);
            assert!(matches!(
                app.update(Action::ResultNextPage).as_slice(),
                [Command::ManualExecutePage { filter: None, .. }]
            ));
        }
    }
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
fn base_execution_keeps_page_size_but_resets_offset_and_total() {
    use lazydb::model::pagination::{PageRequest, PageSize};
    let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    app.active_console_mut().pagination.page_size = PageSize::Ten;
    app.active_console_mut().pagination.offset = 500;
    app.active_console_mut().pagination.total = lazydb::model::pagination::TotalRows::Exact(501);
    let commands = app.update(Action::RunActiveSql);
    assert!(
        matches!(commands.as_slice(), [Command::RunQueryPage { page, .. }] if *page == PageRequest::first(PageSize::Ten))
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

fn production_console(policy: ConfirmationPolicy) -> App {
    production_console_for("postgres://db.example.test/billing", policy)
}

fn production_console_for(url: &str, policy: ConfirmationPolicy) -> App {
    let mut profile = import_connection_url(url, Some("billing-eu"))
        .unwrap()
        .profile;
    profile.environment = lazydb::profile::Environment::Production;
    profile.read_only = false;
    let profile_id = profile.id;
    let kind = profile.kind;
    let database = profile.database.clone().unwrap_or_default();
    let mut app = App::with_confirmation_policy(vec![profile], policy);
    app.update(Action::NewConsole);
    app.update(Action::RequestProfileConnect { profile_id });
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: app.connection.pending_generation.unwrap(),
        server: ServerInfo {
            kind,
            version: "test".into(),
            database,
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    app
}

fn challenge(app: &App) -> Option<&str> {
    let Some(Overlay::ExecutionConfirm { confirmation, .. }) = &app.overlay else {
        panic!("expected confirmation");
    };
    confirmation.context.word.as_deref()
}

fn confirmation_screen(app: &App) -> String {
    use ratatui::{Terminal, backend::TestBackend};
    let mut terminal = Terminal::new(TestBackend::new(56, 16)).unwrap();
    let mut state = lazydb::ui::UiState::default();
    terminal
        .draw(|frame| lazydb::ui::render_with_state(frame, app, &mut state))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .chunks(56)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn production_ordinary_reads_and_writes_keep_the_original_number_of_steps() {
    let mut app = production_console(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("SELECT 1".into()));
    assert!(matches!(
        app.update(Action::RunActiveSql).as_slice(),
        [Command::RunQueryPage { .. }]
    ));
    assert!(app.overlay.is_none());

    for (sql, all) in [
        ("SELECT 1", false),
        ("SELECT 1", true),
        ("SELECT 1; SELECT 2", true),
        ("UPDATE public.orders SET total = 1 WHERE id = 2", false),
        ("ALTER TABLE orders ADD COLUMN note text", false),
        ("SELECT * FROM public.orders FOR UPDATE", false),
    ] {
        let mut app = production_console(if sql == "SELECT 1" && !all {
            ConfirmationPolicy::Always
        } else {
            ConfirmationPolicy::RiskyOnly
        });
        app.update(Action::ReplaceEditor(sql.into()));
        assert!(
            app.update(if all {
                Action::RunAllSql
            } else {
                Action::RunActiveSql
            })
            .is_empty(),
            "{sql}"
        );
        assert_eq!(challenge(&app), None, "{sql}");
        if sql.ends_with("FOR UPDATE") {
            let screen = confirmation_screen(&app);
            assert!(screen.contains("may acquire locks"), "{screen}");
            assert!(!screen.contains("data-changing"), "{screen}");
        }
        app.update(Action::ToggleExecutionConfirmationFocus);
        assert_eq!(app.update(Action::ConfirmExecution).len(), 1, "{sql}");
    }
}

#[test]
fn production_table_replacement_and_true_numeric_filters_need_the_exact_target() {
    for (url, sql) in [
        (
            "duckdb::memory:",
            "CREATE OR REPLACE TABLE main.users AS SELECT 1",
        ),
        ("sqlite::memory:", "DELETE FROM orders WHERE 1"),
        (
            "mysql://db.example.test/billing",
            "UPDATE orders SET total = 0 WHERE id = 5 OR 1",
        ),
    ] {
        let mut app = production_console_for(url, ConfirmationPolicy::RiskyOnly);
        app.update(Action::ReplaceEditor(sql.into()));
        assert!(app.update(Action::RunActiveSql).is_empty(), "{sql}");
        let word = challenge(&app).expect("target check").to_owned();
        app.update(Action::ToggleExecutionConfirmationFocus);
        assert!(app.update(Action::ConfirmExecution).is_empty(), "{sql}");
        assert!(
            app.update(Action::PasteExecutionTargetInput(word))
                .is_empty()
        );
        assert!(matches!(
            app.update(Action::ConfirmExecution).as_slice(),
            [Command::RunQuery { sql: sent, .. }] if sent == sql
        ));
    }
}

#[test]
fn production_batch_pins_the_actual_risk_and_never_submits_on_input_or_key_repeat() {
    use crossterm::event::KeyEventKind;
    use lazydb::input::keymap::{Keymap, map_paste};
    let sql = "SELECT 1; DELETE FROM public.orders; SELECT 2;";
    let mut app = production_console(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor(sql.into()));
    assert!(app.update(Action::RunAllSql).is_empty());
    assert_eq!(challenge(&app), Some("billing"));
    let screen = confirmation_screen(&app);
    for text in [
        "PRODUCTION",
        "RW",
        "Transaction: Auto-commit",
        "#2/3",
        "public.orders",
        "DELETE missing outer WHERE",
        "Rows unknown",
        "Type billing",
        "[ > Cancel ]",
        "Execute locked",
    ] {
        assert!(screen.contains(text), "missing {text}\n{screen}");
    }
    assert!(app.update(Action::ClickExecute).is_empty());
    assert!(app.update(Action::ConfirmExecution).is_empty());
    assert!(app.overlay.is_none());
    app.update(Action::RunAllSql);
    let mut keymap = Keymap::default();
    dispatch_editor_key(
        &mut app,
        &mut keymap,
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
    );
    for c in "billingx".chars() {
        let edit = keymap
            .map(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), &app)
            .unwrap();
        assert!(app.update(edit).is_empty());
    }
    assert!(app.update(Action::ConfirmExecution).is_empty());
    assert!(app.overlay.is_some());
    dispatch_editor_key(
        &mut app,
        &mut keymap,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    for action in map_paste("billing\n".into(), &app) {
        assert!(app.update(action).is_empty());
    }
    assert!(app.update(Action::ConfirmExecution).is_empty());
    for action in map_paste("billing".into(), &app) {
        assert!(app.update(action).is_empty());
    }
    assert!(confirmation_screen(&app).contains("Execute once"));
    for code in [KeyCode::Enter, KeyCode::Tab] {
        assert_eq!(
            keymap.map(
                KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat),
                &app
            ),
            None
        );
    }
    let enter = keymap
        .map(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &app)
        .unwrap();
    assert!(
        matches!(app.update(enter).as_slice(), [Command::RunQuery { sql: sent, .. }] if sent == sql)
    );
    assert!(app.update(Action::ConfirmExecution).is_empty());
    assert!(app.update(Action::ClickExecute).is_empty());
}

#[test]
fn production_stale_review_or_permission_change_never_dispatches() {
    for change in [
        "database",
        "reconnect",
        "reconnecting",
        "disconnect",
        "bound connection",
        "read-only",
        "environment",
        "transaction",
        "sql",
        "range",
        "document",
    ] {
        let mut app = production_console(ConfirmationPolicy::RiskyOnly);
        app.update(Action::ReplaceEditor("DELETE FROM orders".into()));
        app.update(Action::RunActiveSql);
        app.update(Action::ToggleExecutionConfirmationFocus);
        app.update(Action::PasteExecutionTargetInput("billing".into()));
        match change {
            "database" => {
                app.active_console_mut()
                    .execution_target
                    .as_mut()
                    .unwrap()
                    .database = "other".into()
            }
            "reconnect" => app.connection.generation += 1,
            "disconnect" => {
                app.connection.status = lazydb::model::workspace::ConnectionStatus::Disconnected
            }
            "reconnecting" => {
                app.sessions
                    .force_reconnect(app.active_console().execution_target.clone().unwrap());
            }
            "bound connection" => {
                app.active_console_mut().execution_connection = Some(ConnectionIdentity {
                    profile_id: app.profiles[0].id,
                    generation: 1234,
                })
            }
            "read-only" => app.profiles[0].read_only = true,
            "environment" => {
                app.profiles[0].environment = lazydb::profile::Environment::Development
            }
            "transaction" => app.active_console_mut().transaction_generation += 1,
            "document" => {
                app.update(Action::ReplaceEditor("DELETE FROM other".into()));
            }
            "sql" | "range" => {
                let Some(Overlay::ExecutionConfirm { draft, .. }) = &mut app.overlay else {
                    panic!()
                };
                if change == "sql" {
                    draft.sql.push_str(" WHERE id = 2");
                } else {
                    draft.source = ScopeSource::Contiguous(TextRange::new(1, draft.sql.len()));
                }
            }
            _ => unreachable!(),
        }
        assert!(app.update(Action::ConfirmExecution).is_empty(), "{change}");
        assert!(app.overlay.is_none(), "{change}");
        assert!(app.update(Action::ConfirmExecution).is_empty());
        assert!(!app.active_console().query_running());
    }
}

#[test]
fn readonly_rejects_unsafe_or_unclassified_sql_before_confirmation() {
    for sql in [
        "DELETE FROM t",
        "DROP TABLE t",
        "CALL f()",
        "SELECT * FROM t FOR UPDATE",
        "SELECT 1; INVALID SQL",
        "BEGIN",
    ] {
        let mut app = production_console(ConfirmationPolicy::Always);
        app.profiles[0].read_only = true;
        app.update(Action::ReplaceEditor(sql.into()));
        assert!(app.update(Action::RunAllSql).is_empty(), "{sql}");
        assert!(app.overlay.is_none(), "{sql}");
        assert!(
            app.notifications
                .history()
                .any(|notification| notification.body.contains("read-only")),
            "{sql}"
        );
        assert!(app.active_console().last_execution.is_none());
    }
}

#[test]
fn unknowns_manual_transactions_and_ambiguous_names_cannot_skip_target_verification() {
    let mut app = production_console(ConfirmationPolicy::RiskyOnly);
    app.update(Action::ReplaceEditor("CALL run_action()".into()));
    app.update(Action::RunActiveSql);
    assert_eq!(challenge(&app), Some("billing"));
    let screen = confirmation_screen(&app);
    assert!(screen.contains("Impact unknown"), "{screen}");
    app.update(Action::CancelExecution);
    let mut duplicate = app.profiles[0].clone();
    duplicate.id = uuid::Uuid::from_u128(duplicate.id.as_u128() ^ 1);
    app.profiles.push(duplicate);
    let label = app
        .active_console()
        .execution_target
        .as_ref()
        .unwrap()
        .connection_label(&app.profiles);
    assert_ne!(
        label,
        lazydb::model::execution_target::ExecutionTarget::from_profile(&app.profiles[1])
            .connection_label(&app.profiles)
    );
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.update(Action::ReplaceEditor("DROP TABLE public.orders".into()));
    app.update(Action::RunActiveSql);
    assert_eq!(challenge(&app), Some(label.as_str()));
    assert!(confirmation_screen(&app).contains(&format!("Type {label}")));
    app.update(Action::ToggleExecutionConfirmationFocus);
    app.update(Action::PasteExecutionTargetInput("billing".into()));
    assert!(app.update(Action::ClickExecute).is_empty());
    app.update(Action::EditExecutionTargetInput(
        lazydb::model::text_input::TextInputEdit::Clear,
    ));
    app.update(Action::PasteExecutionTargetInput(label));
    assert!(
        matches!(app.update(Action::ClickExecute).as_slice(), [Command::ManualExecute { sql, .. }] if sql == "DROP TABLE public.orders")
    );
}

#[test]
fn explicit_cross_database_and_long_duplicate_names_pin_the_connection_identifier() {
    for (url, sql) in [
        (
            "mysql://db.example.test/billing",
            "DELETE FROM other.orders",
        ),
        (
            "postgres://db.example.test/extra_long_database_name_europe_west",
            "DELETE FROM orders",
        ),
    ] {
        let mut app = production_console_for(url, ConfirmationPolicy::RiskyOnly);
        if url.starts_with("postgres") {
            let mut duplicate = app.profiles[0].clone();
            duplicate.id = uuid::Uuid::new_v4();
            app.profiles.push(duplicate);
        }
        let label = app
            .active_console()
            .execution_target
            .as_ref()
            .unwrap()
            .connection_label(&app.profiles);
        app.update(Action::ReplaceEditor(sql.into()));
        assert!(app.update(Action::RunActiveSql).is_empty());
        assert_eq!(challenge(&app), Some(label.as_str()));
        let screen = confirmation_screen(&app);
        if url.starts_with("mysql") {
            assert!(screen.contains("other.orders"), "{screen}");
        }
        for offset in [0, 100] {
            app.update(Action::ScrollExecutionConfirmation { rows: offset });
            let screen = confirmation_screen(&app);
            assert!(screen.contains(&format!("Type {label}")), "{screen}");
            assert!(screen.contains("DELETE missing outer WHERE"), "{screen}");
            assert!(screen.contains("[ > Cancel ]"), "{screen}");
        }
    }
}

#[test]
fn driver_and_transaction_restrictions_apply_before_confirmation() {
    for (url, sql) in [
        (
            "mysql://db.example.test/billing",
            "SAVEPOINT a /*! ; DELETE FROM t */",
        ),
        (
            "postgres://db.example.test/billing",
            "BEGIN; DELETE FROM orders",
        ),
        (
            "clickhouse://db.example.test/billing",
            "SELECT 1 FORMAT JSON",
        ),
        ("clickhouse://db.example.test/billing", "BEGIN"),
        (
            "jdbc:oracle:thin:@localhost:1521/XEPDB1?user=test_user",
            "SELECT 1 FROM dual; DELETE FROM t",
        ),
    ] {
        let mut app = production_console_for(url, ConfirmationPolicy::Always);
        if sql.starts_with("SAVEPOINT") {
            app.active_console_mut().transaction_mode =
                lazydb::model::transaction::TransactionMode::Manual;
            app.active_console_mut().transaction_state =
                lazydb::model::transaction::TransactionState::Active;
        }
        app.update(Action::ReplaceEditor(sql.into()));
        assert!(app.update(Action::RunAllSql).is_empty(), "{sql}");
        assert!(app.overlay.is_none(), "{sql}");
        assert!(app.active_console().last_execution.is_none());
    }
}

#[test]
fn ordinary_confirmation_survives_in_development_and_manual_ddl_keeps_the_commit_warning() {
    let mut app = production_console_for(
        "mysql://db.example.test/billing",
        ConfirmationPolicy::RiskyOnly,
    );
    app.profiles[0].environment = lazydb::profile::Environment::Staging;
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.update(Action::ReplaceEditor(
        "ALTER TABLE orders DROP COLUMN notes".into(),
    ));
    app.update(Action::RunActiveSql);
    assert_eq!(challenge(&app), None);
    let screen = confirmation_screen(&app);
    assert!(
        screen.contains("DROP COLUMN") && screen.contains("implicitly commit"),
        "{screen}"
    );
    app.update(Action::ToggleExecutionConfirmationFocus);
    assert!(matches!(
        app.update(Action::ConfirmExecution).as_slice(),
        [Command::ManualExecute { .. }]
    ));
}

#[test]
fn temporary_execution_and_page_requests_keep_their_original_history_mode() {
    use lazydb::{
        config::SqlHistoryMode,
        model::{pagination::PageSize, transaction::TransactionMode, workspace::QueryStatus},
    };
    for (temporary, expected) in [
        (true, SqlHistoryMode::Off),
        (false, SqlHistoryMode::Metadata),
    ] {
        let mut app = connected_app(ConfirmationPolicy::RiskyOnly);
        let target = app.active_console().execution_target.clone();
        if temporary {
            app.update(Action::NewTemporaryConsole);
            assert!(app.active_console().execution_target.is_none());
            app.active_console_mut().execution_target = target.clone();
        }
        app.sql_history.mode = SqlHistoryMode::Metadata;
        app.update(Action::ReplaceEditor("SELECT 100".into()));
        assert!(
            matches!(app.update(Action::RunActiveSql).as_slice(), [Command::RunQueryPage { history_mode, .. }] if *history_mode == expected)
        );
        app.sql_history.mode = SqlHistoryMode::Full;
        app.active_console_mut().query_status = QueryStatus::Idle;
        app.active_console_mut()
            .last_execution
            .as_mut()
            .unwrap()
            .result = lazydb::model::tab::ExecutionResult::Succeeded;
        assert!(
            matches!(app.update(Action::SetResultPageSize(PageSize::Ten)).as_slice(), [Command::RunQueryPage { history_mode, .. }] if *history_mode == expected)
        );
        app.active_console_mut().query_status = QueryStatus::Idle;
        app.active_console_mut().transaction_mode = TransactionMode::Manual;
        app.sql_history.mode = SqlHistoryMode::Off;
        assert!(matches!(
            app.update(Action::RunActiveSql).as_slice(),
            [Command::ManualExecute {
                history_mode: SqlHistoryMode::Off,
                ..
            }]
        ));
    }
}
