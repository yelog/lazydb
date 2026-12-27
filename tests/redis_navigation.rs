use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use lazydb::{
    action::Action,
    app::App,
    cli::MotionMode,
    config::AppConfig,
    db::redis::types::{KeyScanBatch, RedisKeyId, RedisTarget, ScanPosition},
    identity::ConnectionIdentity,
    input::{keymap::Keymap, mouse::map_mouse},
    model::{
        keyspace::KeyspaceStatus,
        redis_browser::{RedisBrowserFocus, RedisBrowserTab},
        redis_key_tree::KeyTreeNodeId,
        tab::{ConsoleTab, WorkspaceTab},
        workspace::Focus,
    },
    ui::{
        self, HitTarget, UiState,
        layout::{AppLayout, RedisBrowserLayout},
    },
};
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use uuid::Uuid;

fn key(character: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)
}

fn redis_app() -> App {
    let mut app = App::new(Vec::new());
    let target = RedisTarget {
        profile_id: Uuid::from_u128(2),
        database: 0,
    };
    let mut tab = RedisBrowserTab::new(Uuid::from_u128(1), target.clone());
    tab.keyspace.keys = ["plain", "group:first", "group:second"]
        .into_iter()
        .map(|name| RedisKeyId {
            target: target.clone(),
            key: name.as_bytes().to_vec(),
        })
        .collect();
    tab.keyspace.status = KeyspaceStatus::Complete;
    tab.tree.rebuild(&tab.keyspace.keys);
    app.tabs.push(WorkspaceTab::RedisBrowser(tab));
    app.tabs.push(WorkspaceTab::Sql(ConsoleTab::new("third")));
    app.active_tab = 1;
    app.focus = Focus::Results;
    app
}

fn redis_tab(app: &App) -> &RedisBrowserTab {
    let WorkspaceTab::RedisBrowser(tab) = &app.tabs[1] else {
        panic!("Redis tab must remain at index 1");
    };
    tab
}

fn redis_screen(app: &App, width: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
    terminal.draw(|frame| ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..24)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn local_find_keeps_the_server_match_pattern_and_never_scans() {
    let mut app = redis_app();
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.keyspace.pattern = b"group:*".to_vec();
    let before = redis_screen(&app, 80);
    assert!(
        before.contains("Server MATCH group:*") && before.contains("/ Find loaded"),
        "{before}"
    );

    assert!(app.update(Action::RedisFindOpen).is_empty());
    for ch in "first".chars() {
        assert!(app.update(Action::RedisFindInsert(ch)).is_empty());
    }
    let editing = redis_screen(&app, 56);
    assert!(
        editing.contains("/ Local first") && editing.contains("Enter Find loaded"),
        "{editing}"
    );
    assert!(!editing.contains("Rescan server"));
    assert!(app.update(Action::RedisFindConfirm).is_empty());
    for width in [56, 80, 120] {
        let result = redis_screen(&app, width);
        for label in ["Local 1 · first", "MATCH group:*", "Esc Clear local"] {
            assert!(result.contains(label), "{result}");
        }
    }
    assert!(app.update(Action::RedisFindCancel).is_empty());
    assert_eq!(redis_tab(&app).keyspace.pattern, b"group:*");
    assert!(redis_tab(&app).find.is_none());
}

#[test]
fn local_find_paste_and_next_match_follow_the_actual_cursor() {
    let mut app = redis_app();
    app.update(Action::RedisFindOpen);
    let event = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
    let insert = Keymap::default().map(event, &app).unwrap();
    assert_eq!(insert, Action::RedisFindInsert('G'));
    app.update(insert);
    let paste = lazydb::input::keymap::map_paste("roup:".into(), &app);
    assert_eq!(paste.len(), 1);
    for action in paste {
        assert!(app.update(action).is_empty());
    }
    assert_eq!(
        redis_tab(&app).find.as_ref().unwrap().query.value(),
        "Group:"
    );
    app.update(Action::RedisFindConfirm);
    assert_eq!(
        redis_tab(&app).tree.selected_key(),
        Some(b"group:first".as_slice())
    );
    app.update(Action::RedisMoveSelection(1));
    assert_eq!(
        redis_tab(&app).tree.selected_key(),
        Some(b"group:second".as_slice())
    );
    app.update(Action::RedisFindNext);
    assert_eq!(
        redis_tab(&app).tree.selected_key(),
        Some(b"group:first".as_slice())
    );
    assert!(lazydb::input::keymap::map_paste("other".into(), &app).is_empty());
}

#[test]
fn failed_group_delete_keeps_unconfirmed_keys_in_local_search() {
    let mut app = redis_app();
    app.update(Action::RedisFindOpen);
    app.update(Action::RedisFindPaste("group".into()));
    app.update(Action::RedisFindConfirm);
    let tab = redis_tab(&app);
    app.update(Action::RedisDeleteBatchCompleted {
        tab_id: tab.id,
        target: tab.target.clone(),
        keys: vec![b"group:first".to_vec(), b"group:second".to_vec()],
        deleted: 1,
        missing: 0,
        failed: Some("interrupted".into()),
    });
    let tab = redis_tab(&app);
    assert_eq!(tab.find.as_ref().unwrap().matches.len(), 1);
    assert_eq!(tab.tree.selected_key(), Some(b"group:second".as_slice()));
}

#[test]
fn offline_and_read_only_deletes_do_not_enter_confirmation() {
    let mut app = redis_app();
    let tab = redis_tab(&app);
    let tab_id = tab.id;
    let mut profile = lazydb::profile::import_connection_url("redis://localhost/0", Some("cache"))
        .unwrap()
        .profile;
    profile.id = tab.target.profile_id;
    profile.read_only = true;
    app.select_redis_key(tab_id, Some(KeyTreeNodeId::Prefix(b"group:".to_vec())));
    assert!(app.update(Action::RedisDeleteKey).is_empty());
    assert!(app.overlay.is_none());
    app.select_redis_key(tab_id, Some(KeyTreeNodeId::Key(b"plain".to_vec())));
    app.profiles.push(profile);
    assert!(app.update(Action::RedisDeleteKey).is_empty());
    assert!(app.overlay.is_none());
}

#[test]
fn local_miss_keeps_partial_scan_visible_and_hides_scan_while_loading() {
    let mut app = redis_app();
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.keyspace.status = KeyspaceStatus::Partial;
    let original = KeyTreeNodeId::Key(b"plain".to_vec());
    tab.select(Some(original.clone()));
    app.update(Action::RedisFindOpen);
    app.update(Action::RedisFindInsert('z'));
    app.update(Action::RedisFindConfirm);
    let partial = redis_screen(&app, 56);
    for label in ["Local 0 · z", "Server MATCH *", "r Scan more"] {
        assert!(partial.contains(label), "{partial}");
    }
    assert!(!partial.contains("No matching keys"));
    assert!(redis_tab(&app).tree.selected.is_none());
    assert!(app.update(Action::RedisDeleteKey).is_empty());
    assert!(app.overlay.is_none());
    assert!(app.update(Action::RedisPrimarySelection).is_empty());
    assert!(redis_tab(&app).opened_key.is_none());
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.keyspace.status = KeyspaceStatus::Loading;
    let loading = redis_screen(&app, 56);
    assert!(
        loading.contains("Loading keys") && !loading.contains("r Scan more"),
        "{loading}"
    );
    app.update(Action::RedisFindCancel);
    assert_eq!(redis_tab(&app).tree.selected, Some(original));
}

#[test]
fn replacing_a_scan_recomputes_local_matches_before_selecting_a_key() {
    let mut app = redis_app();
    app.update(Action::RedisFindOpen);
    for ch in "first".chars() {
        app.update(Action::RedisFindInsert(ch));
    }
    app.update(Action::RedisFindConfirm);
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    assert_eq!(tab.tree.selected_key(), Some(b"group:first".as_slice()));
    let connection = ConnectionIdentity {
        profile_id: tab.target.profile_id,
        generation: 1,
    };
    tab.keyspace.refresh();
    let identity = tab.keyspace.start_scan(connection).unwrap();
    app.update(Action::RedisKeysLoaded(KeyScanBatch {
        identity,
        keys: vec![b"other".to_vec()],
        next: ScanPosition::Continue(42),
    }));
    assert!(redis_tab(&app).visible_ids().is_empty());
    assert!(redis_tab(&app).tree.selected.is_none());
    app.update(Action::RedisDeleteKey);
    assert!(app.overlay.is_none());

    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let identity = tab.keyspace.start_scan(connection).unwrap();
    app.update(Action::RedisKeysLoaded(KeyScanBatch {
        identity,
        keys: vec![b"fresh:first".to_vec()],
        next: ScanPosition::Continue(9),
    }));
    assert_eq!(
        redis_tab(&app).tree.selected_key(),
        Some(b"fresh:first".as_slice())
    );
    assert_eq!(redis_tab(&app).find.as_ref().unwrap().matches.len(), 1);
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    let identity = tab.keyspace.start_scan(connection).unwrap();
    app.update(Action::RedisKeysLoaded(KeyScanBatch {
        identity,
        keys: vec![b"another:first".to_vec()],
        next: ScanPosition::Complete,
    }));
    assert_eq!(redis_tab(&app).find.as_ref().unwrap().matches.len(), 2);
    assert!(
        redis_tab(&app)
            .visible_ids()
            .contains(&KeyTreeNodeId::Key(b"another:first".to_vec()))
    );
    assert_eq!(
        redis_tab(&app).tree.selected_key(),
        Some(b"fresh:first".as_slice())
    );
}

#[test]
fn local_navigation_uses_the_filtered_tree_for_scrolling_and_folder_children() {
    let mut app = redis_app();
    let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] else {
        unreachable!()
    };
    tab.scroll = 10;
    tab.viewport_rows = 2;
    app.update(Action::RedisFindOpen);
    for ch in "second".chars() {
        app.update(Action::RedisFindInsert(ch));
    }
    app.update(Action::RedisFindConfirm);
    app.update(Action::RedisKeysScroll(10));
    assert_eq!(redis_tab(&app).scroll, 0);
    let folder = KeyTreeNodeId::Prefix(b"group:".to_vec());
    app.update(Action::RedisCollapseSelection);
    assert_eq!(redis_tab(&app).tree.selected.as_ref(), Some(&folder));
    app.update(Action::RedisCollapseSelection);
    assert_eq!(redis_tab(&app).visible_ids(), [folder]);
    app.update(Action::RedisExpandSelection);
    app.update(Action::RedisExpandSelection);
    assert_eq!(
        redis_tab(&app).tree.selected_key(),
        Some(b"group:second".as_slice())
    );
    app.update(Action::RedisFindCancel);
    let tab = redis_tab(&app);
    assert!(
        tab.visible_ids()
            .contains(tab.tree.selected.as_ref().unwrap())
    );
}

fn render(app: &App) -> (UiState, Rect) {
    let area = Rect::new(0, 0, 180, 40);
    let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let mut state = UiState::with_motion(MotionMode::Off);
    terminal
        .draw(|frame| ui::render_with_state(frame, app, &mut state))
        .unwrap();
    let content = AppLayout::calculate(area, app.focus, true, app.pane_sizes, app.pane_maximized)
        .relation
        .unwrap();
    let keys = RedisBrowserLayout::calculate(content, app.pane_sizes.redis_keys_width).keys;
    (state, keys)
}

fn click(app: &mut App, state: &UiState, column: u16, row: u16) {
    let action = map_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        },
        state,
        app,
    )
    .expect("click should map to an action");
    app.update(action);
}

#[test]
fn redis_keys_mouse_clicks_focus_the_panel_without_opening_values() {
    for origin in [Focus::Explorer, Focus::Results] {
        for target in ["leaf", "group", "toggle", "title", "blank", "empty"] {
            let mut app = redis_app();
            app.focus = origin;
            if let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] {
                tab.focus = RedisBrowserFocus::Preview;
                if target == "empty" {
                    tab.keyspace.keys.clear();
                    tab.tree.rebuild(&[]);
                    tab.keyspace.status = KeyspaceStatus::CompleteEmpty;
                }
            }
            let (state, keys) = render(&app);
            let (column, row) = match target {
                "title" => (keys.x + 2, keys.y),
                "blank" | "empty" => (keys.x + 2, keys.bottom() - 3),
                _ => {
                    let region = state
                        .hit_regions
                        .iter()
                        .find(|region| match (&region.target, target) {
                            (HitTarget::RedisKeyNode { node, .. }, "leaf") => {
                                *node == KeyTreeNodeId::Key(b"plain".to_vec())
                            }
                            (HitTarget::RedisKeyNode { node, .. }, "group") => {
                                *node == KeyTreeNodeId::Prefix(b"group:".to_vec())
                            }
                            (HitTarget::RedisKeyToggle { .. }, "toggle") => true,
                            _ => false,
                        })
                        .unwrap();
                    (
                        region.area.x + u16::from(target != "toggle") * 3,
                        region.area.y,
                    )
                }
            };

            click(&mut app, &state, column, row);

            assert_eq!(app.focus, Focus::Results, "{origin:?}, {target}");
            assert_eq!(
                redis_tab(&app).focus,
                RedisBrowserFocus::Keys,
                "{origin:?}, {target}"
            );
            assert!(redis_tab(&app).opened_key.is_none(), "{origin:?}, {target}");
        }
    }
}

#[test]
fn redis_key_double_click_still_opens_and_focuses_value() {
    let mut app = redis_app();
    let (state, _) = render(&app);
    let region = state
        .hit_regions
        .iter()
        .find(|region| matches!(&region.target,
            HitTarget::RedisKeyNode { node, .. } if *node == KeyTreeNodeId::Key(b"plain".to_vec())
        ))
        .unwrap();

    click(&mut app, &state, region.area.x + 3, region.area.y);
    assert_eq!(redis_tab(&app).focus, RedisBrowserFocus::Keys);
    assert!(redis_tab(&app).opened_key.is_none());
    click(&mut app, &state, region.area.x + 3, region.area.y);

    assert_eq!(app.focus, Focus::Results);
    assert_eq!(redis_tab(&app).focus, RedisBrowserFocus::Preview);
    assert_eq!(redis_tab(&app).opened_key.as_ref().unwrap().key, b"plain");
}

#[test]
fn redis_background_node_actions_preserve_active_focus() {
    let mut app = redis_app();
    app.active_tab = 0;
    app.focus = Focus::Editor;
    if let WorkspaceTab::RedisBrowser(tab) = &mut app.tabs[1] {
        tab.focus = RedisBrowserFocus::Preview;
    }
    for action in [
        Action::SelectRedisNode {
            tab_id: Uuid::from_u128(1),
            node: Some(KeyTreeNodeId::Key(b"plain".to_vec())),
        },
        Action::RedisToggleNode {
            tab_id: Uuid::from_u128(1),
            node: KeyTreeNodeId::Prefix(b"group:".to_vec()),
        },
    ] {
        app.update(action);
        assert_eq!(app.active_tab, 0);
        assert_eq!(app.focus, Focus::Editor);
        assert_eq!(redis_tab(&app).focus, RedisBrowserFocus::Preview);
    }
}

#[test]
fn redis_keys_tab_sequences_switch_workspace_tabs() {
    for confirmed_find in [false, true] {
        for (sequence, expected_action, expected_tab) in [
            ("gt", Action::NextTab, 2),
            ("gT", Action::PreviousTab, 0),
            ("]t", Action::NextTab, 2),
            ("[t", Action::PreviousTab, 0),
        ] {
            let mut app = redis_app();
            if confirmed_find {
                app.update(Action::RedisFindOpen);
                app.update(Action::RedisFindConfirm);
            }
            let mut keymap = Keymap::default();
            let mut action = None;
            for character in sequence.chars() {
                let event = if character == 'T' {
                    KeyEvent::new(KeyCode::Char(character), KeyModifiers::SHIFT)
                } else {
                    key(character)
                };
                action = keymap.map(event, &app);
            }
            assert_eq!(
                action,
                Some(expected_action),
                "{sequence}, find={confirmed_find}"
            );
            app.update(action.unwrap());
            assert_eq!(app.active_tab, expected_tab);
            assert!(keymap.sequence_state(&app, Instant::now()).is_none());
        }
    }
}

#[test]
fn redis_keys_tab_sequences_follow_custom_and_disabled_bindings() {
    for (sequence, expected) in [
        ("gn", Some(Action::NextTab)),
        ("gp", Some(Action::PreviousTab)),
        ("gt", None),
        ("gT", None),
        ("]t", None),
        ("[t", None),
    ] {
        let app = redis_app();
        let mut config = AppConfig::default();
        config
            .keybindings
            .global
            .insert("next-tab".into(), vec!["g n".into()]);
        config
            .keybindings
            .global
            .insert("previous-tab".into(), vec!["g p".into()]);
        let bindings = config.keybindings.key_bindings().unwrap();
        let mut keymap =
            Keymap::with_sequence_timeout_and_bindings(Duration::from_millis(750), bindings);
        let mut action = None;
        for character in sequence.chars() {
            action = keymap.map(key(character), &app);
        }
        assert_eq!(action, expected, "{sequence}");
    }

    let app = redis_app();
    let mut config = AppConfig::default();
    for command in ["next-tab", "previous-tab"] {
        config.keybindings.global.insert(command.into(), Vec::new());
    }
    let bindings = config.keybindings.key_bindings().unwrap();
    let mut keymap =
        Keymap::with_sequence_timeout_and_bindings(Duration::from_millis(750), bindings);
    for character in ['g', '[', ']'] {
        assert_eq!(keymap.map(key(character), &app), None);
        assert!(keymap.sequence_state(&app, Instant::now()).is_none());
    }
}

#[test]
fn redis_keys_search_keeps_tab_sequence_characters_as_text() {
    let mut app = redis_app();
    app.update(Action::RedisFindOpen);
    let mut keymap = Keymap::default();
    for character in "gtgT[t]t".chars() {
        let action = keymap.map(key(character), &app);
        assert_eq!(action, Some(Action::RedisFindInsert(character)));
        app.update(action.unwrap());
    }
    assert_eq!(app.active_tab, 1);
    assert_eq!(
        redis_tab(&app).find.as_ref().unwrap().query.value(),
        "gtgT[t]t"
    );
}

#[test]
fn redis_tab_key_cycles_explorer_keys_and_value() {
    let mut app = redis_app();
    app.focus = Focus::Explorer;
    let mut keymap = Keymap::default();
    for (code, focus, pane) in [
        (KeyCode::Tab, Focus::Results, RedisBrowserFocus::Keys),
        (KeyCode::Tab, Focus::Results, RedisBrowserFocus::Preview),
        (KeyCode::Tab, Focus::Explorer, RedisBrowserFocus::Preview),
        (KeyCode::BackTab, Focus::Results, RedisBrowserFocus::Preview),
        (KeyCode::BackTab, Focus::Results, RedisBrowserFocus::Keys),
        (KeyCode::BackTab, Focus::Explorer, RedisBrowserFocus::Keys),
    ] {
        let action = keymap
            .map(KeyEvent::new(code, KeyModifiers::NONE), &app)
            .expect("Tab should move pane focus");
        app.update(action);
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.focus, focus);
        assert_eq!(redis_tab(&app).focus, pane);
    }
}
