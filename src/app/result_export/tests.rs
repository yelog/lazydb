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
