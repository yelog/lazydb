use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph},
};

use crate::{
    app::{App, RecordValues},
    config::RecordViewMode,
    db::{query::ColumnMeta, value::CellValue},
    model::{
        editor::{EditorMode, EditorPromptKind},
        record_view::RecordViewState,
    },
};

use super::{
    HitRegion, HitTarget, UiState, centered, panel_block,
    read_only_sql::{ReadOnlySqlEditor, text_viewport},
    shortcut_hints::{self, ShortcutHint},
    theme::Theme,
};

fn register_toggle_hit(state: &mut UiState, popup: Rect, label: &str) {
    let toggle_width = label.cell_width();
    state.hit_regions.push(HitRegion {
        area: Rect::new(
            popup.right().saturating_sub(1).saturating_sub(toggle_width),
            popup.y,
            toggle_width.min(popup.width.saturating_sub(2)),
            1,
        ),
        target: HitTarget::RecordViewToggleMode,
    });
}

pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &RecordViewState,
    theme: Theme,
    state: &mut UiState,
) {
    let popup = centered(
        area,
        area.width.saturating_sub(6).max(30),
        area.height.saturating_sub(4).max(8),
    );
    frame.render_widget(Clear, popup);
    let toggle_label = match view.mode {
        RecordViewMode::Fields => " Tab -> JSON ",
        RecordViewMode::Json => " Tab -> Fields ",
    };
    let block = panel_block(" RECORD VIEW ", true, theme).title_top(
        Line::from(Span::styled(toggle_label, Style::new().fg(theme.muted)))
            .alignment(Alignment::Right),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    register_toggle_hit(state, popup, toggle_label);

    let Some((columns, values, row, total)) = app.active_record_snapshot() else {
        frame.render_widget(
            Paragraph::new(vec![
                Line::raw("Record no longer available"),
                Line::raw(match view.mode {
                    RecordViewMode::Fields => "Esc/q/v close",
                    RecordViewMode::Json => "Esc/q close",
                }),
            ])
            .style(Style::new().fg(theme.muted).bg(theme.surface_raised)),
            inner,
        );
        return;
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
    let row_summary = format!("ROW {} / {}   {} fields", row + 1, total, columns.len());
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(format!("ROW {} / {}", row + 1, total), theme.title(true)),
            Span::raw(format!("   {} fields", columns.len())),
        ]))
        .style(Style::new().bg(theme.surface_raised)),
        chunks[0],
    );

    match view.mode {
        RecordViewMode::Fields => render_fields(
            frame, chunks[1], chunks[2], app, view, &columns, &values, theme, state,
        ),
        RecordViewMode::Json => render_json(
            frame,
            chunks[0],
            chunks[1],
            chunks[2],
            &row_summary,
            app,
            view,
            theme,
            state,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_fields(
    frame: &mut Frame<'_>,
    body: Rect,
    footer: Rect,
    app: &App,
    view: &RecordViewState,
    columns: &[ColumnMeta],
    values: &RecordValues<'_>,
    theme: Theme,
    state: &mut UiState,
) {
    let field_width = columns
        .iter()
        .map(|column| column.name.chars().count())
        .max()
        .unwrap_or(5)
        .clamp(5, 24);
    let type_width = columns
        .iter()
        .map(|column| column.type_name.chars().count())
        .max()
        .unwrap_or(4)
        .clamp(4, 18);
    let value_width = usize::from(body.width)
        .saturating_sub(field_width + type_width + 6)
        .max(1);
    if let Some(tab) = app.tabs.get(app.active_tab) {
        state.record_view_fields = Some((tab.id(), body.height as usize));
    }
    let offset = view.visible_offset(columns.len(), body.height as usize);
    let items = columns
        .iter()
        .enumerate()
        .skip(offset)
        .take(body.height as usize)
        .map(|(index, column)| {
            let value = values.get(index).unwrap_or(&CellValue::Null);
            let preview = value.display_text(value_width);
            let value_style = match value {
                CellValue::Null => Style::new().fg(theme.muted).add_modifier(Modifier::ITALIC),
                CellValue::Unsupported { .. } => Style::new().fg(theme.warning),
                _ => Style::new().fg(theme.text),
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:<field_width$}  ", column.name), theme.action),
                Span::styled(format!("{:<type_width$}  ", column.type_name), theme.muted),
                Span::styled(
                    crate::security::sanitize_terminal_text(&preview),
                    value_style,
                ),
            ]))
        })
        .collect::<Vec<_>>();
    let list = List::new(items)
        .style(Style::new().bg(theme.surface_raised))
        .highlight_style(Style::new().bg(theme.selection));
    let selected = view.selected_field.checked_sub(offset);
    let mut list_state = ListState::default().with_selected(selected);
    frame.render_stateful_widget(list, body, &mut list_state);

    let mut hints = vec![
        ShortcutHint::new("h/l", "row"),
        ShortcutHint::new("j/k", "field"),
        ShortcutHint::new("Enter", "view"),
        ShortcutHint::new("y", "copy"),
        ShortcutHint::new("Y", "copy row"),
        ShortcutHint::new("f", "JSON"),
        ShortcutHint::new("J", "row JSON"),
    ];
    shortcut_hints::fit_with_trailing(
        &mut hints,
        Some(ShortcutHint::new("Esc", "close")),
        footer.width,
    );
    let layout = shortcut_hints::single_line_layout(
        &hints,
        footer,
        theme,
        theme.surface_raised,
        Alignment::Left,
    );
    for placement in layout.placements {
        let target = match hints[placement.index].key.as_ref() {
            "Enter" => HitTarget::RecordViewViewValue,
            "y" => HitTarget::RecordViewCopyCell,
            "Y" => HitTarget::RecordViewCopyRow,
            "Esc" => HitTarget::RecordViewClose,
            _ => continue,
        };
        state.hit_regions.push(HitRegion {
            area: placement.area,
            target,
        });
    }
    frame.render_widget(Paragraph::new(layout.line), footer);
}

#[allow(clippy::too_many_arguments)]
fn render_json(
    frame: &mut Frame<'_>,
    header: Rect,
    body: Rect,
    footer: Rect,
    row_summary: &str,
    app: &App,
    view: &RecordViewState,
    theme: Theme,
    state: &mut UiState,
) {
    let Some(preview) = view
        .json
        .as_ref()
        .filter(|_| app.record_view_json_preview_current(view))
    else {
        frame.render_widget(
            Paragraph::new(vec![
                Line::raw("Record JSON is not available"),
                Line::raw("Esc/q close"),
            ])
            .style(Style::new().fg(theme.muted).bg(theme.surface_raised)),
            Rect::new(
                header.x,
                header.y,
                header.width,
                header.height + body.height + footer.height,
            ),
        );
        return;
    };
    let session_id = preview.session_id;
    let Ok(line_count) = app.editor_line_count(session_id) else {
        return;
    };
    let viewport = text_viewport(body, line_count, true, app.editor_prompt_active(session_id));
    let Ok(snapshot) = app.text_detail_snapshot(session_id, viewport) else {
        return;
    };
    state.text_detail_viewport = Some((session_id, viewport));

    let mode = match (
        snapshot.prompt.as_ref().map(|prompt| prompt.kind),
        snapshot.mode,
    ) {
        (Some(EditorPromptKind::Command), _) => "COMMAND",
        (Some(_), _) => "SEARCH",
        (_, EditorMode::VisualChar) => "VISUAL",
        (_, EditorMode::VisualLine) => "VISUAL LINE",
        (_, EditorMode::VisualBlock) => "VISUAL BLOCK",
        _ => "NORMAL",
    };
    let language = if preview.formatted {
        "JSON"
    } else {
        "JSON (raw)"
    };
    let status = format!(
        " READ ONLY  {language}  {mode}  {}:{} ",
        snapshot.cursor.line + 1,
        snapshot.cursor.column + 1
    );
    let summary_width = row_summary.cell_width();
    let status_width = status.cell_width();
    if header.width >= summary_width.saturating_add(status_width) {
        let padding = usize::from(header.width - summary_width - status_width);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(row_summary.to_owned(), theme.title(true)),
                Span::raw(" ".repeat(padding)),
                Span::styled(status, Style::new().fg(theme.muted)),
            ]))
            .style(Style::new().bg(theme.surface_raised)),
            header,
        );
    }

    ReadOnlySqlEditor {
        session_id,
        snapshot: &snapshot,
        block: Block::default(),
        focused: true,
        show_line_numbers: true,
    }
    .render(frame, body, theme, state);

    let button_style = Style::new().fg(theme.action).add_modifier(Modifier::BOLD);
    let hint = if snapshot.prompt.is_some() {
        "Enter confirm   Esc cancel"
    } else if snapshot.mode == EditorMode::Normal {
        "h/l records   j/k move   / ? search   v/V select   y copy   Esc/q close"
    } else {
        "y copy selection   Esc cancel selection"
    };
    let mut line = Line::default();
    let mut x = footer.x;
    for (label, target) in [
        (" Copy all ", HitTarget::RecordViewCopyAll),
        (" Close ", HitTarget::RecordViewClose),
    ] {
        let width = label.cell_width().min(footer.right().saturating_sub(x));
        if width > 0 {
            state.hit_regions.push(HitRegion {
                area: Rect::new(x, footer.y, width, 1),
                target,
            });
        }
        line.push_span(Span::styled(label, button_style));
        line.push_span("  ");
        x = x.saturating_add(label.cell_width()).saturating_add(2);
    }
    line.push_span(Span::styled(hint, Style::new().fg(theme.muted)));
    frame.render_widget(
        Paragraph::new(line).style(Style::new().bg(theme.surface_raised)),
        footer,
    );
}
