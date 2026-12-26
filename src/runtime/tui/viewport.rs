use super::{Runtime, apply_action};
use crate::{action::Action, app::App, ui::UiState};

pub(super) fn sync(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    sync_editor_viewport(app, runtime, state);
    sync_output_viewport(app, runtime, state);
    sync_pane_layout(app, runtime, state);
    sync_grid_viewport(app, runtime, state);
    sync_record_view_fields(app, runtime, state);
    sync_explorer_viewport(app, runtime, state);
    sync_principal_access_viewport(app, runtime, state);
    sync_panel_viewports(app, runtime, state);
    sync_redis_keys_viewport(app, runtime, state);
    sync_redis_preview_viewport(app, runtime, state);
    sync_ddl_viewport(app, runtime, state);
}

pub(super) fn draw_with_editor_viewport_sync(
    app: &mut App,
    runtime: &mut Runtime,
    state: &mut UiState,
    mut draw: impl FnMut(&App, &mut UiState) -> std::io::Result<()>,
) -> std::io::Result<()> {
    loop {
        draw(app, state)?;
        // Recording a new viewport can move the cursor's scroll window. Draw
        // again immediately so the screen and mouse targets use that window.
        let detail_changed = state
            .text_detail_viewport
            .is_some_and(|(id, viewport)| app.sync_text_detail_viewport(id, viewport));
        if !sync_ddl_editor_viewport(app, runtime, state) && !detail_changed {
            return Ok(());
        }
    }
}

fn sync_ddl_editor_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) -> bool {
    let Some((session_id, viewport)) = state.ddl_editor_viewport else {
        return false;
    };
    let current = match app.tabs.get(app.active_tab) {
        Some(crate::model::tab::WorkspaceTab::Relation(tab)) if tab.ddl_editor_id == session_id => {
            app.active_ddl_editor_viewport().ok()
        }
        Some(crate::model::tab::WorkspaceTab::PrincipalDdl(tab)) if tab.editor_id == session_id => {
            app.active_principal_editor_viewport().ok()
        }
        _ => return false,
    };
    if current == Some(viewport) {
        return false;
    }
    apply_action(
        app,
        runtime,
        Action::DdlEditorViewportChanged {
            session_id,
            viewport,
        },
    );
    true
}

fn sync_editor_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    if let Some((session_id, viewport)) = state.transaction_review_viewport {
        apply_action(
            app,
            runtime,
            Action::TransactionReviewEditorViewportChanged {
                session_id,
                viewport,
            },
        );
        return;
    }
    let Some(viewport) = state.editor_viewport else {
        return;
    };
    if app.focus == crate::model::workspace::Focus::Results
        && app.active_console_opt().is_some_and(|tab| {
            matches!(
                tab.result_view,
                crate::model::tab::ResultView::Output | crate::model::tab::ResultView::Plan
            )
        })
    {
        return;
    }
    let current = if app.focus == crate::model::workspace::Focus::Results
        && app.is_active_relation_tab()
        && app.tabs.get(app.active_tab).is_some_and(|tab| {
            matches!(
                tab,
                crate::model::tab::WorkspaceTab::Relation(relation)
                    if relation.view == crate::model::relation::RelationView::Ddl
            )
        }) {
        app.active_ddl_editor_viewport().ok()
    } else {
        app.active_editor_viewport().ok()
    };
    if current != Some(viewport) {
        apply_action(app, runtime, Action::EditorViewportChanged(viewport));
    }
}

fn sync_output_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((session_id, viewport)) = state.output_viewport else {
        return;
    };
    apply_action(
        app,
        runtime,
        Action::OutputViewportChanged {
            session_id,
            viewport,
        },
    );
}

fn sync_pane_layout(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    if app.pane_layout_metrics() != state.pane_layout {
        apply_action(app, runtime, Action::PaneLayoutChanged(state.pane_layout));
    }
}

fn sync_grid_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some(viewport) = state.grid_viewport else {
        return;
    };
    apply_action(app, runtime, Action::GridViewportChanged(viewport));
}

fn sync_record_view_fields(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((tab_id, visible_fields)) = state.record_view_fields else {
        return;
    };
    apply_action(
        app,
        runtime,
        Action::RecordViewViewportChanged {
            tab_id,
            visible_fields,
        },
    );
}

fn sync_explorer_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some(rows) = state.explorer_viewport_rows else {
        return;
    };
    if app.explorer.normalized.viewport_height != rows {
        apply_action(app, runtime, Action::ExplorerViewportChanged(rows));
    }
}

fn sync_principal_access_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((tab_id, rows, _)) = state.principal_access_viewport else {
        return;
    };
    let current = app.tabs.iter().find_map(|tab| match tab {
        crate::model::tab::WorkspaceTab::PrincipalDdl(tab) if tab.id == tab_id => {
            Some(tab.access_viewport_rows)
        }
        _ => None,
    });
    if current != Some(rows) {
        apply_action(
            app,
            runtime,
            Action::PrincipalAccessViewportChanged { tab_id, rows },
        );
    }
}

fn sync_panel_viewports(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    // PageDown and terminal resizes can overshoot the last page. Base the
    // next key on the offset actually drawn, including wrapped target names.
    if let Some(offset) = state.execution_preview_offset
        && let Some(crate::model::workspace::Overlay::ExecutionConfirm { preview_offset, .. }) =
            app.overlay.as_mut()
    {
        *preview_offset = offset;
    }
    if let Some(rows) = state.help_viewport_rows
        && matches!(app.overlay, Some(crate::model::workspace::Overlay::Help(_)))
        && app
            .overlay
            .as_ref()
            .is_some_and(|overlay| matches!(overlay, crate::model::workspace::Overlay::Help(help) if help.viewport_rows != rows))
    {
        apply_action(app, runtime, Action::HelpViewportChanged(rows));
    }
    if let Some(rows) = state.omni_viewport_rows
        && app
            .omni
            .as_ref()
            .is_some_and(|omni| omni.viewport_rows != rows)
    {
        apply_action(app, runtime, Action::OmniViewportChanged(rows));
    }
}

fn sync_redis_keys_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some((tab_id, rows)) = state.redis_keys_viewport_rows else {
        return;
    };
    if app.tabs.iter().find(|tab| tab.id() == tab_id).is_some_and(|tab| {
        matches!(tab, crate::model::tab::WorkspaceTab::RedisBrowser(tab) if tab.viewport_rows != rows)
    }) {
        apply_action(app, runtime, Action::RedisKeysViewportChanged { tab_id, rows });
    }
}

fn sync_redis_preview_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    if let Some((session_id, viewport)) = state.redis_editor_viewport {
        apply_action(
            app,
            runtime,
            Action::OutputViewportChanged {
                session_id,
                viewport,
            },
        );
    }
    let Some((tab_id, rows, content_rows)) = state.redis_preview_viewport_rows else {
        return;
    };
    if app
        .tabs
        .iter()
        .find(|tab| tab.id() == tab_id)
        .is_some_and(|tab| {
            matches!(tab, crate::model::tab::WorkspaceTab::RedisBrowser(tab)
            if tab.preview_viewport_rows != rows || tab.preview_content_rows != content_rows)
        })
    {
        apply_action(
            app,
            runtime,
            Action::RedisPreviewViewportChanged {
                tab_id,
                rows,
                content_rows,
            },
        );
    }
}

fn sync_ddl_viewport(app: &mut App, runtime: &mut Runtime, state: &UiState) {
    let Some(metrics) = state.ddl_viewport else {
        return;
    };
    apply_action(
        app,
        runtime,
        Action::SetDdlViewportMetrics {
            visible_rows: metrics.visible_rows,
            visible_columns: metrics.visible_columns,
            total_rows: metrics.total_rows,
            max_line_width: metrics.max_line_width,
        },
    );
}

#[cfg(test)]
mod viewport_sync_tests {
    use super::*;
    use crate::{
        db::principal::{PrincipalEntry, PrincipalId, PrincipalKind, PrincipalScope},
        model::{
            editor::EditorViewport,
            principal::{PrincipalDdlLoad, PrincipalDdlSnapshot, PrincipalDdlTab, PrincipalView},
            tab::WorkspaceTab,
            workspace::Focus,
        },
    };
    use crate::{
        model::workspace::ConnectionIdentity,
        persistence::{profiles::ProfileStore, secrets::NativeSecretStore},
        profile::import_connection_url,
        ui,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};
    use std::{
        collections::{HashMap, HashSet},
        sync::Arc,
    };
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn execution_preview_moves_up_immediately_after_scrolling_past_the_end() {
        let profile = import_connection_url("sqlite::memory:", Some("preview"))
            .unwrap()
            .profile;
        let mut app = App::new(vec![profile.clone()]);
        app.update(Action::NewConsole);
        app.update(Action::ConnectionSucceeded {
            profile_id: profile.id,
            generation: 1,
            server: crate::db::ServerInfo {
                kind: profile.kind,
                version: "3.50".into(),
                database: ":memory:".into(),
                current_user: None,
            },
            mutation_capabilities: Default::default(),
        });
        app.update(Action::ReplaceEditor("DELETE FROM orders;".into()));
        app.update(Action::RunActiveSql);
        let Some(crate::model::workspace::Overlay::ExecutionConfirm { draft, .. }) =
            app.overlay.as_mut()
        else {
            panic!("expected confirmation");
        };
        draft.target.database = "long path/".repeat(32);
        let temp = tempfile::tempdir().unwrap();
        let (sender, _receiver) = mpsc::unbounded_channel();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(NativeSecretStore),
            sender,
        );
        let mut terminal = Terminal::new(TestBackend::new(56, 16)).unwrap();
        let mut state = UiState::new();
        let mut scroll = |rows| {
            app.update(Action::ScrollExecutionConfirmation { rows });
            terminal
                .draw(|f| ui::render_with_state(f, &app, &mut state))
                .unwrap();
            sync_panel_viewports(&mut app, &mut runtime, &state);
            state.execution_preview_offset.unwrap()
        };
        let bottom = scroll(100);
        assert!(bottom > 0 && bottom < 100);
        assert_eq!(scroll(-1), bottom - 1);
    }

    #[tokio::test]
    async fn ddl_resize_redraws_the_synchronized_scroll_window_before_returning() {
        let profile = import_connection_url("sqlite::memory:", Some("viewport-test"))
            .unwrap()
            .profile;
        let mut app = App::new(vec![profile.clone()]);
        let mut tab = PrincipalDdlTab::new(PrincipalEntry {
            id: PrincipalId {
                profile_id: profile.id,
                scope: PrincipalScope::Cluster,
                native_id: "alice".into(),
                host: None,
            },
            kind: PrincipalKind::User,
            name: "alice".into(),
            native_kind: "user".into(),
            system: false,
        });
        tab.view = PrincipalView::Ddl;
        tab.load = PrincipalDdlLoad::Ready(PrincipalDdlSnapshot {
            sql: (1..=100)
                .map(|line| format!("-- LINE {line} {} LAST_COLUMN", "x".repeat(180)))
                .collect::<Vec<_>>()
                .join("\n"),
            connection: ConnectionIdentity {
                profile_id: profile.id,
                generation: 1,
            },
        });
        let session_id = tab.editor_id;
        app.tabs.push(WorkspaceTab::PrincipalDdl(tab));
        app.active_tab = app.tabs.len() - 1;
        app.focus = Focus::Results;
        app.update(Action::DdlEditorViewportChanged {
            session_id,
            viewport: EditorViewport {
                width: 110,
                height: 33,
            },
        });
        let temp = tempfile::tempdir().unwrap();
        let (sender, _receiver) = mpsc::unbounded_channel();
        let mut runtime = Runtime::new(
            vec![profile],
            HashSet::new(),
            HashMap::new(),
            None,
            ProfileStore::new(temp.path().join("connections.toml")),
            Arc::new(NativeSecretStore),
            sender,
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut state = UiState::new();
        draw_with_editor_viewport_sync(&mut app, &mut runtime, &mut state, |app, state| {
            terminal
                .draw(|frame| ui::render_with_state(frame, app, state))
                .unwrap();
            Ok(())
        })
        .unwrap();
        for character in ['G', '$'] {
            app.update(Action::ReadOnlyEditorKey {
                session_id,
                event: KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            });
        }

        for (width, height) in [(80, 20), (140, 45)] {
            terminal.backend_mut().resize(width, height);
            let mut frames = Vec::new();
            draw_with_editor_viewport_sync(&mut app, &mut runtime, &mut state, |app, state| {
                terminal
                    .draw(|frame| ui::render_with_state(frame, app, state))
                    .unwrap();
                frames.push(terminal.backend().buffer().clone());
                Ok(())
            })
            .unwrap();
            assert_eq!(frames.len(), 2, "viewport changes must redraw immediately");
            assert_ne!(
                frames[0], frames[1],
                "resize must update the drawn scroll window"
            );
            let viewport = state.ddl_editor_viewport.unwrap().1;
            assert_eq!(app.active_principal_editor_viewport().unwrap(), viewport);
            let snapshot = app.active_principal_editor_snapshot(viewport).unwrap();
            assert_eq!(snapshot.cursor.line, 99);
            assert!(
                snapshot.cursor_screen_cell.is_some(),
                "resized cursor must be visible"
            );
            let cursor = state.cursor.unwrap().position;
            assert!(cursor.x < width && cursor.y < height);
            terminal
                .draw(|frame| ui::render_with_state(frame, &app, &mut state))
                .unwrap();
            assert_eq!(
                frames.last().unwrap(),
                terminal.backend().buffer(),
                "the final frame must already match the synchronized app state"
            );
        }

        // Relations initialize their read-only editor on the first viewport
        // action. Stabilization must also draw that new session's text geometry.
        let mut tab = crate::model::relation::RelationTab::new("bootstrap");
        tab.view = crate::model::relation::RelationView::Ddl;
        let session_id = tab.ddl_editor_id;
        app.tabs.push(WorkspaceTab::Relation(tab));
        app.active_tab = app.tabs.len() - 1;
        let mut draws = 0;
        draw_with_editor_viewport_sync(&mut app, &mut runtime, &mut state, |app, state| {
            terminal
                .draw(|frame| ui::render_with_state(frame, app, state))
                .unwrap();
            draws += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            draws, 3,
            "initialize the session, then sync its text viewport"
        );
        let (published_id, viewport) = state.ddl_editor_viewport.unwrap();
        assert_eq!(published_id, session_id);
        assert_eq!(app.active_ddl_editor_viewport().unwrap(), viewport);
        let body = state.text_selection_targets.last().unwrap();
        assert_eq!(usize::from(body.hit_maps[0].area.width), viewport.width);
    }
}
