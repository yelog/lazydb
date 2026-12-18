use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use lazydb::{
    action::{Action, Command},
    app::App,
    db::{
        ServerInfo,
        catalog::{
            CatalogEntry, CatalogId, CatalogKind, ObjectGroup, OptionalMetadata, QualifiedName,
        },
        catalog_mutation::{CatalogMutationAnchor, CatalogMutationMode, CatalogObjectType},
        query::{ColumnMeta, QueryOutcome, QueryStats, ResultSet},
        value::CellValue,
    },
    input::mouse::map_mouse,
    model::{
        explorer::{ExplorerNodeId, ExplorerScrollAmount},
        profile_manager::ProfileField,
        tab::GridScrollAmount,
        workspace::{Focus, Overlay, PaneLayoutMetrics, PaneSplit},
    },
    profile::{DatabaseKind, import_connection_url},
    ui::{
        self, HitRegion, HitTarget, ProfileButton, UiState,
        text_selection::{
            InputHitMap, InputSelectionTarget, TextGesture, TextGestureSource, TextHitMap,
            TextPosition, TextSelectionTarget,
        },
    },
};
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use uuid::Uuid;

#[test]
fn maps_catalog_editor_field_clicks() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditor);
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 5, 20, 1),
        target: HitTarget::CatalogEditorField(1),
    });

    assert_eq!(
        map_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 12,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &ui,
            &app,
        ),
        Some(Action::CatalogEditorFocusField(1))
    );
}

fn text_target(session_id: Uuid) -> TextSelectionTarget {
    TextSelectionTarget {
        session_id,
        hit_maps: vec![TextHitMap {
            area: Rect::new(10, 5, 20, 1),
            line: 0,
            source_to_display_cells: (0..=20).collect(),
            horizontal_offset: 0,
        }],
    }
}

#[test]
fn transaction_review_mouse_selection_uses_modal_session_source() {
    let mut app = App::new(Vec::new());
    let mut relation = lazydb::model::relation::RelationTab::new("users");
    relation.transaction_state = lazydb::model::transaction::TransactionState::Active;
    relation.transaction_review_sql = Some("SELECT 1;\nSELECT 2;".into());
    app.tabs
        .push(lazydb::model::tab::WorkspaceTab::Relation(relation));
    app.active_tab = app.tabs.len() - 1;
    app.update(Action::OpenTransactionControl);
    let session_id = app.review_preview_session_id().unwrap();
    let mut ui = UiState::new();
    ui.text_selection_targets.push(text_target(session_id));
    ui.hit_regions.push(HitRegion {
        area: Rect::new(0, 0, 40, 20),
        target: HitTarget::Focus(Focus::Results),
    });

    assert!(matches!(
        map_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 11, 5), &ui, &app),
        Some(Action::SetEditorMouseCursor { session_id: id, .. }) if id == session_id
    ));
    assert!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 18, 5),
            &ui,
            &app
        )
        .is_none()
    );
    assert!(matches!(
        map_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 18, 5), &ui, &app),
        Some(Action::CompleteMouseTextSelection {
            source: TextGestureSource::TransactionReview,
            session_id: id,
            ..
        }) if id == session_id
    ));
}

#[test]
fn mouse_down_drag_up_routes_selection_for_each_text_source() {
    let sources = ["sql-editor", "output", "plan", "relation-ddl"];
    for source in sources {
        let app = App::new(Vec::new());
        let mut ui = UiState::new();
        let session_id = Uuid::new_v4();
        ui.text_selection_targets.push(text_target(session_id));
        ui.hit_regions.push(HitRegion {
            area: Rect::new(0, 0, 40, 20),
            target: HitTarget::Focus(Focus::Results),
        });

        let down = map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 5),
            &ui,
            &app,
        );
        assert!(
            matches!(down, Some(Action::SetEditorMouseCursor { .. })),
            "{source}"
        );
        let drag = map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 15, 5),
            &ui,
            &app,
        );
        assert_eq!(drag, None, "{source}");
        let up = map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 15, 5),
            &ui,
            &app,
        );
        assert!(
            matches!(up, Some(Action::CompleteMouseTextSelection { .. })),
            "{source}"
        );
        assert!(ui.mouse_gesture.borrow().is_none(), "{source}");
        assert!(ui.text_gesture.borrow().is_none(), "{source}");
    }
}

#[test]
fn text_detail_drag_and_footer_buttons_use_the_rendered_coordinates() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenTextDetail(
        lazydb::model::text_detail::TextDetailRequest::new(
            "VALUE",
            Uuid::nil(),
            0,
            "alpha beta",
            "original",
            None,
        ),
    ));
    let mut ui = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui))
        .unwrap();
    let start = ui.cursor.unwrap().position;
    let down = mouse(MouseEventKind::Down(MouseButton::Left), start.x, start.y);
    let drag = mouse(
        MouseEventKind::Drag(MouseButton::Left),
        start.x + 4,
        start.y,
    );
    let up = mouse(MouseEventKind::Up(MouseButton::Left), start.x + 4, start.y);
    app.update(map_mouse(down, &ui, &app).unwrap());
    assert_eq!(map_mouse(drag, &ui, &app), None);
    let copied = app.update(map_mouse(up, &ui, &app).unwrap());
    assert!(
        matches!(copied.as_slice(), [Command::WriteClipboard(payload)] if payload.text == "alpha")
    );

    for (target, label) in [
        (HitTarget::TextDetailCopyAll, "Copy all"),
        (HitTarget::TextDetailClose, "Close"),
    ] {
        let area = ui
            .hit_regions
            .iter()
            .find(|r| r.target == target)
            .unwrap()
            .area;
        let rendered = (area.x..area.right())
            .map(|x| terminal.backend().buffer()[(x, area.y)].symbol())
            .collect::<String>();
        assert_eq!(rendered.trim(), label);
    }
    let all = app.update(click_action(&ui, &app, &HitTarget::TextDetailCopyAll));
    assert!(
        matches!(all.as_slice(), [Command::WriteClipboard(payload)] if payload.text == "original")
    );
    app.update(click_action(&ui, &app, &HitTarget::TextDetailClose));
    assert!(app.overlay.is_none());
}

fn record_view_mouse_app(mode: lazydb::config::RecordViewMode, large: bool) -> App {
    let mut app = App::new(Vec::new());
    app.update(Action::NewConsole);
    let (columns, rows) = if large {
        let columns = (0..26)
            .map(|index| ColumnMeta {
                name: format!("field_{index:02}"),
                type_name: "TEXT".into(),
            })
            .collect::<Vec<_>>();
        let row = (0..26)
            .map(|index| {
                if index == 0 {
                    CellValue::Text("x".repeat(160))
                } else {
                    CellValue::Text(format!("value-{index:02}"))
                }
            })
            .collect::<Vec<_>>();
        (columns, vec![row])
    } else {
        (
            vec![
                ColumnMeta {
                    name: "id".into(),
                    type_name: "INTEGER".into(),
                },
                ColumnMeta {
                    name: "name".into(),
                    type_name: "TEXT".into(),
                },
                ColumnMeta {
                    name: "active".into(),
                    type_name: "BOOLEAN".into(),
                },
            ],
            vec![vec![
                CellValue::Integer(42),
                CellValue::Text("Ada".into()),
                CellValue::Boolean(true),
            ]],
        )
    };
    app.active_console_mut().outcome = Some(QueryOutcome {
        result_sets: vec![ResultSet {
            columns,
            rows,
            affected_rows: 0,
        }],
        stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
    });
    app.focus = Focus::Results;
    app.set_record_view_mode(mode);
    app.update(Action::OpenRecordView);
    app
}

#[test]
fn record_view_fields_mouse_buttons_and_toggle_work_without_click_through() {
    let mut app = record_view_mouse_app(lazydb::config::RecordViewMode::Fields, false);
    let mut ui = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui))
        .unwrap();
    let toggle = ui
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::RecordViewToggleMode)
        .expect("Record View toggle hit region")
        .clone();
    let label = (toggle.area.x..toggle.area.right())
        .map(|x| terminal.backend().buffer()[(x, toggle.area.y)].symbol())
        .collect::<String>();
    assert_eq!(label.trim(), "Tab -> JSON");

    assert_eq!(
        click_action(&ui, &app, &HitTarget::RecordViewCopyCell),
        Action::CopyRecordViewCell
    );
    assert_eq!(
        click_action(&ui, &app, &HitTarget::RecordViewCopyRow),
        Action::CopyRecordViewRow {
            include_headers: false
        }
    );
    assert_eq!(
        click_action(&ui, &app, &HitTarget::RecordViewViewValue),
        Action::ViewRecordViewValue
    );
    assert_eq!(
        click_action(&ui, &app, &HitTarget::RecordViewToggleMode),
        Action::ToggleRecordViewMode
    );
    let copied = app.update(click_action(&ui, &app, &HitTarget::RecordViewCopyCell));
    assert!(
        matches!(copied.as_slice(), [Command::WriteClipboard(payload)] if payload.text == "42")
    );

    let body = Rect::new(20, toggle.area.y + 5, 10, 2);
    ui.hit_regions.push(HitRegion {
        area: body,
        target: HitTarget::Focus(Focus::Results),
    });
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), body.x, body.y),
            &ui,
            &app
        ),
        None,
        "Record View must not pass clicks through to the grid"
    );
}

#[test]
fn record_view_json_mouse_controls_selection_scroll_and_scrollbars() {
    use lazydb::config::RecordViewMode;

    let mut app = record_view_mouse_app(RecordViewMode::Json, true);
    let session_id = match app.overlay.as_ref() {
        Some(Overlay::RecordView(view)) => view.json.as_ref().unwrap().session_id,
        _ => panic!("Record View JSON did not open"),
    };
    let mut ui = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui))
        .unwrap();
    let toggle = ui
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::RecordViewToggleMode)
        .expect("Record View toggle hit region")
        .clone();
    let label = (toggle.area.x..toggle.area.right())
        .map(|x| terminal.backend().buffer()[(x, toggle.area.y)].symbol())
        .collect::<String>();
    assert_eq!(label.trim(), "Tab -> Fields");

    assert_eq!(
        click_action(&ui, &app, &HitTarget::RecordViewToggleMode),
        Action::ToggleRecordViewMode
    );
    assert_eq!(
        click_action(&ui, &app, &HitTarget::RecordViewCopyAll),
        Action::CopyRecordViewAll { session_id }
    );
    assert_eq!(
        click_action(&ui, &app, &HitTarget::RecordViewClose),
        Action::CloseRecordView
    );
    let copied = app.update(click_action(&ui, &app, &HitTarget::RecordViewCopyAll));
    assert!(matches!(
        copied.as_slice(),
        [Command::WriteClipboard(payload)]
            if payload.text == app.editor_text(session_id).unwrap()
    ));

    let start = ui.cursor.expect("JSON viewer cursor").position;
    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), start.x, start.y),
        &ui,
        &app,
    )
    .expect("mouse down inside JSON text");
    assert!(matches!(
        down,
        Action::SetEditorMouseCursor { session_id: id, .. } if id == session_id
    ));
    app.update(down);
    assert_eq!(
        map_mouse(
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                start.x + 3,
                start.y
            ),
            &ui,
            &app
        ),
        None
    );
    let up = map_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), start.x + 3, start.y),
        &ui,
        &app,
    )
    .expect("mouse up after JSON selection");
    assert!(matches!(
        up,
        Action::CompleteMouseTextSelection {
            source: TextGestureSource::RecordView,
            session_id: id,
            ..
        } if id == session_id
    ));
    let selected = app.update(up);
    assert!(matches!(
        selected.as_slice(),
        [Command::WriteClipboard(payload)]
            if !payload.text.is_empty()
                && payload.description.contains("Record JSON selection")
    ));

    for (kind, expected) in [
        (
            MouseEventKind::ScrollDown,
            Action::ReadOnlyEditorScroll {
                session_id,
                rows: 3,
                columns: 0,
            },
        ),
        (
            MouseEventKind::ScrollUp,
            Action::ReadOnlyEditorScroll {
                session_id,
                rows: -3,
                columns: 0,
            },
        ),
        (
            MouseEventKind::ScrollLeft,
            Action::ReadOnlyEditorScroll {
                session_id,
                rows: 0,
                columns: -3,
            },
        ),
        (
            MouseEventKind::ScrollRight,
            Action::ReadOnlyEditorScroll {
                session_id,
                rows: 0,
                columns: 3,
            },
        ),
    ] {
        assert_eq!(
            map_mouse(mouse(kind, start.x, start.y), &ui, &app),
            Some(expected)
        );
    }

    let vertical_thumb = ui
        .hit_regions
        .iter()
        .find(|region| {
            matches!(
                &region.target,
                HitTarget::EditorScrollbarThumb {
                    session_id: id,
                    vertical: true,
                    ..
                } if *id == session_id
            )
        })
        .expect("vertical scrollbar thumb")
        .clone();
    let thumb_down = map_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            vertical_thumb.area.x,
            vertical_thumb.area.y,
        ),
        &ui,
        &app,
    )
    .expect("scrollbar thumb down");
    assert!(matches!(
        thumb_down,
        Action::EditorSetScrollAxis {
            session_id: id,
            vertical: true,
            ..
        } if id == session_id
    ));
    let thumb_drag = map_mouse(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            vertical_thumb.area.x,
            vertical_thumb.area.y + 2,
        ),
        &ui,
        &app,
    );
    assert!(matches!(
        thumb_drag,
        Some(Action::EditorSetScrollAxis {
            session_id: id,
            vertical: true,
            ..
        }) if id == session_id
    ));
    map_mouse(
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            vertical_thumb.area.x,
            vertical_thumb.area.y + 2,
        ),
        &ui,
        &app,
    );
    ui.mouse_gesture.borrow_mut().take();
    ui.editor_scrollbar_drag.borrow_mut().take();

    let horizontal_thumb = ui
        .hit_regions
        .iter()
        .find(|region| {
            matches!(
                &region.target,
                HitTarget::EditorScrollbarThumb {
                    session_id: id,
                    vertical: false,
                    ..
                } if *id == session_id
            )
        })
        .expect("horizontal scrollbar thumb")
        .clone();
    let horizontal_down = map_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            horizontal_thumb.area.x,
            horizontal_thumb.area.y,
        ),
        &ui,
        &app,
    )
    .expect("horizontal scrollbar thumb down");
    assert!(matches!(
        horizontal_down,
        Action::EditorSetScrollAxis {
            session_id: id,
            vertical: false,
            ..
        } if id == session_id
    ));
    map_mouse(
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            horizontal_thumb.area.x,
            horizontal_thumb.area.y,
        ),
        &ui,
        &app,
    );
    ui.mouse_gesture.borrow_mut().take();
    ui.editor_scrollbar_drag.borrow_mut().take();

    let page = ui
        .hit_regions
        .iter()
        .find(|region| {
            region.area.width > 0
                && region.area.height > 0
                && matches!(
                    &region.target,
                    HitTarget::EditorScrollbarPage {
                        session_id: id,
                        ..
                    } if *id == session_id
                )
        })
        .expect("scrollbar page")
        .clone();
    let page_action = map_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            page.area.x,
            page.area.y,
        ),
        &ui,
        &app,
    )
    .expect("scrollbar page click");
    assert!(matches!(
        page_action,
        Action::EditorScrollBy { session_id: id, .. } if id == session_id
    ));

    let blank = Rect::new(20, toggle.area.y + 1, 4, 1);
    ui.hit_regions.push(HitRegion {
        area: blank,
        target: HitTarget::Focus(Focus::Results),
    });
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), blank.x, blank.y),
            &ui,
            &app
        ),
        None,
        "Record View JSON must not pass clicks through to the grid"
    );
}

#[test]
fn mouse_down_drag_up_routes_profile_input_selection() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let target = InputSelectionTarget::Profile(ProfileField::Host);
    ui.input_selection_targets.push((
        target.clone(),
        InputHitMap {
            area: Rect::new(10, 5, 20, 1),
            source_to_display_cells: (0..=8).collect(),
            horizontal_offset: 0,
            prefix_width: 0,
            source_start: 0,
        },
    ));
    ui.hit_regions.push(HitRegion {
        area: Rect::new(0, 0, 40, 20),
        target: HitTarget::ProfileField(ProfileField::Host),
    });

    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 11, 5),
        &ui,
        &app,
    );
    assert_eq!(
        down,
        Some(Action::BeginMouseInputSelection { target, cursor: 1 })
    );
    let drag = map_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 15, 5),
        &ui,
        &app,
    );
    assert!(matches!(
        drag,
        Some(Action::UpdateMouseInputSelection { .. })
    ));
    let up = map_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 15, 5),
        &ui,
        &app,
    );
    assert!(matches!(
        up,
        Some(Action::CompleteMouseInputSelection { .. })
    ));
    assert!(ui.mouse_gesture.borrow().is_none());
}

#[test]
fn input_drag_outside_visible_area_clamps_to_source_end_without_cancelling() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let target = InputSelectionTarget::RelationJson {
        tab_id: Uuid::new_v4(),
        row_id: lazydb::model::relation_edit::EditableRowId(1),
        column: 0,
    };
    let hit_map = InputHitMap {
        area: Rect::new(10, 5, 8, 1),
        source_to_display_cells: (0..=5).collect(),
        horizontal_offset: 0,
        prefix_width: 0,
        source_start: 0,
    };
    ui.input_selection_targets
        .push((target.clone(), hit_map.clone()));
    ui.mouse_gesture
        .replace(Some(lazydb::ui::text_selection::GestureOwner::Input));
    ui.input_gesture
        .replace(Some(lazydb::ui::text_selection::InputGesture {
            target: target.clone(),
            hit_map,
            start: 1,
            end: 1,
            has_dragged: false,
        }));

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 80, 20),
            &ui,
            &app
        ),
        Some(Action::UpdateMouseInputSelection { target, cursor: 5 })
    );
    assert_eq!(
        ui.input_gesture
            .borrow()
            .as_ref()
            .map(|gesture| gesture.end),
        Some(5)
    );
}

#[test]
fn editor_drag_outside_visible_area_clamps_to_nearest_visible_source_line() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let session_id = Uuid::new_v4();
    ui.text_selection_targets.push(TextSelectionTarget {
        session_id,
        hit_maps: vec![TextHitMap {
            area: Rect::new(10, 5, 8, 1),
            line: 3,
            source_to_display_cells: (0..=5).collect(),
            horizontal_offset: 0,
        }],
    });
    ui.mouse_gesture
        .replace(Some(lazydb::ui::text_selection::GestureOwner::Text));
    ui.text_gesture.replace(Some(TextGesture {
        session_id,
        source: TextGestureSource::Editor,
        start: TextPosition { line: 0, column: 0 },
        end: TextPosition { line: 0, column: 0 },
        revision: 0,
        has_dragged: false,
    }));

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 80, 20),
            &ui,
            &app
        ),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: 4,
            columns: 0
        })
    );
    assert_eq!(
        ui.text_gesture.borrow().as_ref().map(|gesture| gesture.end),
        Some(TextPosition { line: 3, column: 5 })
    );
}

#[test]
fn mouse_down_drag_up_routes_relation_temporal_selection() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let target = InputSelectionTarget::RelationTemporal {
        tab_id: Uuid::new_v4(),
        row_id: lazydb::model::relation_edit::EditableRowId(7),
        column: 2,
    };
    ui.input_selection_targets.push((
        target.clone(),
        InputHitMap {
            area: Rect::new(10, 5, 20, 1),
            source_to_display_cells: (0..=10).collect(),
            horizontal_offset: 0,
            prefix_width: 0,
            source_start: 0,
        },
    ));
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 5, 20, 1),
        target: HitTarget::Focus(Focus::Results),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 5),
            &ui,
            &app,
        ),
        Some(Action::BeginMouseInputSelection { target, cursor: 1 })
    );
    assert!(matches!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 15, 5),
            &ui,
            &app,
        ),
        Some(Action::UpdateMouseInputSelection { .. })
    ));
    assert!(matches!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 15, 5),
            &ui,
            &app,
        ),
        Some(Action::CompleteMouseInputSelection { .. })
    ));
}

#[test]
fn mouse_down_drag_up_routes_single_line_overlay_inputs() {
    let cases = [
        (
            InputSelectionTarget::ConsoleManagerSearch,
            HitTarget::SqlEditorListSearch,
        ),
        (
            InputSelectionTarget::ConsoleManagerRename,
            HitTarget::SqlEditorListRename,
        ),
        (InputSelectionTarget::HelpSearch, HitTarget::HelpSearch),
        (
            InputSelectionTarget::ProfileGroupName,
            HitTarget::ProfileGroupName,
        ),
    ];

    for (target, hit_target) in cases {
        let app = App::new(Vec::new());
        let mut ui = UiState::new();
        ui.input_selection_targets.push((
            target.clone(),
            InputHitMap {
                area: Rect::new(10, 5, 20, 1),
                source_to_display_cells: (0..=8).collect(),
                horizontal_offset: 0,
                prefix_width: 0,
                source_start: 0,
            },
        ));
        ui.hit_regions.push(HitRegion {
            area: Rect::new(10, 5, 20, 1),
            target: hit_target,
        });

        assert_eq!(
            map_mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 11, 5),
                &ui,
                &app,
            ),
            Some(Action::BeginMouseInputSelection { target, cursor: 1 })
        );
        assert!(matches!(
            map_mouse(
                mouse(MouseEventKind::Drag(MouseButton::Left), 15, 5),
                &ui,
                &app,
            ),
            Some(Action::UpdateMouseInputSelection { .. })
        ));
        assert!(matches!(
            map_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), 15, 5),
                &ui,
                &app,
            ),
            Some(Action::CompleteMouseInputSelection { .. })
        ));
    }
}

#[test]
fn mouse_click_selects_the_text_target_at_the_pointer() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let sql_id = Uuid::new_v4();
    let output_id = Uuid::new_v4();
    let mut sql_target = text_target(sql_id);
    sql_target.hit_maps[0].area = Rect::new(10, 5, 20, 1);
    let mut output_target = text_target(output_id);
    output_target.hit_maps[0].area = Rect::new(10, 10, 20, 1);
    ui.text_selection_targets.push(sql_target);
    ui.text_selection_targets.push(output_target);
    ui.hit_regions.push(HitRegion {
        area: Rect::new(0, 0, 40, 20),
        target: HitTarget::Focus(Focus::Results),
    });

    let action = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 11, 10),
        &ui,
        &app,
    );

    assert_eq!(
        action,
        Some(Action::SetEditorMouseCursor {
            session_id: output_id,
            position: lazydb::model::editor::EditorPosition { line: 0, column: 1 },
            revision: 0,
        })
    );
}

#[test]
fn text_drag_keeps_the_starting_session_when_pointer_crosses_panes() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let sql_id = Uuid::new_v4();
    let output_id = Uuid::new_v4();
    let mut sql_target = text_target(sql_id);
    sql_target.hit_maps[0].area = Rect::new(10, 5, 20, 1);
    let mut output_target = text_target(output_id);
    output_target.hit_maps[0].area = Rect::new(10, 10, 20, 1);
    ui.text_selection_targets.push(sql_target);
    ui.text_selection_targets.push(output_target);
    ui.hit_regions.push(HitRegion {
        area: Rect::new(0, 0, 40, 20),
        target: HitTarget::Focus(Focus::Results),
    });

    assert!(matches!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 10),
            &ui,
            &app,
        ),
        Some(Action::SetEditorMouseCursor { session_id, .. }) if session_id == output_id
    ));
    let action = map_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 11, 5),
        &ui,
        &app,
    );

    assert_eq!(
        action,
        Some(Action::ReadOnlyEditorScroll {
            session_id: output_id,
            rows: -4,
            columns: 0
        })
    );
    assert_eq!(ui.text_gesture.borrow().unwrap().session_id, output_id);
}

#[test]
fn text_mouse_gesture_captures_revision_and_positions() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let session_id = Uuid::new_v4();
    ui.text_selection_targets.push(text_target(session_id));
    ui.text_gesture.replace(Some(TextGesture {
        session_id,
        source: TextGestureSource::Editor,
        start: TextPosition { line: 0, column: 1 },
        end: TextPosition { line: 0, column: 4 },
        revision: 7,
        has_dragged: true,
    }));
    ui.mouse_gesture
        .replace(Some(lazydb::ui::text_selection::GestureOwner::Text));
    let action = map_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 14, 5),
        &ui,
        &app,
    );
    assert!(matches!(
        action,
        Some(Action::CompleteMouseTextSelection {
            source: TextGestureSource::Editor,
            session_id: id,
            start: lazydb::model::editor::EditorPosition { line: 0, column: 1 },
            end: lazydb::model::editor::EditorPosition { line: 0, column: 4 },
            revision: 7,
        }) if id == session_id
    ));
    assert!(ui.mouse_gesture.borrow().is_none());
    assert!(ui.text_gesture.borrow().is_none());
}

#[test]
fn text_gesture_tracks_effective_source_movement() {
    let ui = UiState::new();
    let session_id = Uuid::new_v4();
    assert!(ui.begin_text_gesture(TextGesture {
        session_id,
        source: TextGestureSource::Editor,
        start: TextPosition { line: 0, column: 1 },
        end: TextPosition { line: 0, column: 1 },
        revision: 7,
        has_dragged: false,
    }));

    assert!(ui.update_text_gesture(TextPosition { line: 0, column: 1 }));
    assert!(!ui.text_gesture.borrow().unwrap().has_dragged);
    assert!(ui.update_text_gesture(TextPosition { line: 0, column: 4 }));
    assert!(ui.text_gesture.borrow().unwrap().has_dragged);
    assert!(ui.update_text_gesture(TextPosition { line: 0, column: 1 }));
    assert!(ui.text_gesture.borrow().unwrap().has_dragged);
}

#[test]
fn clicking_text_without_drag_does_not_copy_or_leave_a_gesture() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let session_id = Uuid::new_v4();
    ui.text_selection_targets.push(text_target(session_id));
    ui.hit_regions.push(HitRegion {
        area: Rect::new(0, 0, 40, 20),
        target: HitTarget::Focus(Focus::Editor),
    });

    assert!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 5),
            &ui,
            &app
        )
        .is_some()
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 11, 5),
            &ui,
            &app
        ),
        None
    );
    assert!(ui.mouse_gesture.borrow().is_none());
    assert!(ui.text_gesture.borrow().is_none());
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 11, 5),
            &ui,
            &app
        ),
        None
    );
}

#[test]
fn releasing_after_text_context_changes_cancels_without_copy_action() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    let session_id = Uuid::new_v4();
    ui.text_selection_targets.push(text_target(session_id));
    ui.text_gesture.replace(Some(TextGesture {
        session_id,
        source: TextGestureSource::Editor,
        start: TextPosition { line: 0, column: 1 },
        end: TextPosition { line: 0, column: 4 },
        revision: 7,
        has_dragged: true,
    }));
    ui.mouse_gesture
        .replace(Some(lazydb::ui::text_selection::GestureOwner::Text));
    ui.text_selection_targets.clear();
    ui.text_selection_targets.push(text_target(Uuid::new_v4()));

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 14, 5),
            &ui,
            &app
        ),
        None
    );
    assert!(ui.mouse_gesture.borrow().is_none());
    assert!(ui.text_gesture.borrow().is_none());
}

#[test]
fn overlay_hit_target_takes_precedence_over_underlying_text_selection() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::TargetSelector {
        candidates: Vec::new(),
        selected: 0,
        console_id: None,
        execution: None,
    });
    let mut ui = UiState::new();
    let session_id = Uuid::new_v4();
    ui.text_selection_targets.push(text_target(session_id));
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(10, 5, 20, 1),
            target: HitTarget::Focus(Focus::Editor),
        },
        HitRegion {
            area: Rect::new(10, 5, 20, 1),
            target: HitTarget::TargetSelectorCancel,
        },
    ]);

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 12, 5),
            &ui,
            &app,
        ),
        Some(Action::CancelTargetSelector)
    );
    assert!(ui.mouse_gesture.borrow().is_none());
}

#[test]
fn target_selector_rows_and_cancel_map_to_selection_actions() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::TargetSelector {
        candidates: Vec::new(),
        selected: 0,
        console_id: None,
        execution: None,
    });
    let mut ui = UiState::new();
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(10, 5, 20, 1),
            target: HitTarget::TargetSelectorRow(2),
        },
        HitRegion {
            area: Rect::new(10, 7, 20, 1),
            target: HitTarget::TargetSelectorCancel,
        },
    ]);

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 12, 5),
            &ui,
            &app
        ),
        Some(Action::SelectTargetSelector(2))
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 12, 7),
            &ui,
            &app
        ),
        Some(Action::CancelTargetSelector)
    );
}

#[test]
fn rendered_editor_header_maps_target_and_transaction_clicks() {
    let profile = import_connection_url("sqlite::memory:", Some("header-clicks"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation: 1,
        server: ServerInfo {
            kind: DatabaseKind::Sqlite,
            version: "3.50.0".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut ui_state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui_state))
        .unwrap();

    assert!(
        !ui_state
            .hit_regions
            .iter()
            .any(|region| { matches!(region.target, HitTarget::OpenTextDetail(_)) })
    );
}

#[test]
fn rendered_transaction_menu_rows_map_to_actions() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::TransactionMenu { selected: 0 });
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut ui_state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui_state))
        .unwrap();

    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::TransactionMenuItem(0),
        Action::SelectTransactionMenu(0),
    );
    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::TransactionMenuCancel,
        Action::CancelTransactionMenu,
    );
}

#[test]
fn rendered_transaction_confirmation_buttons_map_to_safe_actions() {
    let mut app = App::new(Vec::new());
    app.active_console_mut().transaction_mode = lazydb::model::transaction::TransactionMode::Manual;
    app.active_console_mut().transaction_state =
        lazydb::model::transaction::TransactionState::Active;
    let (console_id, transaction_generation) = {
        let console = app.active_console();
        (console.id, console.transaction_generation)
    };
    app.overlay = Some(Overlay::TransactionExitConfirm {
        prompt: lazydb::model::transaction::DeferredTransactionPrompt {
            target: lazydb::model::transaction::DeferredTransactionTarget::Console(console_id),
            transaction_generation,
            intent: lazydb::model::transaction::DeferredIntent::Quit,
        },
        choice: lazydb::model::transaction::TransactionExitChoice::Rollback,
    });
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut ui_state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui_state))
        .unwrap();

    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::TransactionExitChoice(
            lazydb::model::transaction::TransactionExitChoice::Rollback,
        ),
        Action::ConfirmTransactionExitChoice(
            lazydb::model::transaction::TransactionExitChoice::Rollback,
        ),
    );
    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::TransactionExitCancel,
        Action::CancelTransactionExit,
    );
}

#[test]
fn selecting_target_selector_row_confirms_on_click() {
    let target = lazydb::model::execution_target::ExecutionTarget {
        profile_id: Uuid::nil(),
        database: "db".into(),
        schema: Some("public".into()),
    };
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::TargetSelector {
        candidates: vec![lazydb::model::workspace::TargetSelectorCandidate::Target(
            target,
        )],
        selected: 0,
        console_id: None,
        execution: None,
    });

    app.update(Action::SelectTargetSelector(0));

    assert!(app.overlay.is_none());
}

#[test]
fn idle_transaction_header_click_toggles_mode_without_opening_menu() {
    let profile = import_connection_url("sqlite::memory:", Some("transaction-click"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile.clone()]);
    app.update(Action::NewConsole);
    let generation = match app
        .update(Action::RequestProfileConnect {
            profile_id: profile.id,
        })
        .as_slice()
    {
        [lazydb::action::Command::Connect { generation, .. }] => *generation,
        commands => panic!("unexpected commands: {commands:?}"),
    };
    app.update(Action::ConnectionSucceeded {
        profile_id: profile.id,
        generation,
        server: ServerInfo {
            kind: DatabaseKind::Sqlite,
            version: "3.50.0".into(),
            database: ":memory:".into(),
            current_user: None,
        },
        mutation_capabilities: Default::default(),
    });

    app.update(Action::ActivateEditorTransaction);

    assert_eq!(
        app.active_console().transaction_mode,
        lazydb::model::transaction::TransactionMode::Manual
    );
    assert!(app.overlay.is_none());
}

#[test]
fn maps_catalog_editor_form_field_clicks_to_typed_focus_actions() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditor);
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 5, 20, 1),
        target: HitTarget::CatalogEditorFormField(
            lazydb::model::catalog_editor::CatalogFormFocus::Query,
        ),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 12, 5),
            &ui,
            &app,
        ),
        Some(Action::CatalogEditorFocusFormField(
            lazydb::model::catalog_editor::CatalogFormFocus::Query,
        ))
    );
}

#[test]
fn rendered_catalog_editor_table_regions_map_to_column_actions() {
    let profile = import_connection_url(":memory:", Some("test"))
        .unwrap()
        .profile;
    let schema = CatalogId::new(profile.id, CatalogKind::Schema, ["app", "public"]);
    let mut editor = lazydb::model::catalog_editor::CatalogEditorState::new(
        CatalogMutationMode::Create,
        CatalogMutationAnchor::Group {
            schema,
            group: lazydb::db::catalog::ObjectGroup::Tables,
        },
        1,
        Vec::new(),
    );
    assert!(editor.select_object_type(CatalogObjectType::Catalog(CatalogKind::Table)));
    let mut app = App::new(vec![profile]);
    app.overlay = Some(Overlay::CatalogEditor);
    app.catalog_editor = Some(editor);
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut ui_state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui_state))
        .unwrap();

    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::CatalogEditorTableColumn(0),
        Action::CatalogEditorSelectTableColumn(0),
    );
    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::CatalogEditorAddTableColumn,
        Action::CatalogEditorAddTableColumn,
    );
}

#[test]
fn row_scoped_catalog_column_actions_map_their_stable_row_id() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditor);
    let row_id = Uuid::new_v4();
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 5, 4, 1),
        target: HitTarget::CatalogEditorRemoveTableColumnRow(row_id),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 11, 5),
            &ui,
            &app,
        ),
        Some(Action::CatalogEditorRemoveTableColumnRow(row_id))
    );
}

#[test]
fn compact_catalog_editor_registers_cancel_action_region() {
    let mut editor = lazydb::model::catalog_editor::CatalogEditorState::new(
        CatalogMutationMode::Create,
        CatalogMutationAnchor::Group {
            schema: CatalogId::new(Uuid::nil(), CatalogKind::Schema, ["app", "public"]),
            group: ObjectGroup::Tables,
        },
        0,
        Vec::new(),
    );
    assert!(editor.select_object_type(CatalogObjectType::Catalog(CatalogKind::Table)));
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditor);
    app.catalog_editor = Some(editor);
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(56, 16)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    assert_click_maps(
        &state,
        &app,
        &HitTarget::CatalogEditorCancel,
        Action::CatalogEditorCancel,
    );
}

#[test]
fn table_details_name_and_type_clicks_focus_their_own_fields() {
    let mut editor = lazydb::model::catalog_editor::CatalogEditorState::new(
        CatalogMutationMode::Create,
        CatalogMutationAnchor::Group {
            schema: CatalogId::new(Uuid::nil(), CatalogKind::Schema, ["app", "public"]),
            group: ObjectGroup::Tables,
        },
        0,
        Vec::new(),
    );
    assert!(editor.select_object_type(CatalogObjectType::Catalog(CatalogKind::Table)));
    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = editor.draft.as_mut() {
        draft.begin_edit_selected_column();
    }
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditor);
    app.catalog_editor = Some(editor);
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(56, 16)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    let name = HitTarget::CatalogEditorTableField(
        lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
            lazydb::model::catalog_editor::TableColumnField::Name,
        ),
    );
    let type_ = HitTarget::CatalogEditorTableField(
        lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
            lazydb::model::catalog_editor::TableColumnField::Type,
        ),
    );
    let type_region = state
        .hit_regions
        .iter()
        .find(|region| region.target == type_)
        .unwrap();
    let name_region = state
        .hit_regions
        .iter()
        .find(|region| region.target == name)
        .unwrap();
    assert_ne!(name_region.area.y, type_region.area.y);
    assert_eq!(
        map_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                name_region.area.x,
                name_region.area.y,
            ),
            &state,
            &app,
        ),
        Some(Action::CatalogEditorFocusTableField(
            lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
                lazydb::model::catalog_editor::TableColumnField::Name,
            ),
        ))
    );
    assert_eq!(
        map_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                type_region.area.x,
                type_region.area.y,
            ),
            &state,
            &app,
        ),
        Some(Action::CatalogEditorFocusTableField(
            lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
                lazydb::model::catalog_editor::TableColumnField::Type,
            ),
        ))
    );
}

#[test]
fn column_details_modal_controls_map_to_confirm_and_cancel() {
    let mut editor = lazydb::model::catalog_editor::CatalogEditorState::new(
        CatalogMutationMode::Create,
        CatalogMutationAnchor::Group {
            schema: CatalogId::new(Uuid::nil(), CatalogKind::Schema, ["app", "public"]),
            group: ObjectGroup::Tables,
        },
        0,
        Vec::new(),
    );
    assert!(editor.select_object_type(CatalogObjectType::Catalog(CatalogKind::Table)));
    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = editor.draft.as_mut() {
        draft.begin_edit_selected_column();
    }
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditor);
    app.catalog_editor = Some(editor);
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    assert_click_maps(
        &state,
        &app,
        &HitTarget::CatalogEditorColumnDetailsConfirm,
        Action::CatalogEditorConfirmTableColumnDetails,
    );
    assert_click_maps(
        &state,
        &app,
        &HitTarget::CatalogEditorColumnDetailsCancel,
        Action::CatalogEditorCancelTableColumnDetails,
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 10, 10),
            &state,
            &app,
        ),
        None
    );
}

#[test]
fn constraint_details_modal_fields_and_controls_block_background_hits() {
    use lazydb::db::catalog_mutation::ConstraintDefinitionKind;

    let app = sqlite_table_constraint_app(
        Some(ConstraintDefinitionKind::ForeignKey {
            columns: Vec::new(),
            referenced_schema: String::new(),
            referenced_relation: String::new(),
            referenced_columns: Vec::new(),
            match_type: "SIMPLE".into(),
            on_update: "NO ACTION".into(),
            on_delete: "NO ACTION".into(),
        }),
        0,
    );
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    for field in 0..7 {
        assert_click_maps(
            &state,
            &app,
            &HitTarget::CatalogEditorConstraintDetailsField(field),
            Action::CatalogEditorFocusTableConstraintDetails(field),
        );
    }
    assert_click_maps(
        &state,
        &app,
        &HitTarget::CatalogEditorConstraintDetailsConfirm,
        Action::CatalogEditorConfirmTableConstraintDetails,
    );
    assert_click_maps(
        &state,
        &app,
        &HitTarget::CatalogEditorConstraintDetailsCancel,
        Action::CatalogEditorCancelTableConstraintDetails,
    );

    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorAddTableColumn)
    );
    assert!(state.catalog_input_targets.iter().all(|(target, _)| {
        matches!(
            target,
            lazydb::action::CatalogEditorCursorTarget::ConstraintField(_)
        )
    }));
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 1),
            &state,
            &app,
        ),
        None
    );
}

#[test]
fn table_constraint_strip_keeps_the_selected_chip_mouse_reachable_when_clipped() {
    let mut app = sqlite_table_constraint_app(None, 6);
    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = app
        .catalog_editor
        .as_mut()
        .and_then(|editor| editor.draft.as_mut())
    {
        draft.focus = lazydb::model::catalog_editor::TableEditorFocus::Action(
            lazydb::model::catalog_editor::TableActionField::Constraint(5),
        );
    }
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    assert_click_maps(
        &state,
        &app,
        &HitTarget::CatalogEditorEditTableConstraint(5),
        Action::CatalogEditorEditTableConstraint(5),
    );
    assert_click_maps(
        &state,
        &app,
        &HitTarget::CatalogEditorRemoveTableConstraint(5),
        Action::CatalogEditorRemoveTableConstraint(5),
    );
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| region.target == HitTarget::CatalogEditorEditTableConstraint(0))
    );
}

fn sqlite_table_constraint_app(
    open: Option<lazydb::db::catalog_mutation::ConstraintDefinitionKind>,
    accepted: usize,
) -> App {
    use lazydb::db::catalog_mutation::ConstraintDefinitionKind;

    let mut editor = lazydb::model::catalog_editor::CatalogEditorState::new(
        CatalogMutationMode::Create,
        CatalogMutationAnchor::Group {
            schema: CatalogId::new(Uuid::nil(), CatalogKind::Schema, ["app", "main"]),
            group: ObjectGroup::Tables,
        },
        0,
        Vec::new(),
    );
    assert!(editor.select_object_type(CatalogObjectType::Catalog(CatalogKind::Table)));
    let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = editor.draft.as_mut()
    else {
        panic!("table draft expected");
    };
    draft.database_kind = DatabaseKind::Sqlite;
    draft.schema = "main".into();
    draft.name = "items".into();
    draft.columns[0].name = "id".into();
    for index in 0..accepted {
        let kind = match index % 4 {
            0 => ConstraintDefinitionKind::PrimaryKey {
                columns: Vec::new(),
            },
            1 => ConstraintDefinitionKind::Unique {
                columns: Vec::new(),
            },
            2 => ConstraintDefinitionKind::Check {
                expression: String::new(),
                no_inherit: false,
            },
            _ => ConstraintDefinitionKind::ForeignKey {
                columns: Vec::new(),
                referenced_schema: String::new(),
                referenced_relation: String::new(),
                referenced_columns: Vec::new(),
                match_type: "SIMPLE".into(),
                on_update: "NO ACTION".into(),
                on_delete: "NO ACTION".into(),
            },
        };
        draft
            .table_constraints
            .push(lazydb::model::catalog_editor::ConstraintDraft::new(
                kind, "main", "items",
            ));
    }
    if let Some(kind) = open {
        assert!(draft.begin_new_table_constraint(kind).is_ok());
    }

    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::CatalogEditor);
    app.catalog_editor = Some(editor);
    app
}

#[test]
fn rendered_table_sections_and_controls_map_to_layered_focus_actions() {
    let profile = import_connection_url(":memory:", Some("test"))
        .unwrap()
        .profile;
    let schema = CatalogId::new(profile.id, CatalogKind::Schema, ["app", "public"]);
    let mut editor = lazydb::model::catalog_editor::CatalogEditorState::new(
        CatalogMutationMode::Create,
        CatalogMutationAnchor::Group {
            schema,
            group: lazydb::db::catalog::ObjectGroup::Tables,
        },
        1,
        Vec::new(),
    );
    assert!(editor.select_object_type(CatalogObjectType::Catalog(CatalogKind::Table)));
    if let Some(lazydb::model::catalog_editor::CatalogDraft::Table(draft)) = editor.draft.as_mut() {
        draft.begin_edit_selected_column();
    }
    let mut app = App::new(vec![profile]);
    app.overlay = Some(Overlay::CatalogEditor);
    app.catalog_editor = Some(editor);
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    for (focus, action) in [
        (
            lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
                lazydb::model::catalog_editor::TableColumnField::Nullable,
            ),
            Action::CatalogEditorFocusTableField(
                lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
                    lazydb::model::catalog_editor::TableColumnField::Nullable,
                ),
            ),
        ),
        (
            lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
                lazydb::model::catalog_editor::TableColumnField::Identity,
            ),
            Action::CatalogEditorFocusTableField(
                lazydb::model::catalog_editor::TableEditorFocus::ColumnDetails(
                    lazydb::model::catalog_editor::TableColumnField::Identity,
                ),
            ),
        ),
    ] {
        assert_click_maps(
            &state,
            &app,
            &HitTarget::CatalogEditorTableField(focus),
            action,
        );
    }
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 10, 10),
            &state,
            &app,
        ),
        None
    );
}

#[test]
fn maps_tabs_tree_rows_and_result_cells_from_rendered_hit_regions() {
    let mut app = App::new(Vec::new());
    app.update(Action::NewConsole);
    let connection_id = Uuid::new_v4();
    app.connection.profile_id = Some(connection_id);
    app.connection.generation = 1;
    app.connection.status = lazydb::model::workspace::ConnectionStatus::Connected;
    let database = CatalogEntry::database(
        CatalogId::new(connection_id, CatalogKind::Database, ["demo"]),
        QualifiedName {
            database: Some("demo".into()),
            schema: None,
            object: "demo".into(),
        },
        "database",
        OptionalMetadata::Supported(None),
        true,
    )
    .unwrap();
    app.explorer.normalized.add_profile(connection_id);
    app.explorer
        .normalized
        .profiles
        .get_mut(&connection_id)
        .unwrap()
        .catalog
        .insert(database)
        .unwrap();
    app.explorer.rebuild_projection(connection_id);
    let tab_id = app.active_console().id;
    let generation = app.active_console().generation;
    app.update(Action::QueryFinished {
        tab_id,
        generation,
        connection: app.connection.active_identity().unwrap(),
        outcome: QueryOutcome {
            result_sets: vec![ResultSet {
                columns: vec![ColumnMeta {
                    name: "id".into(),
                    type_name: "INTEGER".into(),
                }],
                rows: vec![vec![CellValue::Integer(1)]],
                affected_rows: 0,
            }],
            stats: QueryStats::new(Duration::ZERO, Duration::ZERO, 1),
        },
    });

    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut ui_state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui_state))
        .unwrap();

    assert_click_maps(&ui_state, &app, &HitTarget::Tab(0), Action::ActivateTab(0));
    let row_id = lazydb::model::explorer::ExplorerNodeId::Catalog(CatalogId::new(
        connection_id,
        CatalogKind::Database,
        ["demo"],
    ));
    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::ExplorerRow(row_id.clone()),
        Action::ExplorerSelect(row_id.clone()),
    );
    let action = click_action(&ui_state, &app, &HitTarget::ExplorerRow(row_id));
    app.update(action);
    assert_eq!(
        app.explorer.selected_id(),
        Some(&lazydb::model::explorer::ExplorerNodeId::Catalog(
            CatalogId::new(connection_id, CatalogKind::Database, ["demo"]),
        ))
    );
    assert_click_maps(
        &ui_state,
        &app,
        &HitTarget::ResultCell { row: 0, column: 0 },
        Action::GridSelect { row: 0, column: 0 },
    );

    assert!(matches!(
        app.update(Action::NewConsole).as_slice(),
        [Command::PersistWorkspace { .. }]
    ));
}

#[test]
fn rendered_connection_suffix_tab_label_maps_mouse_click_to_activation() {
    let profile = lazydb::profile::import_connection_url("sqlite::memory:", Some("warehouse"))
        .unwrap()
        .profile;
    let mut app = App::new(Vec::new());
    app.update(Action::NewConsole);
    app.profiles.push(profile.clone());
    let tab_id = app.active_console().id;
    app.active_console_mut().name = "分析".into();
    app.active_console_mut().execution_target =
        Some(lazydb::model::execution_target::ExecutionTarget::from_profile(&profile));
    app.update(Action::NewConsole);
    let expected_index = app.tabs.iter().position(|tab| tab.id() == tab_id).unwrap();

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut ui_state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut ui_state))
        .unwrap();
    let tab_region = ui_state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::Tab(expected_index))
        .expect("rendered tab label hitbox");
    let click = mouse(
        MouseEventKind::Down(MouseButton::Left),
        tab_region.area.right().saturating_sub(1),
        tab_region.area.y,
    );

    assert_eq!(
        map_mouse(click, &ui_state, &app),
        Some(Action::ActivateTab(expected_index))
    );
}

#[test]
fn workspace_tab_overflow_arrows_activate_adjacent_hidden_tabs() {
    let mut app = App::new(Vec::new());
    app.tabs.clear();
    for name in ["alpha-tab", "bravo-tab", "charlie-tab", "delta-active"] {
        app.tabs.push(lazydb::model::tab::WorkspaceTab::Sql(
            lazydb::model::tab::ConsoleTab::new(name),
        ));
    }
    app.active_tab = 0;
    let backend = TestBackend::new(56, 20);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();

    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert_click_maps(
        &state,
        &app,
        &HitTarget::TabScrollRight(2),
        Action::ActivateTab(2),
    );

    app.active_tab = 3;
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert_click_maps(
        &state,
        &app,
        &HitTarget::TabScrollLeft(1),
        Action::ActivateTab(1),
    );
}

#[test]
fn maps_profile_group_options_and_buttons_to_semantic_actions() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(2, 2, 10, 1),
        target: HitTarget::ProfileGroupOption(2),
    });
    ui.hit_regions.push(HitRegion {
        area: Rect::new(2, 3, 10, 1),
        target: HitTarget::ProfileGroupConfirm,
    });
    ui.hit_regions.push(HitRegion {
        area: Rect::new(2, 4, 10, 1),
        target: HitTarget::ProfileGroupCancel,
    });
    assert_eq!(
        click_action(&ui, &app, &HitTarget::ProfileGroupOption(2)),
        Action::ProfileGroupSelect(2)
    );
    assert_eq!(
        click_action(&ui, &app, &HitTarget::ProfileGroupConfirm),
        Action::ProfileGroupConfirm
    );
    assert_eq!(
        click_action(&ui, &app, &HitTarget::ProfileGroupCancel),
        Action::ProfileGroupCancel
    );
}

#[test]
fn maps_explorer_add_options_to_selection_actions() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(2, 2, 20, 1),
        target: HitTarget::ExplorerAddOption(3),
    });
    assert_eq!(
        click_action(&ui, &app, &HitTarget::ExplorerAddOption(3)),
        Action::ExplorerAddSelect(3)
    );
}

#[test]
fn relation_view_and_retry_hit_targets_emit_semantic_actions() {
    let mut app = App::new(Vec::new());
    app.tabs.push(lazydb::model::tab::WorkspaceTab::Relation(
        lazydb::model::relation::RelationTab::new("users"),
    ));
    app.active_tab = 1;
    app.focus = Focus::Explorer;
    let mut ui = UiState::new();
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(1, 1, 6, 1),
            target: HitTarget::RelationView(lazydb::model::relation::RelationView::Data),
        },
        HitRegion {
            area: Rect::new(1, 2, 12, 1),
            target: HitTarget::RelationRetry,
        },
    ]);

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 1),
            &ui,
            &app
        ),
        Some(Action::SetRelationView(
            lazydb::model::relation::RelationView::Data
        ))
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 2),
            &ui,
            &app
        ),
        Some(Action::RefreshActiveRelation)
    );
}

#[test]
fn result_view_tabs_emit_explicit_view_actions() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(1, 1, 6, 1),
            target: HitTarget::ResultView(lazydb::model::tab::ResultView::Data),
        },
        HitRegion {
            area: Rect::new(8, 1, 8, 1),
            target: HitTarget::ResultView(lazydb::model::tab::ResultView::Output),
        },
    ]);

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 1),
            &ui,
            &app
        ),
        Some(Action::SetResultView(lazydb::model::tab::ResultView::Data))
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 8, 1),
            &ui,
            &app
        ),
        Some(Action::SetResultView(
            lazydb::model::tab::ResultView::Output
        ))
    );
}

#[test]
fn relation_result_cell_mouse_action_updates_relation_grid() {
    let mut app = App::new(Vec::new());
    app.tabs.push(lazydb::model::tab::WorkspaceTab::Relation(
        lazydb::model::relation::RelationTab::new("users"),
    ));
    app.active_tab = 1;
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(2, 2, 8, 1),
        target: HitTarget::ResultCell { row: 2, column: 3 },
    });
    let action = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, 2),
        &ui,
        &app,
    );
    assert_eq!(action, Some(Action::GridSelect { row: 2, column: 3 }));
    app.update(action.unwrap());
    assert_eq!(app.focus, Focus::Results);
    let lazydb::model::tab::WorkspaceTab::Relation(tab) = &app.tabs[1] else {
        panic!()
    };
    assert_eq!((tab.grid.selected_row, tab.grid.selected_column), (0, 0));
}

#[test]
fn relation_sort_header_mouse_down_maps_to_cycle_action() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 4, 8, 1),
        target: HitTarget::GridColumnSort(3),
    });
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 12, 4),
            &ui,
            &app,
        ),
        Some(Action::CycleDataColumnSort(3))
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 12, 4),
            &ui,
            &app,
        ),
        None
    );
}

#[test]
fn relation_sort_separator_keeps_resize_priority() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(10, 4, 8, 1),
            target: HitTarget::GridColumnSort(3),
        },
        HitRegion {
            area: Rect::new(18, 4, 1, 1),
            target: HitTarget::RelationColumnResize {
                column: 3,
                width: 8,
            },
        },
    ]);

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 18, 4),
            &ui,
            &app,
        ),
        Some(Action::GridStartColumnResize {
            column: 3,
            width: 8,
        })
    );
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 4, 8, 1),
        target: HitTarget::GridColumnSort(3),
    });
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 12, 4),
            &ui,
            &app,
        ),
        Some(Action::CycleDataColumnSort(3))
    );
}

#[test]
fn relation_pane_background_click_focuses_results() {
    let mut app = App::new(Vec::new());
    app.tabs.push(lazydb::model::tab::WorkspaceTab::Relation(
        lazydb::model::relation::RelationTab::new("users"),
    ));
    app.active_tab = 1;
    app.focus = Focus::Explorer;
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 2, 40, 20),
        target: HitTarget::Focus(Focus::Results),
    });

    let action = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 20, 10),
        &ui,
        &app,
    );

    assert_eq!(action, Some(Action::Focus(Focus::Results)));
    app.update(action.unwrap());
    assert_eq!(app.focus, Focus::Results);
}

#[test]
fn secondary_click_on_profile_or_catalog_row_uses_semantic_edit_action() {
    let profile = import_connection_url(":memory:", Some("root"))
        .unwrap()
        .profile;
    let profile_id = profile.id;
    let app = App::new(vec![profile]);
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(1, 1, 20, 1),
        target: HitTarget::ExplorerRow(ExplorerNodeId::Profile(profile_id)),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), 1, 1),
            &ui,
            &app
        ),
        Some(Action::OpenCatalogEdit)
    );

    let catalog =
        ExplorerNodeId::Catalog(CatalogId::new(profile_id, CatalogKind::Database, ["demo"]));
    ui.hit_regions[0].target = HitTarget::ExplorerRow(catalog);
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Right), 1, 1),
            &ui,
            &app
        ),
        Some(Action::OpenCatalogEdit)
    );
}

#[test]
fn double_click_same_explorer_node_uses_primary_action_without_sleeping() {
    let id = ExplorerNodeId::Profile(Uuid::new_v4());
    let ui = UiState::new();
    let first = Instant::now();
    assert!(!ui.track_explorer_click(&id, first));
    assert!(ui.track_explorer_click(&id, first + Duration::from_millis(499)));
    assert!(!ui.track_explorer_click(&id, first + Duration::from_millis(1000)));
    assert!(!ui.track_explorer_click(
        &ExplorerNodeId::EmptyProfiles,
        first + Duration::from_millis(1001)
    ));
}

#[test]
fn non_explorer_mouse_down_clears_explorer_double_click_tracker() {
    let id = ExplorerNodeId::Profile(Uuid::new_v4());
    let mut ui = UiState::new();
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(1, 1, 10, 1),
            target: HitTarget::ExplorerRow(id.clone()),
        },
        HitRegion {
            area: Rect::new(1, 2, 10, 1),
            target: HitTarget::Tab(0),
        },
    ]);
    let app = App::new(Vec::new());
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 1),
            &ui,
            &app
        ),
        Some(Action::ExplorerSelect(id))
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 2),
            &ui,
            &app
        ),
        Some(Action::ActivateTab(0))
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 1),
            &ui,
            &app
        ),
        Some(Action::ExplorerSelect(ExplorerNodeId::Profile(
            ui.hit_regions
                .first()
                .and_then(|region| match &region.target {
                    HitTarget::ExplorerRow(ExplorerNodeId::Profile(id)) => Some(*id),
                    _ => None,
                })
                .unwrap(),
        )))
    );
}

#[test]
fn maps_profile_fields_toggles_and_buttons() {
    let profiles = ["first", "second", "third"]
        .into_iter()
        .map(|name| {
            import_connection_url(":memory:", Some(name))
                .unwrap()
                .profile
        })
        .collect();
    let mut app = App::new(profiles);
    app.update(Action::OpenProfileManager);
    let mut ui = UiState::new();
    let targets = [
        HitTarget::ProfileField(ProfileField::Name),
        HitTarget::ProfileDriver(DatabaseKind::MySql),
        HitTarget::ProfileToggle(ProfileField::ReadOnly),
        HitTarget::ProfileButton(ProfileButton::Save),
        HitTarget::ProfileButton(ProfileButton::ConfirmDelete),
    ];
    for (row, target) in targets.into_iter().enumerate() {
        ui.hit_regions.push(HitRegion {
            area: Rect::new(2, row as u16 + 2, 12, 1),
            target,
        });
    }
    assert_click_maps(
        &ui,
        &app,
        &HitTarget::ProfileDriver(DatabaseKind::MySql),
        Action::ProfileSelectDriver(DatabaseKind::MySql),
    );
    assert_click_maps(
        &ui,
        &app,
        &HitTarget::ProfileField(ProfileField::Name),
        Action::ProfileFocusField(ProfileField::Name),
    );
    assert_click_maps(
        &ui,
        &app,
        &HitTarget::ProfileToggle(ProfileField::ReadOnly),
        Action::ProfileToggleField(ProfileField::ReadOnly),
    );
    assert_click_maps(
        &ui,
        &app,
        &HitTarget::ProfileButton(ProfileButton::Save),
        Action::ProfileSave { connect: true },
    );
    assert_click_maps(
        &ui,
        &app,
        &HitTarget::ProfileButton(ProfileButton::ConfirmDelete),
        Action::ActivateProfileDelete,
    );
}

#[test]
fn profile_url_mouse_copy_is_redacted_end_to_end() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    app.update(Action::ProfileFocusField(ProfileField::Url));
    app.update(Action::ProfileDeleteToStart);
    app.update(Action::ProfilePaste(
        "postgres://alice:secret@db.example/app?password=query-secret&sslmode=require".into(),
    ));

    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    let (target, map) = state
        .input_selection_targets
        .iter()
        .find(|(target, _)| *target == InputSelectionTarget::ProfileUrl)
        .expect("profile URL input target");
    let start = map.area.x;
    let end = map.area.x.saturating_add(map.area.width.saturating_sub(1));

    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), start, map.area.y),
        &state,
        &app,
    )
    .expect("profile URL mouse down action");
    app.update(down);
    let drag = map_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), end, map.area.y),
        &state,
        &app,
    )
    .expect("profile URL mouse drag action");
    app.update(drag);
    let up = map_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), end, map.area.y),
        &state,
        &app,
    )
    .expect("profile URL mouse up action");
    let commands = app.update(up);

    let Command::WriteClipboard(payload) = commands.first().expect("clipboard command") else {
        panic!("expected clipboard command");
    };
    assert!(
        !payload.text.contains("secret"),
        "copied payload: {}",
        payload.text
    );
    assert!(!payload.text.contains("query-secret"));
    assert!(payload.text.contains("[REDACTED]"));
    let _ = target;
}

#[test]
fn rendered_driver_options_select_exact_kinds_and_are_disabled_while_busy() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let backend = TestBackend::new(120, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut state = UiState::new();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    for kind in [
        DatabaseKind::Postgres,
        DatabaseKind::MySql,
        DatabaseKind::MariaDb,
        DatabaseKind::Oracle,
        DatabaseKind::Sqlite,
    ] {
        assert_click_maps(
            &state,
            &app,
            &HitTarget::ProfileDriver(kind),
            Action::ProfileSelectDriver(kind),
        );
    }

    app.profile_manager.as_mut().unwrap().operation =
        Some(lazydb::model::profile_manager::ProfileOperation::Testing);
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    assert!(
        !state
            .hit_regions
            .iter()
            .any(|region| matches!(region.target, HitTarget::ProfileDriver(_)))
    );
}

#[test]
fn editor_mouse_scroll_is_a_viewport_action() {
    let app = App::new(Vec::new());
    let mut state = UiState::new();
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    let action = map_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 40,
            row: 8,
            modifiers: KeyModifiers::NONE,
        },
        &state,
        &app,
    );
    assert_eq!(
        action,
        Some(Action::EditorScroll {
            rows: 3,
            columns: 0
        })
    );
}

#[test]
fn grid_and_explorer_mouse_wheels_scroll_the_viewport_immediately() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(0, 2, 20, 20),
            target: HitTarget::Focus(Focus::Explorer),
        },
        HitRegion {
            area: Rect::new(20, 2, 60, 20),
            target: HitTarget::Focus(Focus::Results),
        },
    ]);

    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollDown, 10, 10), &ui, &app),
        Some(Action::ExplorerScrollNodes {
            direction: 1,
            amount: ExplorerScrollAmount::Lines(3),
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollUp, 10, 10), &ui, &app),
        Some(Action::ExplorerScrollNodes {
            direction: -1,
            amount: ExplorerScrollAmount::Lines(3),
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollDown, 40, 10), &ui, &app),
        Some(Action::GridScrollRows {
            direction: 1,
            amount: GridScrollAmount::Lines(3),
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollUp, 40, 10), &ui, &app),
        Some(Action::GridScrollRows {
            direction: -1,
            amount: GridScrollAmount::Lines(3),
        })
    );
}

#[test]
fn editor_horizontal_mouse_scroll_is_a_viewport_action() {
    let app = App::new(Vec::new());
    let mut state = UiState::new();
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();

    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollLeft, 40, 8), &state, &app),
        Some(Action::EditorScroll {
            rows: 0,
            columns: -3
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollRight, 40, 8), &state, &app),
        Some(Action::EditorScroll {
            rows: 0,
            columns: 3
        })
    );
}

#[test]
fn result_horizontal_mouse_scroll_moves_the_grid_viewport() {
    let mut app = App::new(Vec::new());
    app.focus = Focus::Explorer;
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(10, 2, 40, 20),
        target: HitTarget::Focus(Focus::Results),
    });
    ui.grid_horizontal_scroll = Some(lazydb::ui::GridHorizontalScrollTargets {
        left: lazydb::ui::GridHorizontalScrollTarget {
            offset: 0,
            first_visible: 0,
            last_visible: 2,
        },
        right: lazydb::ui::GridHorizontalScrollTarget {
            offset: 1,
            first_visible: 1,
            last_visible: 3,
        },
    });

    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollLeft, 20, 10), &ui, &app),
        Some(Action::GridScrollColumns {
            offset: 0,
            first_visible: 0,
            last_visible: 2,
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollRight, 20, 10), &ui, &app),
        Some(Action::GridScrollColumns {
            offset: 1,
            first_visible: 1,
            last_visible: 3,
        })
    );
}

#[test]
fn ddl_view_mouse_scroll_is_vertical_ddl_scroll() {
    let mut app = App::new(Vec::new());
    app.tabs.push(lazydb::model::tab::WorkspaceTab::Relation(
        lazydb::model::relation::RelationTab::new("users"),
    ));
    app.active_tab = 1;
    app.focus = Focus::Results;
    app.update(Action::SetRelationView(
        lazydb::model::relation::RelationView::Ddl,
    ));
    let ui = UiState::new();
    let session_id = match app.tabs.get(app.active_tab) {
        Some(lazydb::model::tab::WorkspaceTab::Relation(tab)) => tab.ddl_editor_id,
        _ => panic!("expected relation tab"),
    };

    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollDown, 40, 8), &ui, &app),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: 3,
            columns: 0
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollUp, 40, 8), &ui, &app),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: -3,
            columns: 0
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollLeft, 40, 8), &ui, &app),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: 0,
            columns: -3
        })
    );
    assert_eq!(
        map_mouse(mouse(MouseEventKind::ScrollRight, 40, 8), &ui, &app),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: 0,
            columns: 3
        })
    );
}

#[test]
fn help_and_message_overlays_block_background_mouse_input() {
    let mut app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.extend([HitRegion {
        area: Rect::new(0, 1, 10, 4),
        target: HitTarget::ResultCell { row: 0, column: 0 },
    }]);

    for overlay in [
        Overlay::Help(lazydb::help::HelpState::new(
            lazydb::help::ShortcutContext::EditorNormal,
            lazydb::help::ShortcutCapabilities::default(),
        )),
        Overlay::Message {
            title: "Notice".into(),
            body: "Body".into(),
        },
    ] {
        app.overlay = Some(overlay);
        assert_eq!(
            map_mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
                &ui,
                &app,
            ),
            None
        );
        assert_eq!(
            map_mouse(mouse(MouseEventKind::ScrollDown, 0, 1), &ui, &app),
            None
        );
        assert_eq!(
            map_mouse(mouse(MouseEventKind::ScrollRight, 0, 1), &ui, &app),
            None
        );
    }
}

#[test]
fn readonly_detail_target_wins_over_background_and_opens_from_help() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::Help(lazydb::help::HelpState::new(
        lazydb::help::ShortcutContext::EditorNormal,
        lazydb::help::ShortcutCapabilities::default(),
    )));
    let mut ui = UiState::new();
    ui.hit_regions.extend([HitRegion {
        area: Rect::new(0, 0, 20, 1),
        target: HitTarget::OpenTextDetail(lazydb::model::text_detail::TextDetailRequest::new(
            "Help",
            Uuid::nil(),
            0,
            "Ctrl-C close",
            "Ctrl-C close",
            None,
        )),
    }]);

    assert!(matches!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 4, 0),
            &ui,
            &app
        ),
        Some(Action::OpenTextDetail(_))
    ));
}

#[test]
fn rendered_help_rows_select_without_opening_readonly_detail() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::Help(lazydb::help::HelpState::new(
        lazydb::help::ShortcutContext::EditorNormal,
        lazydb::help::ShortcutCapabilities::default(),
    )));
    let mut state = UiState::new();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| ui::render_with_state(frame, &app, &mut state))
        .unwrap();
    let region = state
        .hit_regions
        .iter()
        .find(|region| matches!(region.target, HitTarget::HelpItem(_)))
        .expect("help row region");

    assert!(matches!(
        map_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                region.area.x,
                region.area.y,
            ),
            &state,
            &app,
        ),
        Some(Action::HelpSelect(_))
    ));
}

#[test]
fn readonly_detail_targets_do_not_enable_password_form_selection() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenProfileManager);
    let (output, state) = {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut state = UiState::new();
        terminal
            .draw(|frame| ui::render_with_state(frame, &app, &mut state))
            .unwrap();
        (terminal.backend().to_string(), state)
    };

    assert!(output.contains("Password"));
    let password = state
        .hit_regions
        .iter()
        .find(|region| region.target == HitTarget::ProfileField(ProfileField::Password))
        .expect("password field region");
    assert_eq!(
        map_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                password.area.x,
                password.area.y,
            ),
            &state,
            &app,
        ),
        Some(Action::ProfileFocusField(ProfileField::Password))
    );
}

#[test]
fn footer_update_target_uses_visible_version_width() {
    for (name, expected_width) in [("数据库", 6), ("ｶﾞ", 2), ("\u{7}", 6)] {
        let profile = import_connection_url(":memory:", Some(name))
            .unwrap()
            .profile;
        let app = App::new(vec![profile]);
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut ui_state = UiState::new();
        terminal
            .draw(|frame| ui::render_with_state(frame, &app, &mut ui_state))
            .unwrap();

        let region = ui_state
            .hit_regions
            .iter()
            .find(|region| region.target == HitTarget::UpdateCenter)
            .unwrap();
        assert!(region.area.width >= expected_width, "{name}");
    }
}

#[test]
fn horizontal_scrollbar_track_click_sets_page_offset() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(20, 10, 8, 1),
        target: HitTarget::GridScrollbarPage {
            axis: lazydb::ui::GridScrollAxis::Horizontal,
            offset: 6,
        },
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 22, 10),
            &ui,
            &app,
        ),
        Some(Action::GridSetColumnOffset { offset: 6 })
    );
}

#[test]
fn pagination_mouse_targets_emit_page_actions_and_open_size_selector() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.extend([
        HitRegion {
            area: Rect::new(1, 1, 2, 1),
            target: HitTarget::ResultFirstPage,
        },
        HitRegion {
            area: Rect::new(4, 1, 1, 1),
            target: HitTarget::ResultPageSize,
        },
        HitRegion {
            area: Rect::new(6, 1, 1, 1),
            target: HitTarget::ResultNextPage,
        },
    ]);
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 1),
            &ui,
            &app
        ),
        Some(Action::ResultFirstPage)
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 4, 1),
            &ui,
            &app
        ),
        Some(Action::OpenPageSizeSelector { relation: false })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 6, 1),
            &ui,
            &app
        ),
        Some(Action::ResultNextPage)
    );
}

#[test]
fn horizontal_scrollbar_thumb_drag_maps_to_column_offsets() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(12, 10, 4, 1),
        target: HitTarget::GridScrollbarThumb {
            axis: lazydb::ui::GridScrollAxis::Horizontal,
            track_start: 10,
            track_length: 20,
            thumb_start: 12,
            thumb_length: 4,
            offset: 2,
            max_offset: 16,
        },
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 13, 10),
            &ui,
            &app,
        ),
        Some(Action::GridSetColumnOffset { offset: 2 })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 29, 10),
            &ui,
            &app,
        ),
        Some(Action::GridSetColumnOffset { offset: 16 })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 10, 10),
            &ui,
            &app,
        ),
        Some(Action::GridSetColumnOffset { offset: 0 })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 10, 10),
            &ui,
            &app,
        ),
        Some(Action::GridEndColumnResize)
    );
    assert!(ui.grid_scrollbar_drag.borrow().is_none());
}

#[test]
fn vertical_scrollbar_track_click_sets_page_offset() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(20, 10, 1, 4),
        target: HitTarget::GridScrollbarPage {
            axis: lazydb::ui::GridScrollAxis::Vertical,
            offset: 12,
        },
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 20, 11),
            &ui,
            &app,
        ),
        Some(Action::GridSetRowOffset { offset: 12 })
    );
}

#[test]
fn vertical_scrollbar_thumb_drag_maps_to_row_offsets_and_cleans_up() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.hit_regions.push(HitRegion {
        area: Rect::new(20, 12, 1, 4),
        target: HitTarget::GridScrollbarThumb {
            axis: lazydb::ui::GridScrollAxis::Vertical,
            track_start: 10,
            track_length: 20,
            thumb_start: 12,
            thumb_length: 4,
            offset: 2,
            max_offset: 16,
        },
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 20, 13),
            &ui,
            &app,
        ),
        Some(Action::GridSetRowOffset { offset: 2 })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 20, 29),
            &ui,
            &app,
        ),
        Some(Action::GridSetRowOffset { offset: 16 })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 20, 10),
            &ui,
            &app,
        ),
        Some(Action::GridSetRowOffset { offset: 0 })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 20, 10),
            &ui,
            &app,
        ),
        Some(Action::GridEndColumnResize)
    );
    assert!(ui.grid_scrollbar_drag.borrow().is_none());
}

#[test]
fn pane_border_drag_uses_original_pointer_and_size_as_anchor() {
    let mut app = App::new(Vec::new());
    app.update(Action::PaneLayoutChanged(PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: Some(10),
        redis_keys_width: None,
    }));
    let mut ui = UiState::new();
    ui.pane_layout = PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: Some(10),
        redis_keys_width: None,
    };
    ui.hit_regions.push(HitRegion {
        area: Rect::new(39, 3, 1, 20),
        target: HitTarget::PaneResize(PaneSplit::ExplorerWidth),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 39, 10),
            &ui,
            &app,
        ),
        None
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 49, 10),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::ExplorerWidth,
            size: 50,
        })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 59, 10),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::ExplorerWidth,
            size: 60,
        })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 44, 10),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::ExplorerWidth,
            size: 45,
        })
    );
    assert!(ui.pane_resize_drag.borrow().is_some());
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 44, 10),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::ExplorerWidth,
            size: 45,
        })
    );
    assert!(ui.pane_resize_drag.borrow().is_none());
}

#[test]
fn redis_keys_border_drag_uses_horizontal_pointer_and_inner_width() {
    let mut app = App::new(Vec::new());
    app.update(Action::PaneLayoutChanged(PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: Some(10),
        redis_keys_width: Some(28),
    }));
    let mut ui = UiState::new();
    ui.pane_layout = PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: Some(10),
        redis_keys_width: Some(28),
    };
    ui.hit_regions.push(HitRegion {
        area: Rect::new(27, 4, 1, 12),
        target: HitTarget::PaneResize(PaneSplit::RedisKeysWidth),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 27, 8),
            &ui,
            &app,
        ),
        None
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 34, 8),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::RedisKeysWidth,
            size: 35,
        })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 34, 8),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::RedisKeysWidth,
            size: 35,
        })
    );
}

#[test]
fn editor_border_drag_uses_original_row_and_size_as_anchor() {
    let mut app = App::new(Vec::new());
    app.update(Action::PaneLayoutChanged(PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: Some(10),
        redis_keys_width: None,
    }));
    let mut ui = UiState::new();
    ui.pane_layout = PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: Some(10),
        redis_keys_width: None,
    };
    ui.hit_regions.push(HitRegion {
        area: Rect::new(41, 12, 50, 1),
        target: HitTarget::PaneResize(PaneSplit::EditorHeight),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 80, 12),
            &ui,
            &app,
        ),
        None
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 20, 17),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::EditorHeight,
            size: 15,
        })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 90, 9),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::EditorHeight,
            size: 7,
        })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 90, 9),
            &ui,
            &app,
        ),
        Some(Action::SetPaneSize {
            split: PaneSplit::EditorHeight,
            size: 7,
        })
    );
    assert!(ui.pane_resize_drag.borrow().is_none());
}

#[test]
fn pane_border_click_without_movement_preserves_automatic_size() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.pane_layout = PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: None,
        redis_keys_width: None,
    };
    ui.hit_regions.push(HitRegion {
        area: Rect::new(39, 3, 1, 20),
        target: HitTarget::PaneResize(PaneSplit::ExplorerWidth),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 39, 10),
            &ui,
            &app,
        ),
        None
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 39, 10),
            &ui,
            &app,
        ),
        None
    );
    assert!(ui.pane_resize_drag.borrow().is_none());
}

#[test]
fn dragging_while_an_overlay_is_open_cancels_pending_resizes() {
    let mut app = App::new(Vec::new());
    app.overlay = Some(Overlay::Help(lazydb::help::HelpState::new(
        lazydb::help::ShortcutContext::EditorNormal,
        lazydb::help::ShortcutCapabilities::default(),
    )));
    let ui = UiState::new();
    *ui.pane_resize_drag.borrow_mut() = Some(lazydb::ui::PaneResizeDrag {
        split: PaneSplit::ExplorerWidth,
        start_pointer: 10,
        start_size: 40,
    });
    *ui.grid_scrollbar_drag.borrow_mut() = Some(lazydb::ui::GridScrollbarDrag {
        axis: lazydb::ui::GridScrollAxis::Horizontal,
        track_start: 10,
        track_length: 20,
        thumb_length: 4,
        pointer_offset: 1,
        max_offset: 5,
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 20, 10),
            &ui,
            &app
        ),
        None
    );
    assert!(ui.pane_resize_drag.borrow().is_none());
    assert!(ui.grid_scrollbar_drag.borrow().is_none());
    assert!(ui.relation_resize.borrow().is_none());
}

#[test]
fn text_gesture_does_not_fall_through_to_grid_resize() {
    let app = App::new(Vec::new());
    let ui = UiState::new();
    assert!(
        ui.begin_text_gesture(lazydb::ui::text_selection::TextGesture {
            session_id: Uuid::new_v4(),
            source: TextGestureSource::Editor,
            start: lazydb::ui::text_selection::TextPosition { line: 0, column: 1 },
            end: lazydb::ui::text_selection::TextPosition { line: 0, column: 1 },
            revision: 7,
            has_dragged: false,
        })
    );

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 40, 10),
            &ui,
            &app
        ),
        None
    );
    assert!(ui.text_gesture.borrow().is_some());
    assert!(ui.relation_resize.borrow().is_none());
    assert!(ui.grid_scrollbar_drag.borrow().is_none());
    assert!(ui.pane_resize_drag.borrow().is_none());

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 40, 10),
            &ui,
            &app
        ),
        None
    );
    assert!(ui.mouse_gesture.borrow().is_none());
    assert!(ui.text_gesture.borrow().is_none());
}

#[test]
fn completed_mouse_selection_is_copied_without_leaving_editor_selection() {
    let mut app = App::new(Vec::new());
    app.update(Action::ReplaceEditor("SELECT 1;".into()));
    let session_id = app.active_console().id;
    let revision = app.active_editor_revision();
    let mut ui = UiState::new();
    ui.text_selection_targets.push(text_target(session_id));
    ui.hit_regions.push(HitRegion {
        area: Rect::new(0, 0, 40, 20),
        target: HitTarget::Focus(Focus::Editor),
    });

    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 11, 5),
        &ui,
        &app,
    )
    .unwrap();
    app.update(down);
    let drag = map_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 15, 5),
        &ui,
        &app,
    );
    assert_eq!(drag, None);
    assert_eq!(ui.text_gesture.borrow().unwrap().end.column, 5);
    let up = map_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 15, 5),
        &ui,
        &app,
    )
    .unwrap();
    let commands = app.update(up);
    assert!(matches!(
        commands.as_slice(),
        [lazydb::action::Command::WriteClipboard(payload)] if payload.text == "ELECT"
    ));
    assert!(ui.text_gesture.borrow().is_none());
    let snapshot = app
        .active_editor_render_snapshot(lazydb::model::editor::EditorViewport {
            width: 40,
            height: 4,
        })
        .unwrap();
    assert!(snapshot.selections.is_empty());
    assert_eq!(revision, app.active_editor_revision());
}

#[test]
fn mouse_gesture_owner_locks_until_release() {
    let app = App::new(Vec::new());
    let mut ui = UiState::new();
    ui.pane_layout = lazydb::model::workspace::PaneLayoutMetrics {
        explorer_width: Some(40),
        editor_height: Some(10),
        redis_keys_width: None,
    };
    ui.hit_regions.push(HitRegion {
        area: Rect::new(39, 3, 1, 20),
        target: HitTarget::PaneResize(PaneSplit::ExplorerWidth),
    });

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 39, 10),
            &ui,
            &app
        ),
        None
    );
    assert_eq!(
        *ui.mouse_gesture.borrow(),
        Some(lazydb::ui::text_selection::GestureOwner::PaneResize)
    );
    assert!(
        !ui.begin_text_gesture(lazydb::ui::text_selection::TextGesture {
            session_id: Uuid::new_v4(),
            source: TextGestureSource::Editor,
            start: lazydb::ui::text_selection::TextPosition { line: 0, column: 0 },
            end: lazydb::ui::text_selection::TextPosition { line: 0, column: 0 },
            revision: 1,
            has_dragged: false,
        })
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 39, 10),
            &ui,
            &app
        ),
        None
    );
    assert!(ui.mouse_gesture.borrow().is_none());
}

fn assert_click_maps(ui: &UiState, app: &App, target: &HitTarget, expected: Action) {
    let region = ui
        .hit_regions
        .iter()
        .find(|region| &region.target == target)
        .unwrap_or_else(|| {
            panic!(
                "missing hit target: {target:?}; available: {:?}",
                ui.hit_regions
                    .iter()
                    .map(|region| &region.target)
                    .collect::<Vec<_>>()
            )
        });
    let event = mouse(
        MouseEventKind::Down(MouseButton::Left),
        region.area.x,
        region.area.y,
    );
    assert_eq!(map_mouse(event, ui, app), Some(expected));
}

fn click_action(ui: &UiState, app: &App, target: &HitTarget) -> Action {
    ui.clear_click_tracker();
    let region = ui
        .hit_regions
        .iter()
        .find(|region| &region.target == target)
        .unwrap();
    map_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            region.area.x,
            region.area.y,
        ),
        ui,
        app,
    )
    .unwrap()
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn text_drag_and_release_keep_the_topmost_line_number_gutter_mapping() {
    let app = App::new(Vec::new());
    let session_id = Uuid::new_v4();
    let mut ui = text_drag_ui(session_id);
    let mut text_body = multiline_text_target(session_id);
    for hit_map in &mut text_body.hit_maps {
        hit_map.area.x += 5;
        hit_map.area.width -= 5;
    }
    ui.text_selection_targets.push(text_body);
    map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 17, 10),
        &ui,
        &app,
    );
    map_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 17, 11),
        &ui,
        &app,
    );
    assert_eq!(
        ui.text_gesture.borrow().as_ref().unwrap().end,
        TextPosition { line: 1, column: 2 }
    );
    let release = map_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 17, 12),
        &ui,
        &app,
    );
    assert!(
        matches!(release, Some(Action::CompleteMouseTextSelection { end, .. })
        if end.line == 2 && end.column == 2)
    );
    assert_eq!(ui.follow_text_drag(), None);
}

fn multiline_text_target(session_id: Uuid) -> TextSelectionTarget {
    TextSelectionTarget {
        session_id,
        hit_maps: (0..3)
            .map(|line| TextHitMap {
                area: Rect::new(10, 10 + line as u16, 20, 1),
                line,
                source_to_display_cells: (0..=20).collect(),
                horizontal_offset: 0,
            })
            .collect(),
    }
}

fn text_drag_ui(session_id: Uuid) -> UiState {
    let mut ui = UiState::new();
    ui.text_selection_targets
        .push(multiline_text_target(session_id));
    ui.hit_regions.push(HitRegion {
        area: Rect::new(0, 0, 40, 30),
        target: HitTarget::Focus(Focus::Results),
    });
    ui
}

#[test]
fn dragging_a_text_selection_past_the_last_line_scrolls_the_editor() {
    let app = App::new(Vec::new());
    let ui = text_drag_ui(Uuid::new_v4());
    let session_id = ui.text_selection_targets[0].session_id;

    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 11, 10),
        &ui,
        &app,
    );
    assert!(matches!(down, Some(Action::SetEditorMouseCursor { .. })));

    // One row past the last visible line scrolls one row down.
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 11, 13),
            &ui,
            &app
        ),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: 1,
            columns: 0
        })
    );
    // Dragging further from the pane scrolls faster.
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 11, 16),
            &ui,
            &app
        ),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: 4,
            columns: 0
        })
    );
    // The gesture keeps extending to the last visible line while it scrolls.
    assert_eq!(
        ui.text_gesture
            .borrow()
            .as_ref()
            .map(|gesture| gesture.end.line),
        Some(2)
    );
}

#[test]
fn dragging_a_text_selection_above_the_first_line_scrolls_the_editor_up() {
    let app = App::new(Vec::new());
    let ui = text_drag_ui(Uuid::new_v4());
    let session_id = ui.text_selection_targets[0].session_id;

    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 11, 12),
        &ui,
        &app,
    );
    assert!(matches!(down, Some(Action::SetEditorMouseCursor { .. })));

    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 11, 9),
            &ui,
            &app
        ),
        Some(Action::ReadOnlyEditorScroll {
            session_id,
            rows: -1,
            columns: 0
        })
    );
}

#[test]
fn dragging_inside_the_visible_text_never_scrolls_the_editor() {
    let app = App::new(Vec::new());
    let ui = text_drag_ui(Uuid::new_v4());

    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 11, 10),
        &ui,
        &app,
    );
    assert!(matches!(down, Some(Action::SetEditorMouseCursor { .. })));
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 15, 11),
            &ui,
            &app
        ),
        None
    );
    assert_eq!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 15, 12),
            &ui,
            &app
        ),
        None
    );
}

#[test]
fn a_held_text_selection_drag_keeps_scrolling_without_new_mouse_events() {
    let app = App::new(Vec::new());
    let ui = text_drag_ui(Uuid::new_v4());
    let session_id = ui.text_selection_targets[0].session_id;

    let down = map_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 11, 10),
        &ui,
        &app,
    );
    assert!(matches!(down, Some(Action::SetEditorMouseCursor { .. })));
    assert!(
        map_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 11, 14),
            &ui,
            &app
        )
        .is_some()
    );

    // The tick that follows a drag repeats the scroll while the button stays
    // down, so a pointer parked below the pane keeps scrolling.
    assert_eq!(
        ui.follow_text_drag(),
        Some((session_id, 2)),
        "a held drag must keep scrolling"
    );
    assert_eq!(ui.follow_text_drag(), Some((session_id, 2)));

    // Releasing the button stops it.
    ui.end_mouse_gesture();
    assert_eq!(ui.follow_text_drag(), None);
}
