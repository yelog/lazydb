use super::*;
use crate::model::favorites::SaveFavorite;

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &SaveFavorite,
    theme: Theme,
    state: &mut UiState,
) {
    let popup = centered(
        area,
        area.width.saturating_sub(2).min(88),
        area.height.saturating_sub(2).min(20),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(if view.review.is_some() {
            " REVIEW SQL FAVORITE "
        } else {
            " SAVE SQL AS FAVORITE "
        })
        .title_style(theme.title(true))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::new().fg(theme.text).bg(theme.surface_raised));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height < 6 || inner.width < 18 {
        frame.render_widget(Paragraph::new("Resize or press Esc"), inner);
        return;
    }
    let regions = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(2),
        Constraint::Length(2),
    ])
    .split(inner);
    let sql = view.sql().unwrap_or_default();
    let source = if view.full_buffer {
        "Full buffer"
    } else {
        view.source
    };
    frame.render_widget(
        Paragraph::new(format!("{source} · {} lines", sql.lines().count())),
        regions[0],
    );
    let location = if view.project {
        "Project · .lazydb/queries · may enter Git"
    } else {
        "Personal · favorites/"
    };
    frame.render_widget(
        Paragraph::new(location).style(Style::new().fg(if view.project {
            theme.warning
        } else {
            theme.action
        })),
        regions[1],
    );
    let mut preview = Vec::new();
    if let Some(plan) = &view.review {
        frame.render_widget(
            Paragraph::new(format!(
                "Name: {}",
                sanitize_terminal_text(view.name.value())
            )),
            regions[2],
        );
        preview.push(Line::styled(
            sanitize_terminal_text(&plan.path.to_string_lossy()),
            Style::new().fg(theme.action),
        ));
    } else {
        render_text_input(
            frame,
            regions[2],
            "Name: ",
            &view.name,
            Style::new().fg(theme.text).bg(theme.surface_raised),
            state,
        );
    }
    let prefix = sql.chars().take(512).collect::<String>();
    let text = sanitize_terminal_text(&prefix);
    preview.extend(text.lines().map(Line::raw));
    frame.render_widget(
        Paragraph::new(preview).wrap(Wrap { trim: false }),
        regions[3],
    );
    let notice = view
        .error
        .as_deref()
        .unwrap_or("Plain SQL may include sensitive literals. Check before saving.");
    frame.render_widget(
        Paragraph::new(sanitize_terminal_text(notice))
            .wrap(Wrap { trim: false })
            .style(Style::new().fg(theme.warning)),
        regions[4],
    );
    let hint = if view.pending.is_some() {
        "Working…"
    } else if view.review.is_some() {
        "Enter save new file   Esc back"
    } else if view.buffer.is_some() {
        "Tab location   Ctrl-f toggle full buffer\nEnter review   Esc cancel"
    } else {
        "Tab location   Enter review   Esc cancel"
    };
    frame.render_widget(
        Paragraph::new(hint)
            .wrap(Wrap { trim: false })
            .style(Style::new().fg(theme.action)),
        regions[5],
    );
}
