use lazydb::{
    action::{Action, Command},
    app::App,
    clipboard::ClipboardPayload,
    model::{sql_history::*, sql_history_view::SqlHistoryState, workspace::Overlay},
};
use uuid::Uuid;

fn history_item(sql: &str) -> ExecutionHistory {
    ExecutionHistory {
        metadata_only: false,
        execution_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        transaction_id: None,
        sql: sql.into(),
        source_sql: None,
        error_category: None,
        status: HistoryExecutionStatus::Succeeded,
        certainty: HistoryResultCertainty::Confirmed,
        transaction_outcome: HistoryTransactionOutcome::AutoCommitted,
        affected_rows: Some(2),
        returned_rows: None,
        requested_at: 0,
        elapsed_millis: Some(4),
        profile_id: None,
        database: None,
        schema: None,
        language: HistoryLanguage::Sql,
        mongo_command: None,
    }
}

fn app_with_history(sql: &str) -> App {
    let mut app = App::new(Vec::new());
    let item = history_item(sql);
    app.overlay = Some(Overlay::SqlHistory(SqlHistoryState {
        selected_execution: Some(item.execution_id),
        items: vec![item],
        ..Default::default()
    }));
    app
}

#[test]
fn history_copy_action_uses_complete_sql_not_a_preview() {
    let sql = "SELECT * FROM users\nWHERE display_name = '中文'";
    let mut app = app_with_history(sql);

    let commands = app.update(Action::SqlHistoryCopy);

    assert!(matches!(
        commands.as_slice(),
        [Command::WriteClipboard(ClipboardPayload { text, .. })] if text == sql
    ));
}

#[test]
fn history_new_draft_is_local_and_keeps_both_the_original_editor_and_statement() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::input::keymap::Keymap;
    use lazydb::model::{execution_target::ExecutionTarget, transaction::TransactionState};

    let profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("db"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.update(Action::NewConsole);
    let original = app.active_console().id;
    app.active_console_mut().execution_target = Some(ExecutionTarget::from_profile(&profile));
    app.update(Action::EditorPaste("SELECT 'unfinished'".into()));
    let before = app.editor_text(original).unwrap();
    assert!(before.contains("unfinished"));
    let count = app.tabs.len();
    let source = "DELETE FROM users\nWHERE name LIKE '中文%';";
    let mut item = history_item("SELECT count(*) FROM (SELECT 1)");
    item.source_sql = Some(source.into());
    item.profile_id = Some(profile.id);
    app.overlay = Some(Overlay::SqlHistory(SqlHistoryState {
        selected_execution: Some(item.execution_id),
        items: vec![item],
        ..Default::default()
    }));
    let mut keymap = Keymap::default();
    assert_eq!(
        keymap.map(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &app),
        Some(Action::SqlHistorySearchInsert('o'))
    );
    let open = keymap
        .map(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &app,
        )
        .unwrap();
    assert!(matches!(
        app.update(open).as_slice(),
        [Command::PersistWorkspace { .. }]
    ));
    assert_eq!(app.tabs.len(), count + 1);
    assert!(app.overlay.is_none());
    assert_ne!(app.active_console().id, original);
    assert_eq!(app.active_console().execution_target, None);
    assert_eq!(
        app.active_console().transaction_state,
        TransactionState::Idle
    );
    assert_eq!(app.active_editor_text().unwrap(), source);
    assert_eq!(app.editor_text(original).unwrap(), before);
}

#[test]
fn history_rejects_non_sql_drafts_and_keeps_mongo_payloads_out_of_the_clipboard() {
    for language in [HistoryLanguage::Mongo, HistoryLanguage::Rest] {
        let mut app = app_with_history("private payload");
        let count = app.tabs.len();
        let Some(Overlay::SqlHistory(view)) = &mut app.overlay else {
            unreachable!()
        };
        view.items[0].language = language;
        view.items[0].mongo_command = Some("find".into());
        view.items[0].database = Some("sample".into());
        assert!(app.update(Action::SqlHistoryOpenDraft).is_empty());
        assert_eq!(app.tabs.len(), count);
        assert!(matches!(app.overlay, Some(Overlay::SqlHistory(_))));
        if language == HistoryLanguage::Mongo {
            assert!(matches!(app.update(Action::SqlHistoryCopy).as_slice(),
                [Command::WriteClipboard(payload)] if payload.text == "sample · find"));
        }
    }
}

#[test]
fn narrow_history_keeps_the_selected_sql_visible_when_returning_from_details() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::input::keymap::Keymap;
    let mut app = app_with_history("SELECT 0");
    let Some(Overlay::SqlHistory(view)) = &mut app.overlay else {
        unreachable!()
    };
    view.items
        .extend((1..24).map(|n| history_item(&format!("SELECT {n}"))));
    let mut selected = history_item("SELECT count(*) FROM t");
    selected.source_sql = Some("SELECT 'source'".into());
    selected.status = HistoryExecutionStatus::Cancelled;
    view.items.push(selected);
    app.update(Action::SqlHistoryMove(-1));
    let mut keys = Keymap::default();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(56, 16)).unwrap();
    for (key, expected) in [
        (None, "> Original SQL · stopped"),
        (Some(KeyCode::Enter), "SELECT count(*)"),
        (Some(KeyCode::Esc), "SELECT 'source'"),
    ] {
        if let Some(code) = key {
            app.update(
                keys.map(KeyEvent::new(code, KeyModifiers::NONE), &app)
                    .unwrap(),
            );
        }
        terminal
            .draw(|frame| lazydb::ui::render(frame, &app))
            .unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains(expected), "{screen}");
    }
}

#[tokio::test]
async fn literal_multiline_search_preserves_the_archived_wrapper_and_selection_after_copy_failure()
{
    use lazydb::persistence::sql_history::HistoryStore;
    let dir = tempfile::tempdir().unwrap();
    let store = HistoryStore::open(dir.path().join("history.sqlite3"))
        .await
        .unwrap();
    let term = "中文%_\\\nvalue";
    let wrapper = format!("SELECT * FROM (SELECT '{term}') AS __lazydb_page LIMIT 11 OFFSET 0");
    let mut archived = history_item(&wrapper);
    archived.certainty = HistoryResultCertainty::Unknown;
    archived.status = HistoryExecutionStatus::Cancelled;
    archived.transaction_outcome = HistoryTransactionOutcome::Pending;
    let mut modern = history_item("SELECT COUNT(*) FROM items");
    modern.source_sql = Some(format!("SELECT '{term}'"));
    modern.requested_at = 1;
    let mut unrelated = history_item(&wrapper);
    unrelated.source_sql = Some("SELECT 1".into());
    for item in [archived.clone(), modern, unrelated] {
        store.insert(item).await.unwrap();
    }
    let mut app = App::new(Vec::new());
    app.update(Action::OpenSqlHistory);
    let Some(Command::LoadSqlHistory {
        overlay_id,
        generation,
        request,
    }) = app.update(Action::SqlHistorySearchPaste(term.into())).pop()
    else {
        panic!("expected a literal history search")
    };
    assert_eq!(request.search.as_deref(), Some(term));
    let page = store.page(request).await.unwrap();
    assert_eq!(page.items.len(), 2);
    app.update(Action::SqlHistoryLoaded {
        overlay_id,
        generation,
        page,
    });
    app.update(Action::SqlHistorySearchConfirm);
    app.update(Action::SqlHistoryMove(1));
    let Some(Command::WriteClipboard(payload)) = app.update(Action::SqlHistoryCopy).pop() else {
        panic!("expected an archived statement")
    };
    assert_eq!(payload.text, wrapper);
    assert_eq!(payload.description, "Archived SQL");
    app.update(Action::ClipboardWriteFailed {
        message: "disabled".into(),
    });
    app.update(Action::SqlHistoryOpenDetail);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(154, 32)).unwrap();
    terminal
        .draw(|frame| lazydb::ui::render(frame, &app))
        .unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(
        screen.contains("Archived SQL") && screen.contains("Original SQL"),
        "{screen}"
    );
    assert!(
        screen.contains("outcome unknown") && screen.contains("pending"),
        "{screen}"
    );
    app.update(Action::SqlHistoryBackToBrowse);
    let Some(Overlay::SqlHistory(view)) = &app.overlay else {
        unreachable!()
    };
    assert_eq!(view.search.value(), term);
    assert_eq!(view.selected_execution, Some(archived.execution_id));
    app.update(Action::ClipboardWritten {
        description: payload.description,
    });
    assert!(
        app.notifications
            .history()
            .any(|note| note.body.contains("Copied Archived SQL"))
    );
    app.update(Action::SqlHistoryOpenDraft);
    assert_eq!(app.active_editor_text().unwrap(), wrapper);
}

#[tokio::test]
async fn paginated_history_lists_searches_and_copies_the_source_but_shows_executed_details() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::{
        db::ErrorCategory,
        input::keymap::Keymap,
        model::pagination::{PageRequest, PageSize},
        persistence::sql_history::HistoryStore,
        sql::{SqlDialect, build_paginated_query},
    };
    use ratatui::{Terminal, backend::TestBackend};

    let source = "SELECT '中文' AS value\nLIMIT 3;";
    let query = build_paginated_query(
        source,
        SqlDialect::Sqlite,
        PageRequest::first(PageSize::Ten),
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    for (sql, category) in [
        (query.page_sql, ErrorCategory::Permission),
        (query.count_sql, ErrorCategory::Network),
    ] {
        let mut item = history_item(&sql);
        item.source_sql = Some(source.to_owned());
        item.status = HistoryExecutionStatus::Failed;
        item.error_category = Some(category);
        store.insert(item).await.unwrap();
    }

    let mut app = App::new(Vec::new());
    let mut keys = Keymap::default();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let open = keys.map(key(KeyCode::F(7)), &app).unwrap();
    let Some(Command::LoadSqlHistory {
        overlay_id,
        generation,
        mut request,
    }) = app.update(open).pop()
    else {
        panic!("F7 should request SQL history")
    };
    request.search = Some("LIMIT 3;".into());
    let page = store.page(request).await.unwrap();
    assert_eq!(page.items.len(), 2);
    app.update(Action::SqlHistoryLoaded {
        overlay_id,
        generation,
        page,
    });

    for index in 0..2 {
        app.update(Action::SqlHistorySelect(index));
        let copy = keys.map(key(KeyCode::Char('y')), &app).unwrap();
        assert!(matches!(
            app.update(copy).as_slice(),
            [Command::WriteClipboard(ClipboardPayload { text, description, .. })]
                if text == source && description == "Original SQL"
        ));
        let inspect = keys.map(key(KeyCode::Enter), &app).unwrap();
        app.update(inspect);
        let mut terminal = Terminal::new(TestBackend::new(154, 36)).unwrap();
        terminal.draw(|f| lazydb::ui::render(f, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("LIMIT 3;"), "{screen}");
        assert!(screen.contains("EXECUTED SQL"), "{screen}");
        if screen.contains("SELECT COUNT(*) FROM (") {
            assert!(screen.contains("failed · network"), "{screen}");
        } else {
            assert!(screen.contains("SELECT * FROM ("), "{screen}");
            assert!(screen.contains("failed · permission"), "{screen}");
        }
        app.update(Action::SqlHistoryBackToBrowse);
    }
}

#[test]
fn history_detail_action_opens_existing_complete_text_detail() {
    let sql = "SELECT * FROM users\nWHERE id = 1";
    let mut app = app_with_history(sql);

    app.update(Action::SqlHistoryOpenDetail);

    let Overlay::SqlHistory(view) = app.overlay.unwrap() else {
        panic!("expected SQL history overlay");
    };
    assert_eq!(
        view.mode,
        lazydb::model::sql_history_view::SqlHistoryMode::Sql
    );
    assert_ne!(view.editor_session_id, Uuid::nil());
}

#[test]
fn opening_history_uses_an_overlay_without_creating_a_workspace_tab() {
    let mut app = App::new(Vec::new());
    let tab_count = app.tabs.len();
    let id = app.notifications.push(
        lazydb::model::notification::NotificationLevel::Warning,
        "History",
        "History unavailable",
        std::time::Instant::now(),
    );

    let commands = app.update(Action::OpenSqlHistory);
    assert!(app.notifications.live().is_empty());
    assert!(app.notifications.get(id).is_some());

    assert_eq!(app.tabs.len(), tab_count);
    assert!(matches!(app.overlay, Some(Overlay::SqlHistory(_))));
    assert!(matches!(
        commands.as_slice(),
        [Command::LoadSqlHistory { overlay_id, .. }]
            if *overlay_id != Uuid::nil()
    ));
}

#[test]
fn next_page_error_blocks_actions_on_the_hidden_selection() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = app_with_history("SELECT 1");
    let Some(Overlay::SqlHistory(view)) = app.overlay.as_mut() else {
        panic!()
    };
    view.error = Some("unavailable".into());
    let mut keys = lazydb::input::keymap::Keymap::default();
    let draft_id = app.active_console().id;
    for (key, mods, action) in [
        (
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
            Action::SqlHistoryOpenDraft,
        ),
        (
            KeyCode::Char('y'),
            KeyModifiers::NONE,
            Action::SqlHistoryCopy,
        ),
        (
            KeyCode::Enter,
            KeyModifiers::NONE,
            Action::SqlHistoryOpenDetail,
        ),
    ] {
        assert!(keys.map(KeyEvent::new(key, mods), &app).is_none());
        assert!(app.update(action).is_empty());
    }
    assert_eq!(app.active_console().id, draft_id);
    assert_eq!(
        keys.map(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &app),
        Some(Action::SqlHistoryRefresh)
    );
    assert_eq!(
        keys.map(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &app),
        Some(Action::DismissOverlay)
    );
}

#[test]
fn dismissing_history_closes_only_the_history_overlay() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenSqlHistory);

    assert!(app.update(Action::DismissOverlay).is_empty());
    assert_eq!(app.overlay, None);
}

#[test]
fn metadata_rows_disable_copy_draft_and_favorites_even_with_a_stale_payload() {
    let mut app = app_with_history("SELECT 'hidden'");
    let Some(Overlay::SqlHistory(view)) = &mut app.overlay else {
        panic!()
    };
    view.items[0].metadata_only = true;
    view.items[0].source_sql = Some("hidden".into());
    let count = app.tabs.len();
    for action in [
        Action::SqlHistoryCopy,
        Action::SqlHistoryOpenDraft,
        Action::Favorite(lazydb::model::favorites::FavoriteAction::OpenSave),
    ] {
        assert!(app.update(action).is_empty());
        assert_eq!(app.tabs.len(), count);
        assert!(matches!(app.overlay, Some(Overlay::SqlHistory(_))));
    }
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 22)).unwrap();
    terminal
        .draw(|frame| lazydb::ui::render(frame, &app))
        .unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("Metadata only"), "{screen}");
    assert!(!screen.contains("hidden"));
}

#[test]
fn history_mode_and_retention_config_are_strict_and_independent_of_drafts() {
    use lazydb::config::{AppConfig, SqlHistoryMode};
    assert_eq!(AppConfig::default().history.sql.mode, SqlHistoryMode::Full);
    assert_eq!(AppConfig::default().history.sql.retention_days, None);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.toml");
    let load = |contents| {
        std::fs::write(&path, contents).unwrap();
        AppConfig::load(path.clone())
    };
    let settings = load("[history.sql]\nmode = 'metadata'\nretention_days = 30").unwrap();
    assert_eq!(settings.history.sql.mode, SqlHistoryMode::Metadata);
    assert_eq!(settings.history.sql.retention_days.unwrap().get(), 30);
    assert!(load("[history.sql]\nmode = 'unknown'").is_err());
    assert!(load("[history.sql]\nretention_days = 0").is_err());
}

#[tokio::test]
async fn history_cleanup_keeps_its_overlay_and_refreshes_after_a_failed_batch() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::{input::keymap::Keymap, persistence::sql_history::HistoryStore};
    let temp = tempfile::tempdir().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let mut app = app_with_history("SELECT 1");
    let mut keys = Keymap::default();
    let preview = keys
        .map(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &app,
        )
        .unwrap();
    let Some(Command::CleanupSqlHistory {
        overlay_id,
        request,
    }) = app.update(preview).pop()
    else {
        panic!("expected a cleanup preview")
    };
    let check_shortcuts = |keys: &mut Keymap, app: &App| {
        for key in [KeyCode::F(2), KeyCode::F(6)] {
            assert_eq!(keys.map(KeyEvent::new(key, KeyModifiers::NONE), app), None);
        }
    };
    check_shortcuts(&mut keys, &app);
    app.update(Action::HistoryCleanupComplete {
        overlay_id,
        result: Ok(store.cleanup(request).await.unwrap()),
    });
    check_shortcuts(&mut keys, &app);
    let confirm = keys
        .map(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &app)
        .unwrap();
    assert!(matches!(
        app.update(confirm).as_slice(),
        [Command::CleanupSqlHistory { .. }]
    ));
    check_shortcuts(&mut keys, &app);
    let commands = app.update(Action::HistoryCleanupComplete {
        overlay_id,
        result: Err("Cleanup incomplete".into()),
    });
    assert!(matches!(
        commands.as_slice(),
        [Command::LoadSqlHistory { overlay_id: id, .. }] if Some(*id) == overlay_id
    ));
    assert!(app.update(Action::SqlHistoryCopy).is_empty());
    assert_eq!(
        keys.map(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &app),
        Some(Action::DismissOverlay)
    );
}

#[test]
fn startup_cleanup_invalidates_history_opened_before_its_acknowledgement() {
    use lazydb::{
        model::sql_history_view::SqlHistoryMode, persistence::sql_history::CleanupResult,
    };
    for result in [
        Ok(CleanupResult::Removed(1)),
        Err("Cleanup incomplete".into()),
    ] {
        let mut app = app_with_history("SELECT 1");
        app.update(Action::SqlHistoryOpenDetail);
        let commands = app.update(Action::HistoryCleanupComplete {
            overlay_id: None,
            result,
        });
        assert!(matches!(
            commands.as_slice(),
            [Command::LoadSqlHistory { .. }]
        ));
        let Some(Overlay::SqlHistory(view)) = &app.overlay else {
            panic!("expected history to stay open")
        };
        assert_eq!(view.mode, SqlHistoryMode::Browse);
        assert!(view.items.is_empty() && view.loading);
        assert!(app.editor_text(view.editor_session_id).is_err());
        assert!(app.update(Action::SqlHistoryOpenDraft).is_empty());
    }
}
