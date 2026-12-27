use super::{HitRegion, HitTarget, Theme, UiState, centered, dialog, panel_block};
use crate::{app::App, data_ops::csv_import::Column, security::sanitize_terminal_text};
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::{Clear, Paragraph},
};

fn column(c: &Column) -> String {
    let null = if c.nullable { "nullable" } else { "required" };
    let attr = if c.generated {
        "generated"
    } else if c.identity {
        "identity"
    } else if !c.supported() {
        "unsupported"
    } else {
        ""
    };
    let default = c.default.as_ref().map_or(String::new(), |s| {
        format!(" default {}", s.chars().take(60).collect::<String>())
    });
    sanitize_terminal_text(&format!("{} · {} · {null}{default} {attr}", c.name, c.ty))
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    state: &mut UiState,
    theme: Theme,
) {
    let Some(form) = &app.csv_import else {
        return;
    };
    let popup = centered(area, 104, 32);
    frame.render_widget(Clear, popup);
    let block = panel_block(" IMPORT CSV · APPEND ", true, theme);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.is_empty() {
        return;
    }
    let accent = Style::new().fg(theme.accent).add_modifier(Modifier::BOLD);
    let warning = Style::new().fg(theme.warning);
    let path = &form.target.table.native_path;
    let profile = &form.target.profile;
    let target = sanitize_terminal_text(&format!(
        "{:?} · {} · {}.{} · {}",
        profile.environment, profile.name, path[1], path[2], path[0]
    ))
    .replace('\n', "<LF>")
    .replace('\t', "<TAB>");
    // Measure and draw the same cell-wrapped lines. On a small terminal a
    // long connection name must not hide the table and database off-screen.
    let mut target_lines = super::wrap_cells(&target, usize::from(inner.width))
        .into_iter()
        .map(|line| Line::styled(line, accent))
        .collect::<Vec<_>>();
    let heading = if target_lines.len() <= usize::from(inner.height.saturating_sub(5).clamp(1, 3)) {
        std::mem::take(&mut target_lines)
    } else {
        vec![Line::styled(
            format!("{:?} · Target in details ↓", profile.environment),
            accent,
        )]
    };
    let [head, body, buttons, help] = Layout::vertical([
        Constraint::Length(heading.len() as u16),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    frame.render_widget(Paragraph::new(heading), head);
    let mut lines = Vec::<Line<'static>>::new();
    let mut actions = Vec::new();
    let hints;
    if !form.message.is_empty() {
        lines.push(Line::styled(form.message.clone(), warning));
    }
    if form.done || form.pending.is_some() {
        if !form.done {
            lines.push(Line::styled(
                if form.cancelling {
                    "Cancellation requested. Waiting for final status…"
                } else if form.plan.is_some() {
                    "Appending in one transaction…"
                } else if form.mapping.is_some() {
                    "Validating the full CSV…"
                } else {
                    "Reading CSV and table metadata…"
                },
                accent,
            ));
        }
        lines.push(Line::from(format!(
            "Read {} · processed in transaction {}",
            form.report.read, form.report.processed
        )));
        if let Some(plan) = &form.plan {
            lines.push(Line::from(format!(
                "Expected {} · unprocessed {}",
                plan.rows,
                plan.rows.saturating_sub(form.report.processed)
            )));
        }
        lines.extend(target_lines);
        actions.push((if form.done { "Close" } else { "Cancel" }, KeyCode::Esc));
        hints = if form.done {
            "Enter / Esc close"
        } else {
            "Ctrl-C / Esc request cancellation"
        };
    } else if let Some(mapping) = &form.mapping {
        if let Some(plan) = &form.plan {
            lines.push(Line::styled(
                format!("{} records checked · 0 errors · one transaction", plan.rows),
                accent,
            ));
            if let Some(word) = &form.word {
                lines.push(Line::styled(
                    format!("Type {word} on Append  › {}", form.typed),
                    warning,
                ));
            }
            lines.push(Line::styled("Keys, triggers and concurrent changes can reject rows. Sequences and external effects may survive rollback.",warning));
            actions.push(("Cancel", KeyCode::Esc));
            actions.push((
                "Append",
                if form.append {
                    KeyCode::Enter
                } else {
                    KeyCode::Tab
                },
            ));
            hints = "Tab choose · Enter confirm · PgUp/PgDn details · Esc back";
        } else {
            actions.push(("Back", KeyCode::Esc));
            actions.push(("Validate", KeyCode::Enter));
            hints = "↑↓ source · ←→ map · PgUp/PgDn preview · Enter validate · Esc back";
        }
        lines.extend(target_lines);
        if mapping.unresolved > 0 {
            lines.push(Line::styled(
                format!(
                    "Previous commit outcome unknown. Verify {} rows before appending",
                    mapping.unresolved
                ),
                warning,
            ));
        }
        if form.filtered {
            lines.push(Line::styled(
                "Append affects the entire table. New rows may not match the current WHERE filter.",
                warning,
            ));
        }
        for example in &form.report.examples {
            lines.push(Line::styled(example.clone(), warning));
        }
        lines.push(Line::from(format!(
            "{} · {} bytes · {} · {}",
            sanitize_terminal_text(form.path.value()),
            mapping.size(),
            mapping.encoding(),
            form.options.nulls.label()
        )));
        lines.push(Line::styled("Source → Target", accent));
        for (i, (name, dest)) in mapping.names.iter().zip(&mapping.destinations).enumerate() {
            let selected = form.plan.is_none() && i == form.field;
            let dest = dest.map_or_else(|| "Ignore".into(), |j| column(&mapping.columns()[j]));
            lines.push(Line::styled(
                format!(
                    "{} #{} {} → {}",
                    if selected { "›" } else { " " },
                    i + 1,
                    sanitize_terminal_text(name),
                    dest
                ),
                if selected { accent } else { Style::default() },
            ));
        }
        for (i, c) in mapping.columns().iter().enumerate() {
            if !mapping.destinations.contains(&Some(i)) {
                lines.push(Line::from(format!("Omitted → {}", column(c))));
            }
        }
        lines.push(Line::styled(
            "Preview · first 20 records · text in quotes",
            accent,
        ));
        for sample in &mapping.samples {
            lines.push(Line::from(sanitize_terminal_text(sample)));
        }
    } else {
        let mut name = form
            .path
            .value()
            .chars()
            .take(form.path.cursor())
            .collect::<String>();
        if form.field == 0 {
            name.push('▏');
        }
        name.extend(form.path.value().chars().skip(form.path.cursor()));
        for (i, text) in [
            format!("Local file   {}", sanitize_terminal_text(&name)),
            format!(
                "Header       {}",
                if form.options.header {
                    "Yes"
                } else {
                    "No · map manually"
                }
            ),
            format!("NULL rule    {}", form.options.nulls.label()),
        ]
        .into_iter()
        .enumerate()
        {
            lines.push(Line::styled(
                format!("{} {text}", if i == form.field { "›" } else { " " }),
                if i == form.field {
                    accent
                } else {
                    Style::default()
                },
            ));
        }
        lines.push(Line::from(
            "UTF-8 with optional BOM · comma delimiter · double quotes · LF or CRLF",
        ));
        lines.push(Line::from(
            "64 MiB · 100,000 records · 1 MiB per record · 256 KiB per field · 5 min",
        ));
        lines.push(Line::styled(
            "Preview and validation never insert rows.",
            accent,
        ));
        lines.extend(target_lines);
        actions.push(("Cancel", KeyCode::Esc));
        actions.push(("Preview", KeyCode::Enter));
        hints = "Tab field · Space change · Enter preview · Esc cancel";
    }
    super::data_ops::render_scrolled(frame, body, lines, form.scroll, theme);
    let controls = actions
        .iter()
        .map(|(label, _)| dialog::DialogButton {
            label,
            tone: if *label == "Append" {
                dialog::DialogTone::Danger
            } else {
                dialog::DialogTone::Normal
            },
            emphasis: dialog::DialogEmphasis::Secondary,
            enabled: !form.cancelling,
        })
        .collect::<Vec<_>>();
    let selected = if form.plan.is_some() {
        usize::from(form.append)
    } else {
        1
    };
    for region in dialog::render_actions(
        frame,
        buttons,
        &controls,
        selected.min(controls.len() - 1),
        theme,
    ) {
        state.hit_regions.push(HitRegion {
            area: region.area,
            target: HitTarget::CsvKey(actions[region.index].1),
        });
    }
    frame.render_widget(
        Paragraph::new(hints).style(Style::new().fg(theme.muted)),
        help,
    );
}
