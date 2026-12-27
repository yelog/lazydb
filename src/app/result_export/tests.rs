use super::*;
use crate::{
    app::tests::connected_query_app,
    db::{
        query::{ColumnMeta, QueryOutcome, QueryStats},
        value::CellValue,
    },
    input::keymap::Keymap,
    model::relation::OwnedSnapshot,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::Duration;

fn batch() -> App {
    let (mut app, tab_id, generation) = connected_query_app("SELECT id FROM orders");
    let connection = app.connection.active_identity().unwrap();
    let sets = ["orders", "customers", "empty"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| ResultSet {
            columns: vec![ColumnMeta {
                name: name.into(),
                type_name: "INT".into(),
            }],
            rows: if i == 2 {
                vec![]
            } else {
                (1..=3)
                    .map(|v| vec![CellValue::Integer(v + 10 * i as i64)])
                    .collect()
            },
            affected_rows: 0,
        })
        .chain([ResultSet {
            affected_rows: 5,
            ..Default::default()
        }])
        .collect();
    app.update(Action::QueryFinished {
        tab_id,
        generation,
        connection,
        outcome: QueryOutcome {
            result_sets: sets,
            stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 6),
        },
    });
    app.focus = Focus::Results;
    app
}
fn press(app: &mut App, keys: &mut Keymap, code: KeyCode) -> Vec<Command> {
    keys.map(KeyEvent::new(code, KeyModifiers::NONE), app)
        .map_or_else(Vec::new, |action| app.update(action))
}

fn form(app: &App) -> &Form {
    let Some(Overlay::ResultExport(f)) = &app.overlay else {
        panic!("No export dialog")
    };
    f
}

#[test]
fn visual_selection_is_per_result_and_commands_never_requery() {
    let mut app = batch();
    let mut keys = Keymap::default();
    for ch in ['j', 'V', 'k'] {
        assert!(press(&mut app, &mut keys, KeyCode::Char(ch)).is_empty())
    }
    assert_eq!(app.selected_export_rows(), Some((0, 1)));
    let commands = press(&mut app, &mut keys, KeyCode::Char('Y'));
    assert!(
        matches!(&commands[..],[Command::WriteClipboard(p)] if p.text=="1\n2"),
        "{commands:?}"
    );
    assert!(press(&mut app, &mut keys, KeyCode::Char('n')).is_empty());
    assert_eq!(app.selected_export_rows(), None);
    for ch in ['V', 'j', 'j'] {
        press(&mut app, &mut keys, KeyCode::Char(ch));
    }
    assert_eq!(app.selected_export_rows(), Some((0, 2)));
    press(&mut app, &mut keys, KeyCode::Char(' '));
    let commands = press(&mut app, &mut keys, KeyCode::Char('Y'));
    assert!(
        matches!(&commands[..],[Command::WriteClipboard(p)] if p.text=="customers\n11\n12\n13"),
        "{commands:?}"
    );
    assert!(press(&mut app, &mut keys, KeyCode::Char('N')).is_empty());
    assert_eq!(app.selected_export_rows(), Some((0, 1)));
    assert!(press(&mut app, &mut keys, KeyCode::F(2)).is_empty());
    assert!(
        app.update(Action::OmniPaste(">export results".into()))
            .is_empty()
    );
    assert!(app.update(Action::OmniConfirm).is_empty());
    assert_eq!(form(&app).scope, Scope::Selection);
    assert!(form(&app).identity.replay.is_err());
    assert_eq!(form(&app).preview, "orders\n1\n2");
    assert!(press(&mut app, &mut keys, KeyCode::Enter).is_empty());
    assert!(app.overlay.is_none());
    press(&mut app, &mut keys, KeyCode::Esc);
    assert!(app.selected_export_rows().is_none());
    app.update(Action::MoveResultSet(2));
    let empty = app.export_form(true).unwrap();
    app.update(Action::RelationVisualLine);
    assert_eq!(app.selected_export_rows(), None);
    assert_eq!(empty.preview, "empty");
    assert!(empty.summary.contains("0 rows"));
    app.update(Action::MoveResultSet(1));
    assert!(app.export_form(true).is_err());
}

#[test]
fn restoring_the_cached_base_result_never_reuses_a_filtered_selection() {
    let mut app = batch();
    let t = app.active_console_mut();
    t.outcome.as_mut().unwrap().result_sets.truncate(1);
    t.derived = Some(DerivedResultState {
        short_page_offsets: Default::default(),
        source: t.last_execution.clone().unwrap(),
        query: DataQueryOptions {
            where_clause: Some("id > 0".into()),
            ..Default::default()
        },
        generation: 8,
        outcome: t.outcome.clone(),
        error: None,
        running: false,
        pagination: t.pagination,
    });
    app.update(Action::RelationVisualLine);
    let filtered = app.export_form(false).unwrap();
    assert!(filtered.detail.contains("WHERE id > 0"));
    assert_eq!(filtered.scope, Scope::Selection);
    app.restore_cached_result();
    assert!(app.selected_export_rows().is_none());
    assert!(app.prepare_export(&filtered).is_err());
    let base = app.export_form(false).unwrap();
    assert!(!base.detail.contains("WHERE id > 0"));
    assert_eq!(base.scope, Scope::Row);
}

fn order_ids(ids: impl IntoIterator<Item = i64>) -> QueryOutcome {
    QueryOutcome::from_result_set(
        ResultSet {
            columns: vec![ColumnMeta {
                name: "id".into(),
                type_name: "INT".into(),
            }],
            rows: ids
                .into_iter()
                .map(|id| vec![CellValue::Integer(id)])
                .collect(),
            affected_rows: 0,
        },
        Duration::ZERO,
        Duration::ZERO,
    )
}

fn filtered_orders() -> App {
    let (mut app, tab_id, generation) = connected_query_app("SELECT id FROM orders");
    let connection = app.connection.active_identity().unwrap();
    let page = PageRequest::first(PageSize::FiveHundred);
    app.update(Action::QueryPageFinished {
        tab_id,
        generation,
        connection,
        outcome: order_ids(1..=156),
        pagination: ResultPagination::from_page(page, 156),
    });
    app.focus = Focus::Results;
    app.active_console_mut().query.where_input.set("id % 3 = 0");
    app.active_console_mut().query.order_by_input.set("id DESC");
    let [
        Command::RunDerivedQueryPage {
            derived_generation,
            target,
            ..
        },
    ] = &app.update(Action::SubmitDataQuery)[..]
    else {
        panic!("expected filtered query");
    };
    app.update(Action::DerivedQueryPageFinished {
        tab_id,
        source_generation: generation,
        derived_generation: *derived_generation,
        connection,
        target: target.clone(),
        outcome: order_ids((1..=52).rev().map(|n| n * 3)),
        pagination: ResultPagination::from_page(page, 52),
    });
    app
}

fn result_screen(app: &App) -> String {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
    term.draw(|f| crate::ui::render(f, app)).unwrap();
    term.backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect()
}

#[test]
fn editing_sql_after_filtering_keeps_the_export_bound_to_the_executed_sql() {
    let mut app = filtered_orders();
    let before = app.export_form(true).unwrap();
    app.update(Action::ReplaceEditor("SELECT id FROM customers".into()));
    assert!(result_screen(&app).contains("Editor changed"));
    let export = app.export_form(true).unwrap();
    assert!(export.detail.contains("Editor changed"));
    assert!(
        export
            .detail
            .contains("SELECT id FROM orders\nWHERE id % 3 = 0")
    );
    assert!(!export.detail.contains("customers"));
    assert_eq!(export.preview, before.preview);
}

#[test]
fn current_value_sql_refuses_ambiguous_columns_without_touching_the_draft() {
    let (mut app, tab_id, generation) = connected_query_app("SELECT id, id FROM orders");
    let mut outcome = order_ids([1]);
    let result = &mut outcome.result_sets[0];
    result.columns.push(result.columns[0].clone());
    result.rows[0].push(CellValue::Integer(1));
    app.update(Action::QueryFinished {
        tab_id,
        generation,
        connection: app.connection.active_identity().unwrap(),
        outcome,
    });
    app.focus = Focus::Results;
    app.active_console_mut().query.where_input.set("id > 0");
    let before = app.active_console().query.clone();
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste("> filter by cell".into()));
    assert!(app.update(Action::OmniConfirm).is_empty());
    assert_eq!(app.active_console().query, before);
    let warning = app.notifications.history().next().unwrap();
    assert!(warning.body.contains("unique column alias"));
}

#[test]
fn current_value_sql_drafts_keep_the_displayed_page_and_export_unchanged() {
    let mut app = filtered_orders();
    let mut keys = Keymap::default();
    app.active_console_mut().grid.selected_row = 2;
    let before = app.export_form(true).unwrap();
    for submit in [false, true] {
        press(&mut app, &mut keys, KeyCode::F(2));
        app.update(Action::OmniPaste("> filter by current value".into()));
        assert!(press(&mut app, &mut keys, KeyCode::Enter).is_empty());
        assert!(app.omni.is_none());
        let query = &app.active_console().query;
        assert_eq!(query.focus, Some(DataQueryInput::Where));
        assert_eq!(query.where_input.value(), "(id % 3 = 0) AND \"id\" = 150");
        assert!(query.completion.is_none());
        assert!(app.update(Action::CycleDataColumnSort(0)).is_empty());
        let tab = app.active_console();
        assert_eq!(tab.query.order_by_input.value(), "id ASC");
        assert_eq!(
            tab.query.submitted.order_by_clause.as_deref(),
            Some("id DESC")
        );
        assert_eq!(tab.grid.selected_row, 2);
        assert_eq!(tab.displayed_result_page().unwrap().1.visible_rows, 52);
        let draft_export = app.export_form(true).unwrap();
        assert_eq!(draft_export.identity, before.identity);
        assert_eq!(draft_export.detail, before.detail);
        assert_eq!(draft_export.preview, before.preview);
        if submit {
            assert!(
                matches!(press(&mut app, &mut keys, KeyCode::Enter).as_slice(),
                [Command::RunDerivedQueryPage { where_clause, order_by_clause, .. }]
                if where_clause == "(id % 3 = 0) AND \"id\" = 150" && order_by_clause == "id ASC")
            );
        } else {
            assert!(press(&mut app, &mut keys, KeyCode::Esc).is_empty());
            let query = &app.active_console().query;
            assert!(query.focus.is_none());
            assert_eq!(query.where_input.value(), "id % 3 = 0");
            assert_eq!(query.order_by_input.value(), "id DESC");
        }
    }
}

#[test]
fn sql_filter_escape_preserves_the_displayed_page_and_export_until_clear_is_submitted() {
    let mut app = filtered_orders();
    let mut keys = Keymap::default();
    let initial = app.export_form(true).unwrap();
    assert!(initial.summary.contains("52 rows"));
    assert!(
        initial
            .detail
            .contains("WHERE id % 3 = 0\nORDER BY id DESC")
    );
    for movement in [None, Some(KeyCode::Left)] {
        press(&mut app, &mut keys, KeyCode::Char('/'));
        if let Some(key) = movement {
            press(&mut app, &mut keys, key);
        }
        assert!(press(&mut app, &mut keys, KeyCode::Esc).is_empty());
        let tab = app.active_console();
        assert!(tab.query.focus.is_none());
        assert_eq!(tab.query.where_input.value(), "id % 3 = 0");
        assert_eq!(tab.query.order_by_input.value(), "id DESC");
        assert_eq!(tab.displayed_result_page().unwrap().1.visible_rows, 52);
        let export = app.export_form(true).unwrap();
        assert_eq!(export.identity, initial.identity);
        assert_eq!(export.preview, initial.preview);
    }
    app.update(Action::FocusDataQueryInput(DataQueryInput::Where));
    app.update(Action::DataQueryClear);
    app.update(Action::FocusDataQueryInput(DataQueryInput::OrderBy));
    app.update(Action::DataQueryClear);
    assert_eq!(app.export_form(true).unwrap().identity, initial.identity);
    // Clearing the fields is still a draft. Verify the file, not just its label.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filtered.csv");
    let mut file = app.export_form(true).unwrap();
    file.path.set(path.display().to_string());
    let Command::Export(job) = app.prepare_export(&file).unwrap() else {
        panic!("expected a file export");
    };
    crate::export::file::write(*job, None, |_, _| {}).unwrap();
    let csv = std::fs::read_to_string(path).unwrap();
    let ids: Vec<i64> = csv.lines().skip(1).map(|id| id.parse().unwrap()).collect();
    assert_eq!(ids, (1..=52).rev().map(|n| n * 3).collect::<Vec<_>>());
    assert!(app.update(Action::SubmitDataQuery).is_empty());
    assert!(app.export_form(true).unwrap().summary.contains("156 rows"));
    assert!(app.prepare_export(&initial).is_err());
}

#[test]
fn clearing_an_invalidated_base_keeps_the_filtered_export_until_reload_succeeds() {
    use crate::model::workspace::QueryInterruption;

    let mut app = filtered_orders();
    // A committed SQL edit refreshes the filtered page and invalidates its base.
    let tab = app.active_console_mut();
    tab.outcome = None;
    tab.grid.selected_row = 2;
    tab.grid.selection_anchor = Some(1);
    tab.query.where_input.clear();
    tab.query.order_by_input.clear();
    let before = app.export_form(true).unwrap();
    let applied = app.active_console().query.submitted.clone();
    for attempt in 0..3 {
        let commands = app.update(Action::SubmitDataQuery);
        let [
            Command::RunQueryPage {
                tab_id,
                generation,
                connection,
                page,
                ..
            },
        ] = commands.as_slice()
        else {
            panic!("expected an uncached base page");
        };
        assert_eq!(page.offset, 0);
        assert!(app.preview_query_key().is_none());
        assert_eq!(app.active_console().query.submitted, applied);
        assert_eq!(app.selected_export_rows(), Some((1, 2)));
        let success = Action::QueryPageFinished {
            tab_id: *tab_id,
            generation: *generation,
            connection: *connection,
            outcome: order_ids(1..=156),
            pagination: ResultPagination::from_page(*page, 156),
        };
        if attempt == 2 {
            app.update(success);
            break;
        }
        if attempt == 0 {
            app.update(Action::CancelActiveQuery);
            app.update(Action::QueryCancellationCompleted {
                tab_id: *tab_id,
                generation: *generation,
                connection: *connection,
                resolution: QueryInterruption::Stopped,
                message: "stopped".into(),
            });
        } else {
            app.update(Action::QueryPageFailed {
                tab_id: *tab_id,
                generation: *generation,
                connection: *connection,
                message: "retry".into(),
            });
        }
        // A duplicate reply after either terminal action is stale.
        app.update(success);
        let retry = app.export_form(true).unwrap();
        assert_eq!(retry.preview, before.preview);
        assert_eq!(retry.detail, before.detail);
        assert_eq!(app.active_console().query.submitted, applied);
    }
    assert!(app.active_console().derived.is_none());
    assert_eq!(
        app.active_console().query.submitted,
        DataQueryOptions::default()
    );
    assert!(app.export_form(true).unwrap().summary.contains("156 rows"));
}

#[test]
fn replacement_filter_keeps_page_size_and_the_session_that_produced_the_rows() {
    let mut app = filtered_orders();
    let source = app.connection.active_identity().unwrap();
    let tab = app.active_console_mut();
    tab.last_execution.as_mut().unwrap().draft.dialect = SqlDialect::Sqlite;
    tab.derived.as_mut().unwrap().pagination.page_size = PageSize::Ten;
    tab.query.where_input.set("id > 100");
    app.connection.profile_id = Some(Uuid::new_v4());
    let commands = app.update(Action::SubmitDataQuery);
    assert!(
        matches!(commands.as_slice(), [Command::RunDerivedQueryPage { connection, page, .. }]
        if *connection == source && *page == PageRequest::first(PageSize::Ten))
    );
    app.update(Action::CancelActiveQuery);
    app.active_console_mut().execution_connection = Some(ConnectionIdentity {
        generation: source.generation + 1,
        ..source
    });
    assert!(app.update(Action::SubmitDataQuery).is_empty());
    assert!(!app.active_console().query_running());
    assert!(app.active_console().query.error.is_some());
}

#[test]
fn sql_filter_success_replaces_the_selection_and_total_even_when_empty() {
    let mut app = filtered_orders();
    let tab = app.active_console_mut();
    tab.grid.selected_row = 7;
    tab.grid.row_offset = 4;
    tab.grid.selection_anchor = Some(2);
    let before = app.export_form(true).unwrap();
    app.active_console_mut().query.where_input.set("id < 0");
    let [
        Command::RunDerivedQueryPage {
            tab_id,
            source_generation,
            derived_generation,
            connection,
            target,
            page,
            ..
        },
    ] = &app.update(Action::SubmitDataQuery)[..]
    else {
        panic!("expected a replacement query");
    };
    assert!(app.update(Action::SubmitDataQuery).is_empty());
    assert!(app.preview_query_key().is_none());
    assert_eq!(app.selected_export_rows(), Some((2, 7)));
    app.update(Action::DerivedQueryPageFinished {
        tab_id: *tab_id,
        source_generation: *source_generation,
        derived_generation: *derived_generation,
        connection: *connection,
        target: target.clone(),
        outcome: order_ids([]),
        pagination: ResultPagination::from_page(*page, 0),
    });
    let tab = app.active_console();
    assert_eq!(tab.query.submitted.where_clause.as_deref(), Some("id < 0"));
    assert_eq!(
        tab.displayed_result_page().unwrap().1,
        ResultPagination::from_page(*page, 0)
    );
    assert_eq!((tab.grid.selected_row, tab.grid.row_offset), (0, 0));
    assert_eq!(tab.grid.selection_anchor, None);
    let export = app.export_form(true).unwrap();
    assert!(export.summary.contains("0 rows"));
    assert!(export.detail.contains("WHERE id < 0"));
    assert_eq!(export.preview, "id");
    assert!(app.prepare_export(&before).is_err());
}

#[test]
fn pending_filter_prevents_mode_changes_and_session_loss_restores_the_export_source() {
    let mut app = filtered_orders();
    let original = app.export_form(true).unwrap();
    app.active_console_mut().query.where_input.set("id > 100");
    let Some(Command::RunDerivedQueryPage {
        tab_id,
        source_generation,
        derived_generation,
        connection,
        target,
        page,
        ..
    }) = app.update(Action::SubmitDataQuery).pop()
    else {
        panic!("replacement filter")
    };
    assert!(!app.transaction_menu_availability()[1].0);
    for action in [
        Action::SetTransactionMode(TransactionMode::Manual),
        Action::ActivateEditorTransaction,
    ] {
        assert!(app.update(action).is_empty());
        assert_eq!(app.active_console().transaction_mode, TransactionMode::Auto);
    }
    assert!(matches!(
        app.workspace_exit_check(),
        WorkspaceExitCheck::Running
    ));
    assert!(app.profile_has_running_work(connection.profile_id));
    assert!(app.has_running_query());
    app.update(Action::ConnectionInvalidated {
        connection,
        message: "lost".into(),
    });
    assert!(!app.active_console().query_running());
    assert!(!app.has_running_query());
    app.update(Action::DerivedQueryPageFinished {
        tab_id,
        source_generation,
        derived_generation,
        connection,
        target,
        outcome: order_ids([101]),
        pagination: ResultPagination::from_page(page, 1),
    });
    let after = app.export_form(true).unwrap();
    assert!(after.identity.stale && after.identity.replay.is_err());
    assert_eq!(after.preview, original.preview);
    assert_eq!(after.detail, original.detail);
    assert_eq!(
        app.active_console()
            .displayed_result_page()
            .unwrap()
            .1
            .visible_rows,
        52
    );
}

#[test]
fn sql_filter_failure_and_cancellation_keep_selection_sort_and_export_source() {
    let mut app = filtered_orders();
    app.active_console_mut().grid.selected_row = 2;
    app.active_console_mut().grid.selection_anchor = Some(1);
    let selected = app.export_form(true).unwrap();
    assert_eq!(selected.scope, Scope::Selection);
    let applied = app.active_console().query.submitted.clone();
    for cancel in [true, false] {
        app.active_console_mut()
            .query
            .where_input
            .set("bad_column = 1");
        app.active_console_mut().query.order_by_input.set("id ASC");
        let [
            Command::RunDerivedQueryPage {
                tab_id,
                source_generation,
                derived_generation,
                connection,
                target,
                ..
            },
        ] = &app.update(Action::SubmitDataQuery)[..]
        else {
            panic!("expected replacement filter");
        };
        assert!(app.export_form(true).is_err());
        assert!(result_screen(&app).contains("showing 52 rows"));
        assert_eq!(
            app.active_console()
                .displayed_result_page()
                .unwrap()
                .1
                .visible_rows,
            52
        );
        assert_eq!(app.active_console().query.submitted, applied);
        if cancel {
            app.update(Action::CancelActiveQuery);
            app.update(Action::DerivedQueryPageFinished {
                tab_id: *tab_id,
                source_generation: *source_generation,
                derived_generation: *derived_generation,
                connection: *connection,
                target: target.clone(),
                outcome: order_ids([10]),
                pagination: ResultPagination::from_page(PageRequest::first(PageSize::Ten), 1),
            });
        } else {
            app.update(Action::DerivedQueryPageFailed {
                tab_id: *tab_id,
                source_generation: *source_generation,
                derived_generation: *derived_generation,
                connection: *connection,
                target: target.clone(),
                message: "unknown column bad_column".into(),
            });
            let text = result_screen(&app);
            assert!(text.contains("unknown column bad_column"), "{text}");
            assert!(text.contains("Showing WHERE id % 3 = 0"), "{text}");
        }
        let retry = app.export_form(true).unwrap();
        assert_eq!(retry.identity.stale, !cancel);
        assert_eq!(retry.preview, selected.preview);
        assert_eq!(retry.detail, selected.detail);
        assert_eq!(app.selected_export_rows(), Some((1, 2)));
        assert_eq!(app.active_console().query.submitted, applied);
        assert_eq!(
            app.active_console().query.where_input.value(),
            "bad_column = 1"
        );
        app.update(Action::CancelDataQueryInput);
        assert_eq!(app.active_console().query.where_input.value(), "id % 3 = 0");
    }
}

#[test]
fn failed_run_preserves_last_source_and_rejects_old_confirmation() {
    let mut app = batch();
    let initial = app.export_form(true).unwrap();
    app.update(Action::ReplaceEditor("SELECT id FROM customers".into()));
    app.update(Action::RunActiveSql);
    assert!(app.export_form(false).is_err());
    let tab = app.active_console();
    let action = Action::QueryFailed {
        tab_id: tab.id,
        generation: tab.generation,
        connection: app.connection.active_identity().unwrap(),
        message: "qa".into(),
    };
    app.update(action);
    app.update(Action::SetResultView(ResultView::Data));
    let retry = app.export_form(true).unwrap();
    assert!(retry.identity.stale);
    assert!(retry.detail.contains("FROM orders"));
    assert!(!retry.detail.contains("customers"));
    assert!(app.prepare_export(&initial).is_err());
    app.update(Action::MoveResultSet(1));
    assert!(app.prepare_export(&retry).is_err());
}

#[test]
fn clipboard_limits_and_repeated_confirm_do_not_lose_the_selection() {
    let mut app = batch();
    app.export_clipboard = crate::config::ClipboardConfig {
        backend: crate::config::ClipboardBackend::Osc52,
        max_bytes: 3,
    };
    app.update(Action::RelationVisualLine);
    assert!(
        app.update(Action::CopyGridRow {
            include_headers: false
        })
        .is_empty()
    );
    assert!(form(&app).error.as_ref().unwrap().contains("limit"));
    assert_eq!(form(&app).preview, "1");
    assert_eq!(app.selected_export_rows(), Some((0, 0)));
    let mut keys = Keymap::default();
    let repeat = KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
    assert_eq!(keys.map(repeat, &app), None);
    assert!(crate::input::keymap::map_paste("anything".into(), &app).is_empty());
    press(&mut app, &mut keys, KeyCode::Esc);
    assert_eq!(app.selected_export_rows(), Some((0, 0)));
}

fn relation() -> App {
    let mut app = batch();
    let mut t = RelationTab::new("people");
    let mut outcome = app.active_console().outcome.clone().unwrap();
    outcome.result_sets.truncate(1);
    let snap = crate::db::RelationPreview {
        sql: "select id from people".into(),
        result: outcome,
        pagination: t.pagination,
        row_versions: None,
    };
    t.data = RelationLoad::Ready(OwnedSnapshot::new(
        snap,
        app.connection.active_identity().unwrap(),
        app.profiles[0].catalog_scope.clone(),
    ));
    app.tabs.push(WorkspaceTab::Relation(t));
    app.active_tab = app.tabs.len() - 1;
    app
}

#[test]
fn read_only_relation_accepts_visual_without_an_edit_session() {
    let mut app = relation();
    let mut keys = Keymap::default();
    for code in [KeyCode::Char('V'), KeyCode::Down] {
        press(&mut app, &mut keys, code);
    }
    assert_eq!(app.selected_export_rows(), Some((0, 1)));
    let copied = press(&mut app, &mut keys, KeyCode::Char('Y'));
    assert!(matches!(&copied[..],[Command::WriteClipboard(p)] if p.text=="1\n2"));
    assert!(app.tabs[app.active_tab].grid_edit().is_none());
}

#[test]
fn exported_versions_do_not_guess_defaults_or_omit_selected_rows() {
    let mut app = relation();
    let WorkspaceTab::Relation(t) = &mut app.tabs[app.active_tab] else {
        unreachable!()
    };
    let mut edit = RelationEditSession::from_rows(vec![
        vec![CellValue::Integer(1)],
        vec![CellValue::Integer(2)],
        vec![CellValue::Integer(3)],
    ]);
    edit.rows[0].update_cell(0, CellValue::Integer(55));
    edit.rows[1].mark_deleted();
    edit.insert_row(3, vec![CellValue::Null]);
    t.edit = Some(edit);
    let mut f = app.export_form(true).unwrap();
    assert!(f.dirty && f.local.is_none());
    assert!(app.prepare_export(&f).is_err());
    f.local = Some(false);
    assert_eq!(app.export_grid().unwrap().rows(&f, 9).unwrap().len(), 3);
    f.local = Some(true);
    assert!(
        app.export_grid()
            .unwrap()
            .rows(&f, 9)
            .unwrap_err()
            .contains("default")
    );
    let tab = &mut app.tabs[app.active_tab];
    tab.grid_edit_mut().unwrap().rows[3].update_cell(0, CellValue::Text("".into()));
    let rows = app.export_grid().unwrap().rows(&f, 9).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0][0], CellValue::Integer(55));
    assert_eq!(rows[2][0], CellValue::Text("".into()));
    app.update(Action::RelationVisualLine);
    app.update(Action::GridMove {
        rows: 3,
        columns: 0,
    });
    let mut f = app.export_form(false).unwrap();
    for local in [true, false] {
        f.local = Some(local);
        assert!(app.prepare_export(&f).is_err());
    }
}

#[test]
fn export_dialog_keeps_scope_and_origin_on_small_terminals() {
    let mut app = batch();
    app.update(Action::Export(Event::Open { file: true }));
    for (w, h) in [(56, 16), (90, 35), (18, 8)] {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|frame| crate::ui::render(frame, &app)).unwrap();
        if w >= 56 {
            let text = term
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect::<String>();
            assert!(
                text.contains("1/4") && text.contains("no query") && text.contains("Cancel"),
                "{text}"
            );
        }
    }
}

#[tokio::test]
async fn sqlite_replay_requires_a_second_review_and_writes_beyond_the_page() {
    use crate::db::DatabaseConnection;
    let dir = tempfile::tempdir().unwrap();
    let profile = crate::profile::import_connection_url(
        &format!("sqlite://{}", dir.path().join("orders.db").display()),
        None,
    )
    .unwrap()
    .profile;
    let db = DatabaseConnection::connect(&profile, None).await.unwrap();
    db.execute("CREATE TABLE orders(id INTEGER PRIMARY KEY); WITH RECURSIVE ids(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM ids WHERE x<10005) INSERT INTO orders SELECT x FROM ids;").await.unwrap();
    let target = ExecutionTarget::from_profile(&profile);
    let profile_id = profile.id;
    let mut app = App::new(vec![profile]);
    app.active_workspace_profile = Some(profile_id);
    app.create_sql_editor_named("Sales".into(), Some(target));
    let [Command::Connect { generation, .. }] = &app.update(Action::RequestConnect(profile_id))[..]
    else {
        panic!()
    };
    app.update(Action::ConnectionSucceeded {
        profile_id,
        generation: *generation,
        server: crate::db::ServerInfo {
            kind: DatabaseKind::Sqlite,
            version: "3".into(),
            database: "main".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    app.update(Action::ReplaceEditor(
        "SELECT id FROM orders ORDER BY id".into(),
    ));
    let commands = app.update(Action::RunActiveSql);
    let Command::RunQueryPage {
        connection,
        tab_id,
        generation,
        source_sql,
        dialect,
        page,
        ..
    } = &commands[0]
    else {
        panic!("expected page")
    };
    let sql = crate::sql::build_paginated_query(source_sql, *dialect, *page)
        .unwrap()
        .page_sql;
    let mut outcome = db
        .execute_with_budget(&sql, crate::db::query::QueryBudget::INTERACTIVE)
        .await
        .unwrap();
    outcome.result_sets[0].rows.truncate(500);
    app.update(Action::QueryFinished {
        tab_id: *tab_id,
        generation: *generation,
        connection: *connection,
        outcome,
    });
    let mut f = app.export_form(true).unwrap();
    assert!(f.summary.contains("500"));
    assert!(f.identity.replay.is_ok(), "{:?}", f.identity.replay);
    let path = dir.path().join("out.csv");
    f.path.set(path.display().to_string());
    f.scope = Scope::All;
    f.focus = Field::Submit;
    app.overlay = Some(Overlay::ResultExport(Box::new(f)));
    assert!(app.update(Action::Export(Event::Enter)).is_empty());
    assert!(form(&app).review);
    assert_eq!(form(&app).focus, Field::Cancel);
    assert!(app.update(Action::Export(Event::Enter)).is_empty());
    assert!(!form(&app).review && !path.exists());
    app.update(Action::Export(Event::Next(-1)));
    app.update(Action::Export(Event::Enter));
    app.update(Action::Export(Event::Next(1)));
    let commands = app.update(Action::Export(Event::Enter));
    let Some(Command::Export(job)) = commands.into_iter().next() else {
        panic!("Missing job")
    };
    let id = job.id;
    assert!(app.update(Action::Quit).is_empty());
    assert!(!app.should_quit);
    app.update(Action::Export(Event::Back));
    app.update(Action::ReplaceEditor("DELETE FROM orders".into()));
    let result =
        tokio::task::spawn_blocking(move || crate::export::file::write(*job, Some(db), |_, _| {}))
            .await
            .unwrap();
    assert!(result.is_ok(), "{result:?}");
    app.update(Action::Export(Event::Finished { id, result }));
    assert!(app.export_job.is_none());
    let content = std::fs::read_to_string(path).unwrap();
    assert_eq!(content.lines().count(), 10006);
    assert_eq!(content.lines().last(), Some("10005"));
}

#[test]
fn related_rows_export_only_loaded_values_and_never_replays_an_unfiltered_table() {
    use crate::model::related_rows::{RelatedFilter, Source};
    let mut app = relation();
    let WorkspaceTab::Relation(t) = &mut app.tabs[app.active_tab] else {
        panic!()
    };
    let source = Source {
        tab: t.id,
        generation: 0,
        revision: 0,
        edit_revision: 0,
        catalog_epoch: None,
        request: 0,
        row: 0,
        column: 0,
        active_connection: app.connection.active_identity(),
        connection: app.connection.active_identity().unwrap(),
        scope: app.profiles[0].catalog_scope.clone(),
        relation: t.descriptor.key.object_id.clone(),
        name: t.descriptor.qualified_name.clone(),
    };
    let candidate = ForeignKeySelectorOption {
        constraint_name: "fk".into(),
        source_columns: vec!["code".into()],
        referenced_relation: source.name.clone(),
        referenced_columns: vec!["customer".into()],
    };
    let filter = RelatedFilter::build(
        &source,
        &crate::model::related_rows::Choice::outgoing(candidate),
        &["code".into()],
        &["TEXT".into()],
        &[CellValue::Text("a;--b".into())],
        DatabaseKind::Sqlite,
    )
    .unwrap();
    t.related = Some(std::sync::Arc::new(filter));
    let mut f = app.export_form(false).unwrap();
    assert!(
        f.identity
            .replay
            .as_ref()
            .unwrap_err()
            .contains("loaded rows")
    );
    assert!(!f.detail.contains("a;--b"));
    f.scope = Scope::Page;
    assert!(app.prepare_export(&f).is_ok());
    let dir = tempfile::tempdir().unwrap();
    let mut f = app.export_form(true).unwrap();
    let path = dir.path().join("all.csv");
    f.path.set(path.display().to_string());
    f.reviewed_destination = Some(crate::export::file::destination(&path).unwrap());
    f.review = true;
    f.scope = Scope::All;
    assert!(app.prepare_export(&f).is_err());
}
