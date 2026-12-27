use super::*;
use crate::model::explain::{State, View};
use ratatui::widgets::Wrap;

const POPUP_WIDTH: u16 = 116;

fn clean(s: &str) -> String {
    sanitize_terminal_text(s).replace(['\n', '\r', '\t'], " ")
}

fn title(v: &View, width: usize) -> String {
    let draft = &v.request.draft;
    let prefix = format!(
        "{:?} · {} · {} · ",
        v.context.environment,
        execution_confirm::sql_scope_label(draft.scope),
        clean(&v.context.connection_label)
    );
    let database = clean(&draft.target.database);
    if prefix.width() + database.width() > width
        && draft.dialect == crate::sql::SqlDialect::Sqlite
        && let Some(file) = std::path::Path::new(&database)
            .file_name()
            .and_then(|s| s.to_str())
        && file != database
    {
        return format!("{prefix}…/{file}");
    }
    format!("{prefix}{database}")
}

// Review and raw output must scroll by displayed lines. A query or plan
// consisting of a single long line must still be readable to the very end.
fn wrapped(v: &View, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut push = |text: &str| {
        if text.is_empty() {
            lines.push(String::new());
        } else {
            lines.extend(wrap_cells(&clean(text), width.max(1)));
        }
    };
    if v.raw || matches!(v.state, State::Review { .. }) {
        let full_title = title(v, usize::MAX);
        if full_title.width() > width {
            push(&full_title);
        }
    }
    match &v.state {
        State::Review { .. } => {
            for line in v.request.draft.sql.lines() {
                push(line);
            }
        }
        State::Error(error) => push(error),
        State::Loaded(data) if v.raw => {
            push(&data.headings.join(" | "));
            for row in &data.rows {
                push(&row.join(" | "));
            }
        }
        _ => {}
    }
    lines
}

pub(crate) fn line_count(v: &View, terminal_width: u16) -> usize {
    if let State::Loaded(data) = &v.state
        && !v.raw
    {
        return data.rows.len();
    }
    let width = terminal_width
        .saturating_sub(4)
        .min(POPUP_WIDTH)
        .saturating_sub(2);
    wrapped(v, width as usize).len()
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    v: &View,
    icons: icons::IconSet,
    theme: Theme,
) {
    let popup = centered(area, POPUP_WIDTH, 35);
    let inner = dialog::render_frame(frame, popup, " EXPLAIN · Estimated ", theme);
    let zones = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(2),
    ])
    .split(inner);
    let draft = &v.request.draft;
    let sql = if matches!(v.state, State::Review { .. }) {
        "Read-only estimate · j/k scroll".into()
    } else {
        clean(&draft.sql)
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                title(v, zones[0].width as usize),
                Style::new().fg(theme.action),
            ),
            Line::styled(sql, Style::new().fg(theme.muted)),
        ]),
        zones[0],
    );
    let text = wrapped(v, zones[1].width as usize);
    let offset = v.offset.min(text.len().saturating_sub(1));
    let mut lines = text
        .into_iter()
        .skip(offset)
        .take(zones[1].height as usize)
        .map(Line::from)
        .collect::<Vec<_>>();
    let hint = match &v.state {
        State::Review { accept } => {
            if *accept {
                "Cancel   [Explain]   Tab select · Enter confirm · Esc cancel"
            } else {
                "[Cancel]   Explain   Tab select · Enter confirm · Esc cancel"
            }
        }
        State::Waiting => "Requesting estimated plan…   Ctrl-C cancel",
        State::Error(_) => "j/k scroll · Esc back",
        State::Loaded(data) => {
            if !v.raw {
                for (i, row) in data
                    .rows
                    .iter()
                    .enumerate()
                    .skip(v.offset)
                    .take(zones[1].height as usize)
                {
                    let col = if draft.dialect == crate::sql::SqlDialect::Sqlite {
                        3
                    } else {
                        0
                    };
                    if let Some(plan) = &data.plan
                        && let Some(cell) = row.get(col)
                        && let Some(line) =
                            plan.cell(i, col, &clean(cell), zones[1].width, icons, theme)
                    {
                        lines.push(line)
                    } else {
                        lines.push(Line::from(clean(&row.join(" | "))))
                    }
                }
            }
            if data.truncated {
                "Truncated · Raw plan only · j/k scroll · Esc back"
            } else if data.plan.is_none() {
                "Raw plan · j/k scroll · Esc back"
            } else if v.raw {
                "Tab summary · j/k scroll · Esc back"
            } else {
                "Tab raw plan · j/k scroll · Esc back"
            }
        }
    };
    frame.render_widget(
        Paragraph::new(lines).style(Style::new().fg(if matches!(v.state, State::Error(_)) {
            theme.warning
        } else {
            theme.text
        })),
        zones[1],
    );
    frame.render_widget(
        Paragraph::new(hint)
            .wrap(Wrap { trim: true })
            .style(Style::new().fg(theme.action)),
        zones[2],
    );
}
