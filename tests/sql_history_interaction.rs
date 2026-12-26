use lazydb::{
    action::{Action, Command},
    app::App,
    clipboard::ClipboardPayload,
    model::{sql_history::*, sql_history_view::SqlHistoryState, workspace::Overlay},
};
use uuid::Uuid;

fn history_item(sql: &str) -> ExecutionHistory {
    ExecutionHistory {
        execution_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        transaction_id: None,
        sql: sql.into(),
        source_sql: None,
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

#[tokio::test]
async fn paginated_history_lists_searches_and_copies_the_source_but_shows_executed_details() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use lazydb::{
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
    for sql in [query.page_sql, query.count_sql] {
        let mut item = history_item(&sql);
        item.source_sql = Some(source.to_owned());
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
            [Command::WriteClipboard(ClipboardPayload { text, .. })] if text == source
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
        assert!(
            screen.contains("SELECT * FROM (") || screen.contains("SELECT COUNT(*) FROM ("),
            "{screen}"
        );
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

    let commands = app.update(Action::OpenSqlHistory);

    assert_eq!(app.tabs.len(), tab_count);
    assert!(matches!(app.overlay, Some(Overlay::SqlHistory(_))));
    assert!(matches!(
        commands.as_slice(),
        [Command::LoadSqlHistory { overlay_id, .. }]
            if *overlay_id != Uuid::nil()
    ));
}

#[test]
fn dismissing_history_closes_only_the_history_overlay() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenSqlHistory);

    assert!(app.update(Action::DismissOverlay).is_empty());
    assert_eq!(app.overlay, None);
}
