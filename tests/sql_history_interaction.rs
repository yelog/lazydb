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

fn page_and_count() -> [ExecutionHistory; 2] {
    let mut page = history_item("SELECT * FROM (SELECT 42) AS __lazydb_page LIMIT 11 OFFSET 10");
    page.source_sql = Some("SELECT 42".into());
    page.requested_at = 2;
    let mut count = history_item("SELECT COUNT(*) FROM (SELECT 42) AS __lazydb_count");
    count.operation_id = page.operation_id;
    count.source_sql = page.source_sql.clone();
    count.requested_at = 1;
    [page, count]
}

fn render_history(app: &App) -> (String, lazydb::ui::UiState) {
    render_at_width(app, 90)
}

fn render_at_width(app: &App, width: u16) -> (String, lazydb::ui::UiState) {
    use ratatui::{Terminal, backend::TestBackend};
    let mut terminal = Terminal::new(TestBackend::new(width, 28)).unwrap();
    let mut state = lazydb::ui::UiState::new();
    terminal
        .draw(|frame| lazydb::ui::render_with_state(frame, app, &mut state))
        .unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    (screen, state)
}

#[test]
fn grouped_history_copies_saves_and_opens_the_selected_execution() {
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use lazydb::{
        input::{keymap::Keymap, mouse::map_mouse},
        ui::HitTarget,
    };

    let [mut page, count] = page_and_count();
    page.status = HistoryExecutionStatus::Failed;
    let mut app = App::new(vec![]);
    app.overlay = Some(Overlay::SqlHistory(SqlHistoryState {
        selected_execution: Some(page.execution_id),
        items: vec![page.clone(), count.clone()],
        ..Default::default()
    }));
    let mut keys = Keymap::default();
    let mut press = |app: &mut App, code, modifiers| {
        let action = keys.map(KeyEvent::new(code, modifiers), app).unwrap();
        app.update(action)
    };
    let (screen, state) = render_history(&app);
    assert!(
        screen.contains("Original SQL · 2 steps · mixed outcomes"),
        "{screen}"
    );
    for width in [56, 80, 120, 160] {
        let (text, _) = render_at_width(&app, width);
        assert!(
            text.contains("Tab expand") && text.contains("Esc close"),
            "{text}"
        );
        if width >= 120 {
            assert!(text.contains("LATEST STEP"), "{text}");
        }
    }
    assert!(!screen.contains("__lazydb_count"));
    assert!(matches!(
        app.update(Action::SqlHistoryCopy).as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == "SELECT 42"
    ));

    let marker = state
        .hit_regions
        .iter()
        .find(|hit| matches!(hit.target, HitTarget::SqlHistoryGroup(0)))
        .unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: marker.area.x,
        row: marker.area.y,
        modifiers: KeyModifiers::NONE,
    };
    let expand = map_mouse(click, &state, &app).unwrap();
    assert_eq!(expand, Action::SqlHistoryToggleGroup(Some(0)));
    app.update(expand);
    let (screen, _) = render_history(&app);
    assert!(
        screen.contains("Page SQL") && screen.contains("Count SQL"),
        "{screen}"
    );
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert!(matches!(
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == page.sql && payload.description == "Page SQL"
    ));
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(render_history(&app).0.contains("SELECT COUNT(*)"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert!(matches!(app.overlay, Some(Overlay::SaveFavorite(_))));
    let (screen, _) = render_history(&app);
    assert!(
        screen.contains("Count SQL") && screen.contains("__lazydb_count"),
        "{screen}"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(
        app.update(Action::SqlHistoryCopy).as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == count.sql
    ));
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert!(!render_history(&app).0.contains("Count SQL"));
    assert!(matches!(
        app.update(Action::SqlHistoryCopy).as_slice(),
        [Command::WriteClipboard(payload)] if payload.text == "SELECT 42"
    ));
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    app.update(Action::SqlHistorySelect(2));
    assert!(matches!(
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL).as_slice(),
        [Command::PersistWorkspace { .. }]
    ));
    assert_eq!(app.active_editor_text().unwrap(), count.sql);
    assert!(app.active_console().execution_target.is_none());
}

#[test]
fn f7_and_escape_preserve_source_pane_editor_mode_and_cursor() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::{
        input::keymap::Keymap, model::workspace::Focus, persistence::sql_history::HistoryPage,
    };

    let mut app = App::new(vec![]);
    app.update(Action::NewConsole);
    app.update(Action::EditorPaste("SELECT 1;\nSELECT 2;".into()));
    let mut keys = Keymap::default();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    for focus in [Focus::Editor, Focus::Explorer, Focus::Results] {
        app.focus = focus;
        let before = (app.active_editor_mode(), app.active_editor_position());
        let open = keys.map(key(KeyCode::F(7)), &app).unwrap();
        let Some(Command::LoadSqlHistory {
            overlay_id,
            generation,
            ..
        }) = app.update(open).pop()
        else {
            panic!("F7 should open execution history")
        };
        app.update(Action::SqlHistoryLoaded {
            overlay_id,
            generation,
            page: HistoryPage {
                items: page_and_count().to_vec(),
                next_cursor: None,
            },
        });
        for code in [
            KeyCode::Tab,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Esc,
            KeyCode::Esc,
        ] {
            app.update(keys.map(key(code), &app).unwrap());
        }
        assert!(app.overlay.is_none());
        assert_eq!(app.focus, focus);
        assert_eq!(
            (app.active_editor_mode(), app.active_editor_position()),
            before
        );
        app.update(Action::EditorKey(key(KeyCode::Esc)));
    }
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
    view.items[0].database = Some("hidden".into());
    view.items[0].schema = Some("hidden".into());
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

fn click_history_shortcut(app: &App, width: u16, key: crossterm::event::KeyEvent) -> Action {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use lazydb::{input::mouse::map_mouse, ui::HitTarget};
    let (text, ui) = render_at_width(app, width);
    let hit = ui
        .hit_regions
        .iter()
        .find(|hit| matches!(&hit.target,HitTarget::Shortcut(keys) if keys.as_slice()==[key]))
        .unwrap_or_else(|| panic!("missing {key:?} at width {width}: {text}"));
    map_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.area.right() - 1,
            row: hit.area.y,
            modifiers: KeyModifiers::NONE,
        },
        &ui,
        app,
    )
    .expect("clickable history hint")
}

#[test]
fn history_scopes_the_source_tab_even_if_another_connection_is_active() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::{
        input::keymap::Keymap,
        model::{execution_target::ExecutionTarget, workspace::Focus},
        persistence::sql_history::HistoryPage,
        profile::import_connection_url,
    };
    let mut first = import_connection_url("sqlite::memory:", Some("long same name"))
        .unwrap()
        .profile;
    first.id = Uuid::from_u128(0x11223344 << 96);
    let mut second = first.clone();
    second.id = Uuid::from_u128(0x55667788 << 96);
    let target = ExecutionTarget::from_profile(&first);
    let mut app = App::new(vec![first, second.clone()]);
    app.update(Action::NewConsole);
    app.active_console_mut().execution_target = Some(target.clone());
    app.connection.profile_id = Some(second.id);
    app.focus = Focus::Editor;
    let Some(Command::LoadSqlHistory {
        overlay_id,
        generation,
        request,
    }) = app.update(Action::OpenSqlHistory).pop()
    else {
        panic!()
    };
    assert_eq!(request.profile_id, None);
    let toggle = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    let mut keys = Keymap::default();
    for width in [56, 80, 120, 160] {
        let (text, _) = render_at_width(&app, width);
        assert!(
            text.contains("Ctrl-p") && text.contains("#11223344"),
            "{text}"
        );
        assert_eq!(
            click_history_shortcut(&app, width, toggle),
            Action::SqlHistoryToggleProfile
        );
    }
    let action = keys.map(toggle, &app).unwrap();
    let Some(Command::LoadSqlHistory {
        generation: new_generation,
        request,
        ..
    }) = app.update(action).pop()
    else {
        panic!()
    };
    assert_eq!(request.profile_id, Some(target.profile_id));
    assert!(new_generation > generation);
    // A response from the global query is obsolete even if the overlay is still open.
    app.update(Action::SqlHistoryLoaded {
        overlay_id,
        generation,
        page: HistoryPage {
            items: vec![history_item("SELECT 'wrong target'")],
            next_cursor: None,
        },
    });
    let Some(Overlay::SqlHistory(view)) = &app.overlay else {
        panic!()
    };
    assert!(view.loading && view.items.is_empty());
    app.update(Action::SqlHistoryLoaded {
        overlay_id,
        generation: new_generation,
        page: HistoryPage {
            items: vec![],
            next_cursor: None,
        },
    });
    let (screen, _) = render_at_width(&app, 56);
    assert!(
        screen.contains("No matches") && screen.contains("#11223344"),
        "{screen}"
    );
    app.update(Action::SqlHistorySearchOpen);
    let (screen, _) = render_at_width(&app, 56);
    assert!(
        screen.contains("edit search") && !screen.contains("Ctrl-u"),
        "{screen}"
    );
    app.update(Action::SqlHistorySearchConfirm);
    let filter = click_history_shortcut(
        &app,
        80,
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
    );
    assert_eq!(filter, Action::SqlHistoryCycleStatus);
    app.update(filter);
    app.update(Action::SqlHistoryCycleTransaction);
    let Some(Command::LoadSqlHistory { request, .. }) = app
        .update(Action::SqlHistorySearchPaste("O'Brien_50%".into()))
        .pop()
    else {
        panic!()
    };
    assert_eq!(request.profile_id, Some(target.profile_id));
    assert!(request.status.is_some() && request.transaction_outcome.is_some());
    assert_eq!(request.search.as_deref(), Some("O'Brien_50%"));
    app.update(Action::SqlHistorySearchConfirm);
    let reset = click_history_shortcut(
        &app,
        56,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    let Some(Command::LoadSqlHistory { request, .. }) = app.update(reset).pop() else {
        panic!()
    };
    assert!(
        request.profile_id.is_none()
            && request.search.is_none()
            && request.status.is_none()
            && request.transaction_outcome.is_none()
    );
    app.update(Action::DismissOverlay);
    assert_eq!(app.focus, Focus::Editor);
    assert_eq!(app.active_console().execution_target, Some(target));
    assert_eq!(app.connection.profile_id, Some(second.id));
}

#[test]
fn history_from_explorer_uses_the_highlighted_profile_and_keeps_scope_on_page_down() {
    use lazydb::{
        model::{explorer::ExplorerNodeId, workspace::Focus},
        persistence::sql_history::{HistoryCursor, HistoryPage},
        profile::import_connection_url,
    };
    let selected = import_connection_url("mongodb://localhost/app", Some("mongo"))
        .unwrap()
        .profile;
    let id = selected.id;
    let mut app = App::new(vec![selected]);
    app.focus = Focus::Explorer;
    app.explorer.normalized.selected = Some(ExplorerNodeId::Profile(id));
    app.update(Action::OpenSqlHistory);
    let Some(Command::LoadSqlHistory {
        overlay_id,
        generation,
        request,
    }) = app.update(Action::SqlHistoryToggleProfile).pop()
    else {
        panic!()
    };
    assert_eq!(request.profile_id, Some(id));
    let mut item = history_item("find");
    item.language = HistoryLanguage::Mongo;
    item.profile_id = Some(id);
    item.database = Some("app".into());
    item.mongo_command = Some("find".into());
    let cursor = HistoryCursor {
        requested_at: item.requested_at,
        execution_id: item.execution_id,
    };
    app.update(Action::SqlHistoryLoaded {
        overlay_id,
        generation,
        page: HistoryPage {
            items: vec![item],
            next_cursor: Some(cursor.clone()),
        },
    });
    let (screen, _) = render_at_width(&app, 120);
    assert!(
        screen.contains("MongoDB") && screen.contains("[MONGO]") && !screen.contains("Ctrl-o"),
        "{screen}"
    );
    let (narrow, _) = render_at_width(&app, 56);
    assert!(
        narrow.contains("Ctrl-u reset") && narrow.contains("[MONGO]"),
        "{narrow}"
    );
    let Some(Command::LoadSqlHistory { request, .. }) =
        app.update(Action::SqlHistoryLoadNext).pop()
    else {
        panic!()
    };
    assert_eq!(request.profile_id, Some(id));
    assert_eq!(request.cursor, Some(cursor));
    app.update(Action::DismissOverlay);
    assert_eq!(app.focus, Focus::Explorer);
}

#[test]
fn disconnected_history_can_reuse_the_original_or_an_expanded_step_from_details() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    for step in [false, true] {
        let [mut page, mut count] = page_and_count();
        let id = Uuid::new_v4();
        page.profile_id = Some(id);
        count.profile_id = Some(id);
        let mut app = App::new(vec![]);
        app.overlay = Some(Overlay::SqlHistory(SqlHistoryState {
            selected_execution: Some(page.execution_id),
            items: vec![page.clone(), count.clone()],
            ..Default::default()
        }));
        // A deleted connection can still be isolated without reconnecting.
        let toggle = click_history_shortcut(
            &app,
            80,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        let Some(Command::LoadSqlHistory {
            overlay_id,
            generation,
            request,
        }) = app.update(toggle).pop()
        else {
            panic!()
        };
        assert_eq!(request.profile_id, Some(id));
        app.update(Action::SqlHistoryLoaded {
            overlay_id,
            generation,
            page: lazydb::persistence::sql_history::HistoryPage {
                items: vec![page.clone(), count.clone()],
                next_cursor: None,
            },
        });
        if step {
            app.update(Action::SqlHistoryToggleGroup(None));
            app.update(Action::SqlHistorySelect(2));
        }
        let inspect =
            click_history_shortcut(&app, 120, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.update(inspect);
        let (text, _) = render_at_width(&app, 120);
        assert!(text.contains("Missing #"), "{text}");
        let reuse = click_history_shortcut(
            &app,
            56,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert_eq!(reuse, Action::SqlHistoryOpenDraft);
        assert!(matches!(
            app.update(reuse).as_slice(),
            [Command::PersistWorkspace { .. }]
        ));
        assert!(app.active_console().execution_target.is_none());
        assert_eq!(
            app.active_editor_text().unwrap(),
            if step {
                count.sql
            } else {
                page.source_sql.unwrap()
            }
        );
    }
}
