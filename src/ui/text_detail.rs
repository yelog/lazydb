use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Padding, Paragraph},
};

use super::{
    HitRegion, HitTarget, UiState, panel_block,
    read_only_sql::{ReadOnlySqlEditor, text_viewport},
    theme::Theme,
};
use crate::{
    app::App,
    model::{
        editor::{EditorMode, EditorPromptKind},
        editor_language::EditorLanguage,
        text_detail::TextDetailState,
    },
    security::sanitize_terminal_text,
};

pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &TextDetailState,
    theme: Theme,
    state: &mut UiState,
) {
    let popup = super::centered(
        area,
        area.width.saturating_sub(6).max(30),
        area.height.saturating_sub(4).max(8),
    );
    frame.render_widget(Clear, popup);
    let title = format!(" {} ", sanitize_terminal_text(&view.title));
    let mut block = panel_block(&title, true, theme);
    let inner = block.inner(popup);
    let footer_height = 2.min(inner.height.saturating_sub(1));
    block = block.padding(Padding::bottom(footer_height));
    let session_id = view.session_id;
    let Ok(line_count) = app.editor_line_count(session_id) else {
        return;
    };
    let viewport = text_viewport(
        block.inner(popup),
        line_count,
        true,
        app.editor_prompt_active(session_id),
    );
    let Ok(snapshot) = app.text_detail_snapshot(session_id, viewport) else {
        return;
    };
    state.text_detail_viewport = Some((session_id, viewport));
    let mode = match (snapshot.prompt.as_ref().map(|p| p.kind), snapshot.mode) {
        (Some(EditorPromptKind::Command), _) => "COMMAND",
        (Some(_), _) => "SEARCH",
        (_, EditorMode::VisualChar) => "VISUAL",
        (_, EditorMode::VisualLine) => "VISUAL LINE",
        (_, EditorMode::VisualBlock) => "VISUAL BLOCK",
        _ => "NORMAL",
    };
    let language = match view.language {
        EditorLanguage::Json => "  JSON",
        EditorLanguage::Yaml => "  YAML",
        EditorLanguage::Sql(_) => "  SQL",
        EditorLanguage::Plain => "",
    };
    let status = format!(
        " READ ONLY{language}  {mode}  {}:{} ",
        snapshot.cursor.line + 1,
        snapshot.cursor.column + 1
    );
    if inner.width > title.cell_width().saturating_add(status.cell_width()) {
        block = block.title_top(Line::raw(status).right_aligned());
    }
    ReadOnlySqlEditor {
        session_id,
        snapshot: &snapshot,
        block,
        focused: true,
        show_line_numbers: true,
    }
    .render(frame, popup, theme, state);

    if footer_height < 2 {
        return;
    }
    let footer = Rect::new(
        inner.x,
        inner.bottom() - footer_height,
        inner.width,
        footer_height,
    );
    let button_style = Style::new().fg(theme.action).add_modifier(Modifier::BOLD);
    let hint = if snapshot.prompt.is_some() {
        "Enter confirm   Esc cancel"
    } else if snapshot.mode == EditorMode::Normal {
        "h/j/k/l move   / ? search   v/V select   y copy   Esc/q close"
    } else {
        "y copy selection   Esc cancel selection"
    };
    let mut line = Line::default();
    for (label, target) in [
        (" Copy all ", HitTarget::TextDetailCopyAll),
        (" Close ", HitTarget::TextDetailClose),
    ] {
        let x = footer.x.saturating_add(line.width() as u16);
        let width = label.cell_width().min(footer.right().saturating_sub(x));
        if width > 0 {
            state.hit_regions.push(HitRegion {
                area: Rect::new(x, footer.bottom() - 1, width, 1),
                target,
            });
        }
        line.push_span(Span::styled(label, button_style));
        line.push_span("  ");
    }
    line.push_span(Span::styled(hint, Style::new().fg(theme.muted)));
    frame.render_widget(
        Paragraph::new(line).block(
            Block::new()
                .borders(Borders::TOP)
                .border_style(Style::new().fg(theme.border))
                .style(Style::new().bg(theme.surface_raised)),
        ),
        footer,
    );
}
