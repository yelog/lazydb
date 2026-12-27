use super::{
    App, Focus, HitRegion, HitTarget, Theme, UiState, WorkspaceEmptyState,
    shortcut_hints::{self, ShortcutHint},
};
use crate::model::explorer::ExplorerNodeId;
use ratatui::{
    Frame,
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

/// Use the same binding and mouse dispatch as the footer. The editor accepts
/// Tab as text in Insert mode, so the way back to Explorer is Shift-Tab.
fn sql_hints(app: &App) -> Vec<ShortcutHint<'static>> {
    let write = if app.active_console_is_search_rest() {
        "Write request"
    } else {
        "Write SQL"
    };
    let primary = match app.focus {
        Focus::Explorer => shortcut_hints::bound(app, "focus-next-pane", write),
        Focus::Results => shortcut_hints::bound(app, "focus-previous-pane", write),
        Focus::Editor if !app.has_editor_profile() => {
            shortcut_hints::bound(app, "focus-previous-pane", "Explorer")
        }
        Focus::Editor if app.is_editor_target_switch_pending() => None,
        Focus::Editor => shortcut_hints::bound(app, "run-statement", "Run"),
    };
    [primary, shortcut_hints::bound(app, "omni", "Find")]
        .into_iter()
        .flatten()
        .collect()
}

fn hints(
    frame: &mut Frame<'_>,
    area: Rect,
    actions: &[ShortcutHint<'_>],
    state: &mut UiState,
    theme: Theme,
) {
    shortcut_hints::render_interactive(
        frame,
        area,
        actions,
        theme,
        theme.surface,
        Alignment::Center,
        state,
    );
}

pub(super) fn result(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    theme: Theme,
    state: &mut UiState,
) {
    if area.is_empty() {
        return;
    }
    let actions = sql_hints(app);
    let label = if !app.has_editor_profile() {
        "Write SQL offline or add a connection in Explorer"
    } else if app.is_editor_target_switch_pending() {
        "Switching connection"
    } else if app.active_console_is_search_rest() {
        "Run a request to see the response"
    } else if app.active_console().execution_target.is_none() {
        "Choose a connection when you run SQL"
    } else {
        "Run a statement to see results"
    };
    let y = area.y + area.height.saturating_sub(2) / 2;
    if area.height > 1 || actions.is_empty() {
        frame.render_widget(
            Paragraph::new(label)
                .style(Style::new().fg(theme.muted).bg(theme.surface))
                .alignment(Alignment::Center),
            Rect::new(area.x, y, area.width, 1),
        );
    }
    if !actions.is_empty() {
        hints(
            frame,
            Rect::new(area.x, y + u16::from(area.height > 1), area.width, 1),
            &actions,
            state,
            theme,
        );
    }
}

pub(super) fn profiles(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    theme: Theme,
    state: &mut UiState,
) {
    if area.is_empty() {
        return;
    }
    let row = Rect::new(area.x, area.y, area.width, 1);
    let mut line = Line::default();
    if app.focus == Focus::Explorer {
        line.push_span(Span::styled(
            " Enter",
            Style::new().fg(theme.action).add_modifier(Modifier::BOLD),
        ));
    }
    line.push_span(Span::raw(" New connection"));
    frame.render_widget(
        Paragraph::new(line).style(Style::new().fg(theme.text).bg(theme.selection)),
        row,
    );
    state.hit_regions.push(HitRegion {
        area: row,
        target: HitTarget::ExplorerRow(ExplorerNodeId::EmptyProfiles),
    });
    if area.height > 1 {
        frame.render_widget(
            Paragraph::new(" No profiles").style(Style::new().fg(theme.muted)),
            Rect::new(area.x, area.y + 1, area.width, 1),
        );
    }
}

/// On compact terminals Explorer occupies the whole screen. Use only space
/// below its last row so scrolling, row numbers and mouse targets stay intact.
pub(super) fn below_tree(
    frame: &mut Frame<'_>,
    area: Rect,
    used: u16,
    app: &App,
    theme: Theme,
    state: &mut UiState,
) {
    if area.height < used + 4 {
        return;
    }
    let y = area.y + used + 2;
    let row = Rect::new(area.x, y, area.width, 1);
    if let Some(workspace) = WorkspaceEmptyState::for_app(app) {
        frame.render_widget(
            Paragraph::new(workspace.instruction(true))
                .alignment(Alignment::Center)
                .style(Style::new().fg(theme.muted)),
            row,
        );
        workspace_hints(
            frame,
            Rect::new(area.x, y + 1, area.width, 1),
            app,
            theme,
            state,
        );
    } else if app.profiles.is_empty() && app.active_console_opt().is_some() {
        hints(frame, row, &sql_hints(app), state, theme);
    }
}

pub(super) fn workspace_hints(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    theme: Theme,
    state: &mut UiState,
) {
    let actions = [
        shortcut_hints::bound(app, "omni", "Find"),
        shortcut_hints::bound(app, "open-consoles", "Consoles"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    hints(frame, area, &actions, state, theme);
}
