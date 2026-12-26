use super::*;
use crate::export::{Field, Form, Scope, encode::Format};
use ratatui::widgets::Wrap;

pub(super) fn render(frame: &mut Frame<'_>, area: Rect, form: &Form, theme: Theme) {
    let popup = centered(area, area.width.min(90), area.height.min(23));
    frame.render_widget(Clear, popup);
    let title = if form.review {
        " REVIEW READ-ONLY RE-QUERY "
    } else if form.file {
        " EXPORT RESULTS "
    } else {
        " COPY AS "
    };
    let inner = dialog::render_frame(frame, popup, title, theme);
    let zones = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(3),
    ])
    .split(inner);
    let clean = |s: &str| sanitize_terminal_text(s).replace(['\r', '\n', '\t'], " ");
    let normal = Style::new().fg(theme.text);
    let warn = Style::new().fg(theme.warning);
    let focus = Style::new().fg(theme.action).add_modifier(Modifier::BOLD);
    let marked = |f| if form.focus == f { focus } else { normal };
    let summary = if form.scope == Scope::All {
        warn
    } else {
        focus
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(clean(&form.identity.label), normal),
            Line::styled(form.summary.clone(), summary),
        ]),
        zones[0],
    );
    let mut lines = Vec::new();
    let mut selected = 0;
    let mut add = |key: Field, label: &str, value: String| {
        if key == form.focus {
            selected = lines.len()
        }
        let arrow = if key == form.focus { ">" } else { " " };
        lines.push(Line::styled(
            format!("{arrow} {label:<10} {}", clean(&value)),
            marked(key),
        ));
    };
    let toggle = |v| {
        if v {
            "On".to_string()
        } else {
            "Off".to_string()
        }
    };
    if !form.review {
        for f in form.fields() {
            match f {
                Field::Scope => add(
                    f,
                    "Scope",
                    match form.scope {
                        Scope::Page => "Loaded page",
                        Scope::Row => "Current row",
                        Scope::Selection => "Selected rows",
                        Scope::All => "All matching rows (re-query)",
                    }
                    .into(),
                ),
                Field::Version => add(
                    f,
                    "Version",
                    format!(
                        "{}  ({})",
                        match form.local {
                            None => "Choose",
                            Some(true) => "Local",
                            Some(false) => "Loaded",
                        },
                        form.counts
                    ),
                ),
                Field::Dest => add(
                    f,
                    "Target",
                    if form.file { "New file" } else { "Clipboard" }.into(),
                ),
                Field::Format => add(f, "Format", form.options.format.label().into()),
                Field::Headers => add(f, "Headers", toggle(form.options.headers)),
                Field::Null => add(
                    f,
                    "SQL NULL",
                    if form.options.empty_null {
                        "Empty (merges with empty text)"
                    } else {
                        r"\N"
                    }
                    .into(),
                ),
                Field::Protect => add(
                    f,
                    "Formula",
                    if form.options.protect {
                        "Prefix formula-like text with '"
                    } else {
                        "Preserve original text"
                    }
                    .into(),
                ),
                Field::Path => {
                    let mut value = form.path.value().chars().collect::<Vec<_>>();
                    if form.focus == Field::Path {
                        value.insert(form.path.cursor(), '│');
                        let width = usize::from(inner.width.saturating_sub(14));
                        let offset = value[..form.path.cursor()]
                            .iter()
                            .rev()
                            .take(width)
                            .scan(0, |used, c| {
                                *used += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
                                (*used < width).then_some(())
                            })
                            .count();
                        value.drain(..form.path.cursor().saturating_sub(offset));
                    }
                    add(f, "New file", value.into_iter().collect())
                }
                _ => {}
            }
        }
    }
    let h = usize::from(zones[1].height);
    let end = form.scroll.saturating_add(h).max(selected + 1);
    let mut add_text = |s: &str, style| {
        // Render only the requested window, even for a large SQL buffer.
        for line in s.lines() {
            if lines.len() >= end {
                break;
            }
            let width = usize::from(zones[1].width.max(1));
            let line = sanitize_terminal_text(line);
            let mut rest = line.as_str();
            while !rest.is_empty() && lines.len() < end {
                let value = truncate_to_cells(rest, width);
                if value.is_empty() {
                    break;
                }
                rest = &rest[value.len()..];
                lines.push(Line::styled(value, style));
            }
        }
    };
    if form.review
        && let Some(dest) = &form.reviewed_destination
    {
        add_text(&format!("New file: {}", dest.path.display()), focus);
        add_text(&form.identity.label, normal);
    }
    if form.scope == Scope::All {
        if let Ok(summary) = &form.identity.replay {
            add_text(summary, warn)
        }
    } else if let Err(reason) = &form.identity.replay {
        add_text(&format!("All unavailable: {reason}"), warn);
    } else {
        add_text(
            "All matching rows requires a separate read-only query.",
            normal,
        );
    }
    add_text(&form.detail, normal);
    if form.options.format == Format::Jsonl {
        add_text("Large integers and non-finite floats are strings.", normal)
    }
    if !form.review && !form.preview.is_empty() {
        add_text("Preview · loaded sample", focus);
        add_text(&form.preview.replace('\t', "    "), normal);
    }
    let start = form
        .scroll
        .max((selected + 1).saturating_sub(h))
        .min(lines.len().saturating_sub(h));
    frame.render_widget(
        Paragraph::new(lines.into_iter().skip(start).take(h).collect::<Vec<_>>()),
        zones[1],
    );
    let action = if form.review {
        "Re-query once"
    } else if form.scope == Scope::All {
        "Review"
    } else if form.file {
        "Export"
    } else {
        "Copy"
    };
    let button = |f, title: &str| {
        Span::styled(
            format!("{}[ {title} ]  ", if form.focus == f { ">" } else { " " }),
            marked(f),
        )
    };
    let info = if let Some(error) = form.error.as_ref().or(form.issue.as_ref()) {
        Line::styled(clean(error), warn)
    } else {
        Line::styled("Tab focus · ←/→ change · PgDn details · Esc back", normal)
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                button(Field::Cancel, "Cancel"),
                button(Field::Submit, action),
            ]),
            info,
        ])
        .wrap(Wrap { trim: false }),
        zones[2],
    );
}

pub(super) fn progress(frame: &mut Frame<'_>, area: Rect, app: &App, theme: Theme) {
    let Some(job) = &app.export_job else { return };
    let popup = centered(area, area.width.min(78), area.height.min(11));
    frame.render_widget(Clear, popup);
    let inner = dialog::render_frame(frame, popup, " EXPORT PROGRESS ", theme);
    let mode = if job.cancel.is_cancelled() {
        "Cancellation requested"
    } else if job.replay {
        "Read-only re-query"
    } else {
        "Loaded snapshot"
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(mode, theme.title(true)),
            Line::raw(format!(
                "{} rows · {} bytes · {}s",
                job.rows,
                job.bytes,
                job.start.elapsed().as_secs()
            )),
            Line::raw("Esc background / wait    c cancel    F2 Export Progress"),
            Line::raw(sanitize_terminal_text(&job.path.display().to_string())),
        ])
        .wrap(Wrap { trim: false }),
        inner,
    );
}
