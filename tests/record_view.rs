use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use lazydb::{
    action::Action,
    app::App,
    config::RecordViewMode,
    db::{
        RelationPreview,
        query::{ColumnMeta, QueryOutcome, QueryStats, ResultSet},
        value::CellValue,
    },
    identity::ConnectionIdentity,
    input::{keymap::Keymap, mouse::map_mouse},
    model::{
        record_view::RecordViewState,
        relation::{OwnedSnapshot, RelationLoad, RelationTab},
        tab::{DataGridState, WorkspaceTab},
        workspace::{Focus, Overlay},
    },
    profile::{CatalogScope, DatabaseKind},
    ui::{HitTarget, UiState, render_with_state},
};
use ratatui::{Terminal, backend::TestBackend};

fn wide_result() -> QueryOutcome {
    QueryOutcome {
        result_sets: vec![ResultSet {
            columns: (0..30)
                .map(|column| ColumnMeta {
                    name: format!("field_{column:02}"),
                    type_name: "TEXT".into(),
                })
                .collect(),
            rows: (0..3)
                .map(|row| {
                    (0..30)
                        .map(|column| CellValue::Text(format!("r{row}c{column}")))
                        .collect()
                })
                .collect(),
            affected_rows: 0,
        }],
        stats: QueryStats::new(Default::default(), Default::default(), 3),
    }
}

fn sql() -> App {
    let mut app = App::new(Vec::new());
    app.update(Action::NewConsole);
    let tab = app.active_console_mut();
    tab.outcome = Some(wide_result());
    tab.grid.selected_column = 19;
    app.focus = Focus::Results;
    app
}

fn relation() -> App {
    let mut app = App::new(Vec::new());
    let mut tab = RelationTab::new("users");
    tab.data = RelationLoad::Ready(OwnedSnapshot::new(
        RelationPreview {
            sql: "SELECT * FROM users".into(),
            result: wide_result(),
            pagination: tab.pagination,
            row_versions: None,
        },
        ConnectionIdentity {
            profile_id: tab.descriptor.key.profile_id,
            generation: 1,
        },
        CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
    ));
    tab.grid.selected_column = 19;
    app.active_tab = app.tabs.len();
    app.tabs.push(WorkspaceTab::Relation(tab));
    app.focus = Focus::Results;
    app
}

fn grid(app: &App) -> &DataGridState {
    match &app.tabs[app.active_tab] {
        WorkspaceTab::Relation(tab) => &tab.grid,
        WorkspaceTab::Sql(tab) => &tab.grid,
        _ => unreachable!(),
    }
}

fn record(app: &App) -> &RecordViewState {
    let Some(Overlay::RecordView(view)) = &app.overlay else {
        panic!("expected Record View");
    };
    view
}

fn press(app: &mut App, key: KeyCode) {
    let action = Keymap::default()
        .map(KeyEvent::new(key, KeyModifiers::NONE), app)
        .unwrap_or_else(|| panic!("unmapped {key:?}"));
    assert!(app.update(action).is_empty(), "{key:?} emitted a command");
}

fn render(app: &App) -> (String, UiState) {
    render_at_width(app, 80)
}

fn render_at_width(app: &App, width: u16) -> (String, UiState) {
    let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| render_with_state(frame, app, &mut state))
        .unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    (screen, state)
}

#[test]
fn fields_follow_the_grid_and_keep_the_same_column_across_records() {
    for (mut app, open) in [(relation(), KeyCode::Enter), (sql(), KeyCode::Char('v'))] {
        press(&mut app, open);
        assert_eq!(record(&app).selected_field, 19);
        let (screen, state) = render(&app);
        assert!(screen.contains("field_19") && screen.contains("r0c19"));
        let (tab_id, visible_fields) = state.record_view_fields.unwrap();
        assert!(
            app.update(Action::RecordViewViewportChanged {
                tab_id,
                visible_fields
            })
            .is_empty()
        );
        let offset = record(&app).field_offset;
        assert!(offset > 0);
        for (key, row) in [('l', 1), ('l', 2), ('l', 2), ('h', 1)] {
            press(&mut app, KeyCode::Char(key));
            assert_eq!(grid(&app).selected_row, row);
            assert_eq!(record(&app).selected_field, 19);
            assert_eq!(record(&app).field_offset, offset);
        }

        press(&mut app, KeyCode::Char('j'));
        let before_detail = record(&app).clone();
        press(&mut app, KeyCode::Enter);
        let Some(Overlay::TextDetail(detail)) = &app.overlay else {
            panic!("expected nested field detail");
        };
        assert_eq!(detail.copy_text, "r1c20");
        press(&mut app, KeyCode::Esc);
        assert_eq!(record(&app), &before_detail);
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
        assert_eq!(grid(&app).selected_column, 20);
        assert_eq!(grid(&app).selected_row, 1);
        let (_, state) = render(&app);
        assert!(
            state.hit_regions.iter().any(|region| matches!(
                region.target,
                HitTarget::ResultCell { row: 1, column: 20 }
            ))
        );
    }
}

#[test]
fn temporary_json_keeps_the_grid_column_and_fields_preference() {
    let mut app = sql();
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(record(&app).mode, RecordViewMode::Json);
    let first = record(&app).json.as_ref().unwrap().session_id;
    press(&mut app, KeyCode::Char('l'));
    assert!(app.editor_text(first).is_err());
    press(&mut app, KeyCode::Esc);
    assert_eq!(grid(&app).selected_column, 19);
    assert_eq!(grid(&app).selected_row, 1);
    press(&mut app, KeyCode::Char('v'));
    assert_eq!(record(&app).mode, RecordViewMode::Fields);
    assert_eq!(record(&app).selected_field, 19);
}

#[test]
fn clicking_fields_close_returns_to_the_current_grid_cell() {
    for width in [56, 80, 120] {
        let mut app = sql();
        press(&mut app, KeyCode::Char('v'));
        let (_, first_frame) = render_at_width(&app, width);
        let (tab_id, visible_fields) = first_frame.record_view_fields.unwrap();
        app.update(Action::RecordViewViewportChanged {
            tab_id,
            visible_fields,
        });
        press(&mut app, KeyCode::Char('l'));
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(record(&app).selected_field, 20);
        let (_, state) = render_at_width(&app, width);
        let close = state
            .hit_regions
            .iter()
            .find(|region| region.target == HitTarget::RecordViewClose)
            .unwrap()
            .area;
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: close.right() - 1,
            row: close.y,
            modifiers: KeyModifiers::NONE,
        };
        let action = map_mouse(click, &state, &app).expect("Fields close must be actionable");
        assert_eq!(action, Action::CloseRecordView);
        assert!(app.update(action).is_empty());
        assert!(app.overlay.is_none());
        assert_eq!(
            (grid(&app).selected_row, grid(&app).selected_column),
            (1, 20)
        );
    }
}

#[test]
fn fields_footer_keeps_navigation_and_close_visible_with_matching_click_targets() {
    let mut app = sql();
    press(&mut app, KeyCode::Char('v'));
    for width in [56, 80, 120] {
        let (screen, state) = render_at_width(&app, width);
        for hint in ["h/l row", "j/k field", "Enter view", "Esc close"] {
            assert!(screen.contains(hint), "{width}: {hint} missing");
        }
        for (target, label) in [
            (HitTarget::RecordViewViewValue, "Enter view"),
            (HitTarget::RecordViewClose, "Esc close"),
            (HitTarget::RecordViewCopyCell, "y copy"),
            (HitTarget::RecordViewCopyRow, "Y copy row"),
        ] {
            let hit = state.hit_regions.iter().find(|r| r.target == target);
            if !screen.contains(label) {
                assert!(width == 56 && hit.is_none());
                continue;
            }
            let area = hit.unwrap().area;
            let start = usize::from(area.y * width + area.x);
            let shown: String = screen.chars().skip(start).take(area.width.into()).collect();
            assert_eq!(shown, label);
        }
    }
}
