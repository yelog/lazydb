use std::{pin::Pin, time::Duration};

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, MouseEventKind};
use futures_util::{FutureExt, Stream, stream::Peekable};

use crate::{
    action::Action,
    app::App,
    input::{keymap::map_paste, mouse::map_mouse},
    terminal::TerminalSession,
};

use super::{Runtime, Tui, apply_action};

const GRID_INPUT_BATCH_MAX_EVENTS: usize = 64;
const GRID_INPUT_BATCH_BUDGET: Duration = Duration::from_millis(2);

fn is_grid_navigation_action(action: &Action) -> bool {
    matches!(
        action,
        Action::GridMove { .. }
            | Action::GridScrollRows { .. }
            | Action::GridScrollColumns { .. }
            | Action::GridSelectRow(_)
            | Action::GridSelectColumn(_)
            | Action::GridAlignSelectedRow(_)
    )
}

async fn handle_smart_focus(
    app: &mut App,
    runtime: &mut Runtime,
    terminal: &TerminalSession,
    direction: crate::model::pane_navigation::PaneDirection,
) {
    use crate::model::pane_navigation::{PaneNavigation, PaneTarget, navigate};
    use crate::model::redis_browser::RedisBrowserFocus;
    use crate::ui::layout::AppLayout;

    if app.overlay.is_some() {
        return;
    }
    let Ok(area) = terminal.size() else {
        return;
    };
    if area.width < 56 || area.height < 16 {
        return;
    }
    let is_special = matches!(
        app.tabs.get(app.active_tab),
        Some(
            crate::model::tab::WorkspaceTab::Relation(_)
                | crate::model::tab::WorkspaceTab::Dashboard(_)
                | crate::model::tab::WorkspaceTab::RedisBrowser(_)
                | crate::model::tab::WorkspaceTab::PrincipalDdl(_)
        )
    );
    let layout = AppLayout::calculate(
        area,
        app.focus,
        is_special,
        app.pane_sizes,
        app.pane_maximized,
    );
    let mut panes = Vec::new();
    if let Some(rect) = layout.explorer {
        panes.push((PaneTarget::Explorer, rect));
    }
    if let Some(rect) = layout.editor {
        panes.push((PaneTarget::Editor, rect));
    }
    if let Some(rect) = layout.results {
        panes.push((PaneTarget::Results, rect));
    }
    if let Some(rect) = layout.relation {
        if matches!(
            app.tabs.get(app.active_tab),
            Some(crate::model::tab::WorkspaceTab::RedisBrowser(_))
        ) {
            let redis = crate::ui::layout::RedisBrowserLayout::calculate(
                rect,
                app.pane_sizes.redis_keys_width,
            );
            panes.push((PaneTarget::RedisKeys, redis.keys));
            panes.push((PaneTarget::RedisPreview, redis.preview));
        } else {
            panes.push((PaneTarget::Relation, rect));
        }
    }
    let source = match app.tabs.get(app.active_tab) {
        Some(crate::model::tab::WorkspaceTab::RedisBrowser(tab)) => match tab.focus {
            RedisBrowserFocus::Keys => PaneTarget::RedisKeys,
            RedisBrowserFocus::Preview => PaneTarget::RedisPreview,
        },
        _ => match app.focus {
            crate::model::workspace::Focus::Explorer => PaneTarget::Explorer,
            crate::model::workspace::Focus::Editor => PaneTarget::Editor,
            crate::model::workspace::Focus::Results => {
                if layout.relation.is_some() {
                    PaneTarget::Relation
                } else {
                    PaneTarget::Results
                }
            }
        },
    };
    match navigate(source, direction, &panes) {
        PaneNavigation::Internal(PaneTarget::Explorer) => {
            apply_action(
                app,
                runtime,
                Action::Focus(crate::model::workspace::Focus::Explorer),
            );
        }
        PaneNavigation::Internal(PaneTarget::Editor) => {
            apply_action(
                app,
                runtime,
                Action::Focus(crate::model::workspace::Focus::Editor),
            );
        }
        PaneNavigation::Internal(PaneTarget::Results | PaneTarget::Relation) => {
            apply_action(
                app,
                runtime,
                Action::Focus(crate::model::workspace::Focus::Results),
            );
        }
        PaneNavigation::Internal(PaneTarget::RedisKeys) => {
            apply_action(
                app,
                runtime,
                Action::RedisFocusPane(RedisBrowserFocus::Keys),
            );
        }
        PaneNavigation::Internal(PaneTarget::RedisPreview) => {
            apply_action(
                app,
                runtime,
                Action::RedisFocusPane(RedisBrowserFocus::Preview),
            );
        }
        PaneNavigation::Boundary(direction) => {
            if crate::terminal::kitty::available() {
                let _ = crate::terminal::kitty::neighboring_window(direction).await;
            }
        }
        PaneNavigation::Blocked => {}
    }
}

async fn handle_smart_resize(
    app: &mut App,
    runtime: &mut Runtime,
    terminal: &TerminalSession,
    direction: crate::model::pane_navigation::PaneDirection,
) {
    use crate::model::pane_resize::{SmartResizeDecision, SmartResizePane, decide};
    use crate::model::redis_browser::RedisBrowserFocus;
    use crate::ui::layout::{AppLayout, RedisBrowserLayout};

    if app.overlay.is_some() || app.omni.is_some() {
        return;
    }
    let Ok(area) = terminal.size() else {
        return;
    };
    let is_redis = matches!(
        app.tabs.get(app.active_tab),
        Some(crate::model::tab::WorkspaceTab::RedisBrowser(_))
    );
    let is_special = matches!(
        app.tabs.get(app.active_tab),
        Some(
            crate::model::tab::WorkspaceTab::Relation(_)
                | crate::model::tab::WorkspaceTab::Dashboard(_)
                | crate::model::tab::WorkspaceTab::RedisBrowser(_)
                | crate::model::tab::WorkspaceTab::PrincipalDdl(_)
        )
    );
    let layout = AppLayout::calculate(
        area,
        app.focus,
        is_special,
        app.pane_sizes,
        app.pane_maximized,
    );
    if matches!(layout.mode, crate::ui::layout::LayoutMode::TooSmall) {
        return;
    }
    let redis_layout = layout
        .relation
        .map(|rect| RedisBrowserLayout::calculate(rect, app.pane_sizes.redis_keys_width));
    let source = if app.focus == crate::model::workspace::Focus::Explorer {
        SmartResizePane::Explorer
    } else if is_redis {
        match app.tabs.get(app.active_tab) {
            Some(crate::model::tab::WorkspaceTab::RedisBrowser(tab)) => match tab.focus {
                RedisBrowserFocus::Keys => SmartResizePane::RedisKeys,
                RedisBrowserFocus::Preview => SmartResizePane::RedisPreview,
            },
            _ => SmartResizePane::Results,
        }
    } else if layout.relation.is_some() {
        SmartResizePane::Relation
    } else {
        match app.focus {
            crate::model::workspace::Focus::Editor => SmartResizePane::Editor,
            crate::model::workspace::Focus::Results => SmartResizePane::Results,
            crate::model::workspace::Focus::Explorer => SmartResizePane::Explorer,
        }
    };
    let explorer = layout.resize_bounds(crate::model::workspace::PaneSplit::ExplorerWidth);
    let editor = layout.resize_bounds(crate::model::workspace::PaneSplit::EditorHeight);
    let redis = redis_layout.and_then(|layout| layout.resize_bounds());
    match decide(source, direction, explorer, editor, redis) {
        SmartResizeDecision::Internal { split, size } => {
            let mut metrics = layout.pane_metrics;
            metrics.redis_keys_width = redis_layout.and_then(|redis| redis.keys_width);
            apply_action(app, runtime, Action::PaneLayoutChanged(metrics));
            apply_action(app, runtime, Action::SetPaneSize { split, size });
        }
        SmartResizeDecision::Boundary(direction) if crate::terminal::kitty::available() => {
            let _ = crate::terminal::kitty::resize_window(direction, 3).await;
        }
        SmartResizeDecision::Boundary(_) | SmartResizeDecision::Blocked => {}
    }
}

async fn handle_smart_maximize(app: &mut App) {
    if app.overlay.is_some() || app.omni.is_some() {
        return;
    }
    if !crate::terminal::kitty::available() {
        app.pane_maximized = !app.pane_maximized;
        return;
    }
    match crate::terminal::kitty::toggle_maximized().await {
        Ok(target) => app.pane_maximized = target.unwrap_or(!app.pane_maximized),
        Err(error) => {
            app.notify_warning("Kitty", format!("Could not synchronize pane zoom: {error}"))
        }
    }
}

fn is_candidate_grid_key(key: KeyEvent) -> bool {
    if !key.modifiers.is_empty() || matches!(key.kind, KeyEventKind::Release) {
        return false;
    }
    matches!(
        key.code,
        KeyCode::Char('h' | 'j' | 'k' | 'l' | 'H' | 'L' | 'M' | 'G')
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
    )
}

// Look ahead without consuming unrelated keys, paste, resize or read errors.
// The event loop sees them after the grid and its hit targets have been drawn.
fn next_grid_key<S>(events: &mut Peekable<S>) -> Option<KeyEvent>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    match Pin::new(events)
        .next_if(|event| matches!(event, Ok(Event::Key(key)) if is_candidate_grid_key(*key)))
        .now_or_never()
    {
        Some(Some(Ok(Event::Key(key)))) => Some(key),
        _ => None,
    }
}

impl Tui {
    pub(super) async fn handle_input(
        &mut self,
        event: Event,
        app: &mut App,
        runtime: &mut Runtime,
        events: &mut Peekable<EventStream>,
    ) -> bool {
        let mut redraw = false;
        match event {
            Event::Key(mut key) => {
                redraw |= self.state.text_gesture.borrow().is_some();
                self.state.cancel_mouse_gesture();
                if self.state.terminal_selection_mode && key.code == KeyCode::Esc {
                    match self.terminal.set_mouse_capture(true) {
                        Ok(()) => self.state.terminal_selection_mode = false,
                        Err(error) => app.notify_warning(
                            "Terminal",
                            format!("Could not restore mouse capture: {error}"),
                        ),
                    }
                    return true;
                }
                redraw |= self.state.pane_resize_drag.borrow_mut().take().is_some();
                let started = std::time::Instant::now();
                for index in 0..GRID_INPUT_BATCH_MAX_EVENTS {
                    let Some(action) = self.keymap.map(key, app) else {
                        break;
                    };
                    let navigation = is_grid_navigation_action(&action);
                    redraw |= self.handle_key_action(app, runtime, action).await;
                    if !navigation
                        || app.should_quit
                        || index + 1 == GRID_INPUT_BATCH_MAX_EVENTS
                        || started.elapsed() >= GRID_INPUT_BATCH_BUDGET
                    {
                        break;
                    }
                    let Some(next) = next_grid_key(events) else {
                        break;
                    };
                    key = next;
                }
            }
            Event::Mouse(mouse) => {
                if !matches!(mouse.kind, MouseEventKind::Moved) {
                    self.keymap.clear_pending();
                    app.cancel_editor_leader();
                }
                let was_pane_drag = self.state.pane_resize_drag.borrow().is_some();
                let before_text_gesture = *self.state.text_gesture.borrow();
                if let Some(action) = map_mouse(mouse, &self.state, app) {
                    redraw |= apply_mapped_action(app, runtime, action);
                }
                redraw |= was_pane_drag != self.state.pane_resize_drag.borrow().is_some();
                redraw |= before_text_gesture != *self.state.text_gesture.borrow();
            }
            Event::Paste(value) => {
                self.keymap.clear_pending();
                app.cancel_editor_leader();
                redraw |= self.state.text_gesture.borrow().is_some();
                self.state.cancel_mouse_gesture();
                redraw |= self.state.pane_resize_drag.borrow_mut().take().is_some();
                for action in map_paste(value, app) {
                    apply_action(app, runtime, action);
                    redraw = true;
                }
            }
            Event::Resize(_, _) | Event::FocusGained | Event::FocusLost => {
                self.keymap.clear_pending();
                app.cancel_editor_leader();
                self.state.cancel_mouse_gesture();
                self.state.pane_resize_drag.borrow_mut().take();
                self.state.grid_scrollbar_drag.borrow_mut().take();
                self.state.relation_resize.borrow_mut().take();
                self.cursor_style = None;
                redraw = true;
            }
        }
        redraw || self.sequence_changed(app, std::time::Instant::now())
    }

    async fn handle_key_action(
        &mut self,
        app: &mut App,
        runtime: &mut Runtime,
        action: Action,
    ) -> bool {
        match action {
            Action::SmartFocusPane(direction) => {
                handle_smart_focus(app, runtime, &self.terminal, direction).await;
            }
            Action::SmartResizePane(direction) => {
                handle_smart_resize(app, runtime, &self.terminal, direction).await;
            }
            Action::SmartTogglePaneMaximized => handle_smart_maximize(app).await,
            Action::ToggleTerminalSelection => {
                if !self.terminal.mouse_captured() {
                    app.notify_warning("Terminal", "Mouse capture is disabled (--mouse off)");
                } else {
                    match self.terminal.set_mouse_capture(false) {
                        Ok(()) => {
                            self.state.terminal_selection_mode = true;
                            app.notify_info(
                                "Terminal selection",
                                "Mouse released for terminal selection. Press Esc to return.",
                            );
                        }
                        Err(error) => app.notify_warning(
                            "Terminal",
                            format!("Could not release mouse capture: {error}"),
                        ),
                    }
                }
            }
            action => return apply_mapped_action(app, runtime, action),
        }
        true
    }
}

fn apply_mapped_action(app: &mut App, runtime: &mut Runtime, action: Action) -> bool {
    if is_grid_navigation_action(&action) {
        let before = app.active_grid_navigation_state();
        apply_action(app, runtime, action);
        before != app.active_grid_navigation_state()
    } else {
        apply_action(app, runtime, action);
        true
    }
}

#[cfg(test)]
mod grid_input_batch_tests {
    use super::{is_candidate_grid_key, is_grid_navigation_action, next_grid_key};
    use crate::action::Action;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use futures_util::{StreamExt, stream};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    #[test]
    fn candidate_keys_are_limited_to_unmodified_grid_navigation() {
        for code in [
            KeyCode::Char('h'),
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Char('l'),
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
        ] {
            assert!(is_candidate_grid_key(key(code)));
        }
        assert!(!is_candidate_grid_key(KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL,
        )));
        assert!(!is_candidate_grid_key(KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )));
        assert!(!is_candidate_grid_key(key(KeyCode::Char('x'))));
    }

    #[tokio::test]
    async fn grid_lookahead_preserves_order_and_leaves_other_events_for_the_loop() {
        let up = key(KeyCode::Up);
        let down = key(KeyCode::Down);
        for other in [
            Event::Key(key(KeyCode::Esc)),
            Event::Paste("text".into()),
            Event::Resize(80, 25),
        ] {
            let mut events = stream::iter([
                Ok(Event::Key(up)),
                Ok(other.clone()),
                Ok(Event::Key(down)),
                Err(std::io::Error::other("input failed")),
            ])
            .peekable();
            assert_eq!(next_grid_key(&mut events), Some(up));
            assert_eq!(next_grid_key(&mut events), None);
            assert_eq!(events.next().await.unwrap().unwrap(), other);
            assert_eq!(next_grid_key(&mut events), Some(down));
            assert_eq!(next_grid_key(&mut events), None);
            assert_eq!(
                events.next().await.unwrap().unwrap_err().to_string(),
                "input failed"
            );
            assert!(events.next().await.is_none());
        }
        assert_eq!(next_grid_key(&mut stream::pending().peekable()), None);
    }

    #[test]
    fn only_grid_actions_are_eligible_for_batching() {
        assert!(is_grid_navigation_action(&Action::GridMove {
            rows: 1,
            columns: 0,
        }));
        assert!(is_grid_navigation_action(&Action::GridScrollRows {
            direction: 1,
            amount: crate::model::tab::GridScrollAmount::Lines(3),
        }));
        assert!(!is_grid_navigation_action(&Action::Focus(
            crate::model::workspace::Focus::Results,
        )));
        assert!(!is_grid_navigation_action(&Action::GridSelect {
            row: 1,
            column: 0,
        }));
    }
}
