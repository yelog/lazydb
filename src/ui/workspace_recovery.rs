use super::*;
use crate::model::{transaction::DeferredIntent, workspace_recovery::RecoveryView};
use crate::persistence::workspace::recovery::{Finish, Row};

fn label(app: &App, row: &Row) -> String {
    let profile = row.profile.map_or_else(
        || "unbound".into(),
        |id| {
            app.profiles
                .iter()
                .find(|p| p.id == id)
                .map_or_else(|| id.to_string(), |p| p.name.clone())
        },
    );
    sanitize_terminal_text(&format!(
        "{} • {} • {} • {}",
        row.name, profile, row.source, row.change
    ))
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &RecoveryView,
    theme: Theme,
) {
    let popup = centered(
        area,
        area.width.saturating_sub(2).min(110),
        area.height.saturating_sub(2).min(32),
    );
    frame.render_widget(Clear, popup);
    let title = if view.export.is_some() {
        " EXPORT DRAFTS "
    } else if view.leave.is_some() {
        " UNSAVED DRAFTS "
    } else if let Some((choice, _)) = view.report.preview {
        match choice {
            Finish::Merge => " PREVIEW • MERGE RECOVERY ",
            Finish::Original => " PREVIEW • RETURN TO ORIGINAL ",
        }
    } else {
        " WORKSPACE RECOVERY "
    };
    let block = Block::default()
        .title(title)
        .title_style(theme.title(true))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::new().fg(theme.text).bg(theme.surface_raised));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let regions = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).split(inner);
    let mut lines = Vec::new();
    let hint = if view.busy {
        lines.push(Line::raw("Working…"));
        ""
    } else if let Some(input) = &view.export {
        lines.push(Line::raw(
            "Existing destination folder for a new private directory",
        ));
        lines.push(Line::raw(
            "Readable SQL and MongoDB drafts will be saved as plain text.",
        ));
        let mut value = input.value().chars().collect::<Vec<_>>();
        value.insert(input.cursor(), '│');
        lines.push(Line::styled(
            sanitize_terminal_text(&value.into_iter().collect::<String>()),
            Style::new().fg(theme.action),
        ));
        lines.push(Line::raw(sanitize_terminal_text(&view.report.message)));
        "Enter export   Esc back"
    } else if let Some(intent) = view.leave {
        let verb = match intent {
            DeferredIntent::Quit => "quit",
            DeferredIntent::Restart => "restart",
            _ => "close tabs",
        };
        lines.push(Line::styled(
            "Drafts are in memory only.",
            Style::new().fg(theme.warning),
        ));
        lines.push(Line::raw(format!("Export before you {verb} or return to editing. Quitting without exporting will lose unsaved changes.")));
        "Enter/Esc stay   e export and continue   d discard"
    } else if let Some((choice, _)) = view.report.preview {
        lines.push(Line::styled(
            sanitize_terminal_text(&view.report.message),
            Style::new().fg(theme.warning),
        ));
        for row in &view.report.rows {
            let action = match (choice, row.source) {
                (Finish::Original, "recovery") if row.change == "added" => "HIDE",
                (Finish::Original, "conflict") => "KEEP ON DISK",
                (Finish::Original, "original") => "RESTORE",
                (Finish::Original, _) => "ORIGINAL",
                (Finish::Merge, "original") => "REMOVE",
                (Finish::Merge, "conflict") if row.change.starts_with("keep both") => "COPY",
                (Finish::Merge, "conflict") => "KEEP ON DISK",
                _ => "KEEP",
            };
            lines.push(Line::raw(format!(
                "{action}  {}  [{}]",
                label(app, row),
                row.id
            )));
        }
        "↑↓ scroll   Esc keep recovery   e export   Enter confirm"
    } else if view.detail
        && let Some(row) = view.report.rows.get(view.selected)
    {
        lines.push(Line::styled(label(app, row), theme.title(true)));
        lines.push(Line::raw(sanitize_terminal_text(
            &row.path.to_string_lossy(),
        )));
        if let Some(text) = &row.text {
            lines.extend(
                text.lines()
                    .map(|line| Line::raw(sanitize_terminal_text(line))),
            );
        } else {
            lines.push(Line::raw(
                "Check backups or F7. Unexecuted edits may be unavailable.",
            ));
        }
        if row.mongo || row.text.is_none() {
            "↑↓ scroll   Esc back   e export   r retry"
        } else {
            "↑↓ scroll   Esc back   c unbound copy   e export"
        }
    } else {
        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(regions[0]);
        frame.render_widget(
            Paragraph::new(sanitize_terminal_text(&view.report.message))
                .wrap(Wrap { trim: false })
                .style(Style::new().fg(theme.warning)),
            chunks[0],
        );
        let mut list = ratatui::widgets::ListState::default().with_selected(Some(view.selected));
        frame.render_stateful_widget(
            List::new(
                view.report
                    .rows
                    .iter()
                    .map(|row| ListItem::new(label(app, row))),
            )
            .highlight_symbol("> ")
            .highlight_style(Style::new().fg(theme.on_accent()).bg(theme.accent)),
            chunks[1],
            &mut list,
        );
        let path = if let Some(row) = view.report.rows.get(view.selected) {
            &row.path
        } else {
            &view.report.manifest
        };
        frame.render_widget(
            Paragraph::new(sanitize_terminal_text(&path.to_string_lossy()))
                .wrap(Wrap { trim: false })
                .style(Style::new().fg(theme.muted)),
            chunks[2],
        );
        if app.workspace_status.recovery.is_some() {
            "↑↓ pick  Enter details  r retry  e export\nm merge preview  o original preview  Esc stay"
        } else {
            "↑↓ pick  Enter details  r retry  e export  Esc stay"
        }
    };
    if !lines.is_empty() {
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((view.scroll as u16, 0)),
            regions[0],
        );
    }
    frame.render_widget(
        Paragraph::new(hint)
            .wrap(Wrap { trim: false })
            .style(Style::new().fg(theme.action)),
        regions[1],
    );
}
