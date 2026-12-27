use chrono::{DateTime, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
};
use std::collections::HashSet;

use crate::{
    app::App,
    model::{
        editor::EditorViewport,
        sql_history::{
            ExecutionHistory, HistoryExecutionStatus, HistoryLanguage, HistoryResultCertainty,
            error_category_name,
        },
        sql_history_view::{HistoryRow, HistoryRowKind, SqlHistoryMode, SqlHistoryState},
    },
    sql::SqlStatementKind,
    ui::{
        HitRegion, HitTarget, render_text_input,
        shortcut_hints::{self, ShortcutHint},
        sql_preview,
        theme::Theme,
    },
};

pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &SqlHistoryState,
    theme: Theme,
    state: &mut super::UiState,
) {
    // The history overlay owns its shortcuts. Underlying workspace buttons
    // must not dispatch a different command in the history keymap.
    state.hit_regions.clear();
    let popup = super::centered(
        area,
        area.width.saturating_sub(4).min(150),
        area.height.saturating_sub(4).max(10),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(theme.accent))
        .style(Style::new().bg(theme.surface_raised))
        .title(format!(
            " EXECUTION HISTORY · SQL {:?} · Ordinary drafts autosave ",
            app.sql_history.mode
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width < 12 || inner.height < 5 {
        frame.render_widget(
            Paragraph::new("Terminal too small for SQL History")
                .style(Style::new().fg(theme.warning)),
            inner,
        );
        return;
    }

    if view.cleanup_pending {
        frame.render_widget(Paragraph::new("Checking SQL history…"), inner);
        return;
    }
    if let Some(plan) = &view.cleanup {
        let scope = plan.days.map_or_else(
            || "One-time cleanup of all eligible SQL history.".to_owned(),
            |days| format!("Apply to existing SQL history and at startup. Keep {days} days."),
        );
        let range = match (plan.oldest, plan.newest) {
            (Some(first), Some(last)) => {
                format!("{} – {}", format_timestamp(first), format_timestamp(last))
            }
            _ => "No matching entries".to_owned(),
        };
        let text = format!(
            "Remove {} SQL entries? All connections, ignoring filters.\n{scope}\n{range}\nBefore {}\n\nOnly completed, confirmed SQL. Open transactions, drafts, favorites, MongoDB and REST stay.\nLogical deletion only. SQLite files and WAL may retain data.",
            plan.count,
            format_timestamp(plan.cutoff)
        );
        let areas = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
        frame.render_widget(
            Paragraph::new(text)
                .style(Style::new().fg(theme.text))
                .wrap(ratatui::widgets::Wrap { trim: false }),
            areas[0],
        );
        frame.render_widget(
            Paragraph::new("Esc/Enter cancel    d confirm cleanup")
                .style(Style::new().fg(theme.warning)),
            areas[1],
        );
        return;
    }
    state
        .sql_history_kind_cache
        .begin(view.overlay_id, view.query_generation);

    let header_height = if inner.height >= 8 { 2 } else { 1 };
    let footer_height = 1;
    let content = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(1),
        Constraint::Length(footer_height),
    ])
    .split(inner);
    render_header(frame, content[0], app, view, theme, state);
    let rows = view.rows();
    render_content(frame, content[1], app, view, &rows, theme, state);
    let toggle = match rows
        .iter()
        .find(|&&row| view.is_selected(row))
        .map(|row| row.kind)
    {
        Some(HistoryRowKind::Group {
            expanded: false, ..
        }) => "expand",
        Some(HistoryRowKind::Group { .. } | HistoryRowKind::Detail) => "collapse",
        _ => "",
    };
    let mut hints = Vec::new();
    let selected = view.selected_item();
    let reusable = selected.filter(|item| item.draft_sql(view.selected_detail).is_some());
    let escape = match view.mode {
        SqlHistoryMode::Sql => {
            if let Some(item) = reusable {
                hints.push(ctrl(
                    'o',
                    if item.source_sql.is_some() && !view.selected_detail {
                        "draft original"
                    } else {
                        "new draft"
                    },
                ));
            }
            hints.push(ShortcutHint::new("↑↓", "scroll"));
            "back"
        }
        SqlHistoryMode::Search => {
            hints.push(key(KeyCode::Enter, "Enter", "browse"));
            "back"
        }
        SqlHistoryMode::Browse if view.error.is_some() => {
            hints.push(key(KeyCode::Char('r'), "r", "retry"));
            "close"
        }
        SqlHistoryMode::Browse => {
            if let Some(item) = selected {
                if !toggle.is_empty() {
                    hints.push(key(KeyCode::Tab, "Tab", toggle));
                }
                if reusable.is_some() {
                    hints.push(ctrl('o', "new draft"));
                }
                hints.push(key(KeyCode::Enter, "Enter", "details"));
                if !item.metadata_only {
                    hints.push(key(KeyCode::Char('y'), "y", "copy"));
                }
                if reusable.is_some() && !view.loading {
                    hints.push(ctrl('b', "favorite"));
                }
            }
            if header_height == 1 && view.has_filters() {
                hints.push(ctrl('u', "reset"));
            }
            hints.push(key(KeyCode::Char('/'), "/", "search"));
            if view.next_cursor.is_some() && !view.loading {
                hints.push(key(KeyCode::PageDown, "PgDn", "more"));
            }
            hints.push(ctrl('d', "cleanup"));
            "close"
        }
    };
    shortcut_hints::fit_with_trailing(
        &mut hints,
        Some(key(KeyCode::Esc, "Esc", escape)),
        content[2].width,
    );
    shortcut_hints::render_interactive(
        frame,
        content[2],
        &hints,
        theme,
        theme.surface_raised,
        Alignment::Left,
        state,
    );
}

fn key(code: KeyCode, key: &'static str, label: &'static str) -> ShortcutHint<'static> {
    ShortcutHint::with_keys(key, label, [KeyEvent::new(code, KeyModifiers::NONE)])
}

fn ctrl(ch: char, label: &'static str) -> ShortcutHint<'static> {
    ShortcutHint::with_keys(
        format!("Ctrl-{ch}"),
        label,
        [KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)],
    )
}

fn profile_name(app: &App, id: uuid::Uuid, width: u16) -> String {
    if let Some(profile) = app.profiles.iter().find(|p| p.id == id) {
        super::target_label::connection(profile, &app.profiles, width)
    } else {
        super::target_label::middle(&format!("Missing #{:08x}", id.as_fields().0), width)
    }
}

fn recorded_location(app: &App, item: &ExecutionHistory) -> String {
    if item.metadata_only {
        return String::new();
    }
    let driver = item
        .profile_id
        .and_then(|id| app.profiles.iter().find(|p| p.id == id));
    super::target_label::location(
        driver.map(|p| p.kind),
        item.database.as_deref().unwrap_or_default(),
        item.schema.as_deref(),
    )
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &SqlHistoryState,
    theme: Theme,
    state: &mut super::UiState,
) {
    let status = view
        .status_filter
        .map_or("all", |value| format_status(value));
    let transaction = view
        .transaction_filter
        .map_or("all", |value| format_transaction(value));
    let browsing = view.mode == SqlHistoryMode::Browse && view.error.is_none();
    let search_area = Rect::new(area.x, area.y, area.width, 1);
    if area.height > 1 {
        let filter = |key: char, value: &str| {
            if browsing {
                ShortcutHint::with_keys(
                    key.to_string(),
                    value.to_owned(),
                    [KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)],
                )
            } else {
                ShortcutHint::new(key.to_string(), value.to_owned())
            }
        };
        let reset = browsing && view.has_filters();
        let mut filters = if reset && area.width < 56 {
            vec![filter('f', status), filter('t', transaction)]
        } else {
            vec![
                filter('f', &format!("status {status}")),
                filter('t', &format!("txn {transaction}")),
            ]
        };
        if reset {
            filters.push(ctrl('u', "reset"));
        }
        shortcut_hints::render_interactive(
            frame,
            Rect::new(area.x + 1, area.y + 1, area.width.saturating_sub(1), 1),
            &filters,
            theme,
            theme.surface_raised,
            Alignment::Left,
            state,
        );
    }
    let scope_width = if view.scope_target().is_some() {
        (area.width / 2)
            .clamp(30, 62)
            .min(area.width.saturating_sub(12))
    } else {
        0
    };
    let [search_area, scope_area] =
        Layout::horizontal([Constraint::Min(12), Constraint::Length(scope_width)])
            .areas(search_area);
    if let Some(profile) = view.scope_target() {
        let (prefix, suffix) = if view.profile_filter.is_some() {
            ("Only ", if browsing { " · Ctrl-p All" } else { "" })
        } else {
            (
                if browsing {
                    "All · Ctrl-p "
                } else {
                    "All connections"
                },
                "",
            )
        };
        let name = if browsing || view.profile_filter.is_some() {
            profile_name(
                app,
                profile,
                scope_width.saturating_sub(prefix.cell_width() + suffix.cell_width()),
            )
        } else {
            String::new()
        };
        frame.render_widget(
            Paragraph::new(format!("{prefix}{name}{suffix}"))
                .alignment(Alignment::Right)
                .style(Style::new().fg(if browsing { theme.action } else { theme.muted })),
            scope_area,
        );
        if browsing {
            state.hit_regions.push(HitRegion {
                area: scope_area,
                target: HitTarget::Shortcut(vec![KeyEvent::new(
                    KeyCode::Char('p'),
                    KeyModifiers::CONTROL,
                )]),
            });
        }
    }
    if view.mode == SqlHistoryMode::Search {
        render_text_input(
            frame,
            search_area,
            " Search: ",
            &view.search,
            Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
            state,
        );
    } else {
        let query = if view.search.value().is_empty() {
            "/ Search history".to_owned()
        } else {
            format!(
                "Search: {}",
                crate::security::project_editor_line(view.search.value()).text
            )
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!(" {query} "),
                Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
            search_area,
        );
    }
    if browsing {
        state.hit_regions.push(HitRegion {
            area: search_area,
            target: HitTarget::Shortcut(vec![KeyEvent::new(
                KeyCode::Char('/'),
                KeyModifiers::NONE,
            )]),
        });
    }
}

fn render_content(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &SqlHistoryState,
    rows: &[HistoryRow],
    theme: Theme,
    state: &mut super::UiState,
) {
    if let Some(error) = &view.error {
        frame.render_widget(
            Paragraph::new(crate::security::sanitize_terminal_text(error))
                .style(Style::new().fg(theme.warning))
                .wrap(ratatui::widgets::Wrap { trim: true }),
            area,
        );
        return;
    }
    if area.width < 92 {
        return if view.mode == SqlHistoryMode::Sql {
            render_detail(frame, area, app, view, rows, theme, state)
        } else {
            render_list(frame, area, app, view, rows, theme, state)
        };
    }
    let split =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).split(area);
    render_list(frame, split[0], app, view, rows, theme, state);
    render_detail(frame, split[1], app, view, rows, theme, state);
}

fn render_list(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &SqlHistoryState,
    rows: &[HistoryRow],
    theme: Theme,
    state: &mut super::UiState,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(theme.border))
        .title(" SQL / MONGO / REST ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let type_width = if view
        .items
        .iter()
        .any(|item| item.language != HistoryLanguage::Sql)
    {
        8
    } else {
        6
    };
    let type_width = if inner.width > type_width {
        type_width
    } else {
        0
    };
    let content_x = inner.x.saturating_add(type_width);
    let content_width = inner.width.saturating_sub(type_width);
    let mut visible_ids = HashSet::new();
    let mut y = inner.y;
    // Reserve room for the selected execution even with three-line previews.
    let selected = rows
        .iter()
        .position(|&row| view.is_selected(row))
        .unwrap_or_default();
    let offset = view
        .list_offset
        .min(selected)
        .max(selected.saturating_sub(inner.height.saturating_sub(2) as usize / 4));
    for (index, &row) in rows.iter().enumerate().skip(offset) {
        if y >= inner.bottom() {
            break;
        }
        let item = &view.items[row.index];
        let selected = view.is_selected(row);
        let detail = row.kind == HistoryRowKind::Detail;
        let sql = item.row_sql(detail);
        let preview_id = if matches!(row.kind, HistoryRowKind::Group { .. }) {
            item.operation_id
        } else {
            item.execution_id
        };
        let remaining = inner.bottom().saturating_sub(y);
        if remaining < 2 {
            break;
        }
        let dialect = app.sql_history_dialect(item.profile_id);
        let kind = (!item.metadata_only
            && item.language == crate::model::sql_history::HistoryLanguage::Sql)
            .then(|| state.sql_history_kind_cache.kind(preview_id, sql, dialect));
        visible_ids.insert(preview_id);
        let preview_height = remaining.saturating_sub(1).min(3);
        let lines = if item.metadata_only {
            vec![Line::raw("Metadata only · SQL not recorded")]
        } else if item.language != crate::model::sql_history::HistoryLanguage::Sql {
            let display_text = if item.language == crate::model::sql_history::HistoryLanguage::Mongo
            {
                format!(
                    "db.{} · {}",
                    item.database.as_deref().unwrap_or("?"),
                    item.mongo_command.as_deref().unwrap_or("command")
                )
            } else {
                item.sql.clone()
            };
            display_text
                .lines()
                .map(|line| Line::raw(crate::security::sanitize_terminal_text(line)))
                .collect()
        } else {
            sql_preview::lines_without_line_numbers(sql, dialect, content_width as usize, theme)
        };
        let shown = lines
            .into_iter()
            .take(preview_height as usize)
            .collect::<Vec<_>>();
        let source = match row.kind {
            HistoryRowKind::Group { count, .. } => format!("Original SQL · {count} steps"),
            _ => item.source_label(detail).to_owned(),
        };
        let status = match row.kind {
            HistoryRowKind::Group {
                mixed_outcomes: true,
                ..
            } => "mixed outcomes",
            _ => execution_status(item),
        };
        let marker = if selected { "> " } else { "  " };
        let mut meta = format!("{marker}{source} · {status}");
        if let Some(id) = item.profile_id {
            let available = content_width.saturating_sub(meta.cell_width() + 3);
            if available >= 9 {
                meta.push_str(" · ");
                meta.push_str(&profile_name(app, id, available.min(24)));
            }
        }
        let location = recorded_location(app, item);
        let available = content_width.saturating_sub(meta.cell_width() + 3);
        if !location.is_empty() && available >= location.cell_width().min(8) {
            meta.push_str(" · ");
            meta.push_str(&super::target_label::middle(&location, available));
        }
        let time = format_timestamp(item.requested_at);
        if meta.cell_width() + 3 + time.cell_width() <= content_width {
            meta.push_str(" · ");
            meta.push_str(&time);
        }
        let metadata = Line::from(Span::styled(meta, Style::new().fg(theme.muted)));
        let row_height = shown.len().max(1) as u16 + 1;
        if y.saturating_add(row_height) > inner.bottom() {
            break;
        }
        let row_area = Rect::new(inner.x, y, inner.width, row_height);
        state.hit_regions.push(HitRegion {
            area: row_area,
            target: HitTarget::SqlHistoryRow(index),
        });
        let row_style = Style::new().bg(if selected {
            theme.selection
        } else {
            theme.surface_raised
        });
        frame.render_widget(Paragraph::new(" ").style(row_style), row_area);
        if type_width != 0 {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    if item.language == crate::model::sql_history::HistoryLanguage::Mongo {
                        "[MONGO] "
                    } else if item.language == crate::model::sql_history::HistoryLanguage::Rest {
                        "[REST]  "
                    } else {
                        type_label(kind.unwrap_or(SqlStatementKind::Other))
                    },
                    if item.language == crate::model::sql_history::HistoryLanguage::Mongo {
                        Style::new().fg(theme.action).add_modifier(Modifier::BOLD)
                    } else {
                        type_style(kind.unwrap_or(SqlStatementKind::Other), theme)
                    },
                ))
                .style(row_style),
                Rect::new(inner.x, y, type_width, 1),
            );
            let marker = Rect::new(inner.x, y + row_height - 1, type_width, 1);
            let symbol = match row.kind {
                HistoryRowKind::Group { expanded, .. } => {
                    if view.mode == SqlHistoryMode::Browse {
                        state.hit_regions.push(HitRegion {
                            area: marker,
                            target: HitTarget::SqlHistoryGroup(index),
                        });
                    }
                    if expanded { " [-]" } else { " [+]" }
                }
                HistoryRowKind::Detail => "   ↳",
                HistoryRowKind::Single => "",
            };
            frame.render_widget(
                Paragraph::new(symbol).style(row_style.fg(theme.action)),
                marker,
            );
        }
        for (line_index, line) in shown.into_iter().enumerate() {
            frame.render_widget(
                Paragraph::new(line).style(row_style),
                Rect::new(
                    content_x,
                    y.saturating_add(line_index as u16),
                    content_width,
                    1,
                ),
            );
        }
        frame.render_widget(
            Paragraph::new(metadata).style(row_style),
            Rect::new(
                content_x,
                y.saturating_add(row_height - 1),
                content_width,
                1,
            ),
        );
        y = y.saturating_add(row_height);
    }
    state.sql_history_kind_cache.retain(&visible_ids);
    if view.loading && view.items.is_empty() {
        frame.render_widget(Paragraph::new(" Loading…"), inner);
    } else if view.items.is_empty() && view.error.is_none() {
        let message = if view.has_filters() && view.mode == SqlHistoryMode::Search {
            " No matches · edit search or press Enter"
        } else if view.has_filters() {
            " No matches · Ctrl-u reset filters"
        } else {
            " No execution history"
        };
        frame.render_widget(Paragraph::new(message), inner);
    }
}

fn type_label(kind: SqlStatementKind) -> &'static str {
    match kind {
        SqlStatementKind::Dql => "[DQL] ",
        SqlStatementKind::Dml => "[DML] ",
        SqlStatementKind::Ddl => "[DDL] ",
        SqlStatementKind::Dcl => "[DCL] ",
        SqlStatementKind::Tcl => "[TCL] ",
        SqlStatementKind::Mixed => "[MIX] ",
        SqlStatementKind::Other => "[SQL] ",
    }
}

fn type_style(kind: SqlStatementKind, theme: Theme) -> Style {
    let color = match kind {
        SqlStatementKind::Dql => theme.action,
        SqlStatementKind::Dml => theme.warning,
        SqlStatementKind::Ddl => theme.syntax_type,
        SqlStatementKind::Dcl => theme.syntax_parameter,
        SqlStatementKind::Tcl => theme.accent,
        SqlStatementKind::Mixed | SqlStatementKind::Other => theme.muted,
    };
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}

fn render_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    view: &SqlHistoryState,
    rows: &[HistoryRow],
    theme: Theme,
    state: &mut super::UiState,
) {
    // A group retains the newest execution for the detail pane. Its status
    // and elapsed time describe only that step.
    let grouped = rows
        .iter()
        .any(|&row| view.is_selected(row) && matches!(row.kind, HistoryRowKind::Group { .. }));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(theme.border))
        .title(if grouped {
            " LATEST STEP "
        } else {
            " DETAILS "
        });
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(item) = view.selected_item() else {
        frame.render_widget(Paragraph::new(" Select an execution record"), inner);
        return;
    };
    let info_height = inner.height.saturating_sub(3).min(8);
    let sections =
        Layout::vertical([Constraint::Length(info_height), Constraint::Min(1)]).split(inner);
    let mut status = Line::from(format!("Status     {}", execution_status(item)));
    if item.language == HistoryLanguage::Sql
        && item.status == HistoryExecutionStatus::Failed
        && let Some(category) = item.error_category
    {
        let label = match category {
            crate::db::ErrorCategory::Cancelled => "cancellation",
            _ => error_category_name(category),
        };
        status.push_span(Span::styled(
            format!(" · {label}"),
            Style::new().fg(theme.warning),
        ));
    }
    let profile = item
        .profile_id
        .and_then(|id| app.profiles.iter().find(|p| p.id == id));
    let driver = profile.map_or(String::new(), |p| {
        format!(
            " · {}",
            crate::db::descriptor::descriptor(p.kind).display_name
        )
    });
    let target = item.profile_id.map_or_else(
        || "—".to_owned(),
        |id| {
            profile_name(
                app,
                id,
                inner.width.saturating_sub(11 + driver.cell_width()),
            )
        },
    );
    let location = recorded_location(app, item);
    let info = vec![
        status,
        Line::from(format!("Profile    {target}{driver}")),
        Line::from(format!(
            "Txn        {}",
            format_transaction(item.transaction_outcome)
        )),
        Line::from(format!(
            "Elapsed    {}",
            item.elapsed_millis
                .map_or("—".into(), |v| format!("{v} ms"))
        )),
        Line::from(format!(
            "Time       {}",
            format_timestamp(item.requested_at)
        )),
        Line::from(format!(
            "Database   {}",
            if location.is_empty() {
                "—".into()
            } else {
                super::target_label::middle(&location, inner.width.saturating_sub(11))
            }
        )),
        Line::from(format!(
            "Rows       {}",
            item.returned_rows.map_or("—".into(), |v| v.to_string())
        )),
        Line::from(format!(
            "Affected   {}",
            item.affected_rows.map_or("—".into(), |v| v.to_string())
        )),
    ];
    frame.render_widget(
        Paragraph::new(info).style(Style::new().fg(theme.text)),
        sections[0],
    );
    if item.metadata_only {
        frame.render_widget(
            Paragraph::new("Metadata only · SQL not recorded").style(Style::new().fg(theme.muted)),
            sections[1],
        );
    } else if view.loaded_execution_id == Some(item.execution_id) {
        let code_area = sections[1];
        let viewport = EditorViewport {
            // The read-only renderer reserves a five-cell gutter for the
            // common case (up to four-digit line numbers plus a separator).
            width: code_area.width.saturating_sub(2).saturating_sub(5) as usize,
            height: code_area.height.saturating_sub(1) as usize,
        };
        if let Ok(snapshot) = app.sql_history_editor_snapshot(viewport) {
            super::read_only_sql::ReadOnlySqlEditor {
                session_id: view.editor_session_id,
                snapshot: &snapshot,
                block: Block::default()
                    .borders(Borders::TOP)
                    .border_style(Style::new().fg(theme.border))
                    .title(match item.language {
                        HistoryLanguage::Mongo => " MONGO SUMMARY ",
                        HistoryLanguage::Rest => " REST REQUEST ",
                        HistoryLanguage::Sql
                            if item.status == HistoryExecutionStatus::NotExecuted =>
                        {
                            " NOT SENT "
                        }
                        HistoryLanguage::Sql if item.source_sql.is_some() => " EXECUTED SQL ",
                        HistoryLanguage::Sql => " ARCHIVED SQL ",
                    }),
                focused: view.mode == SqlHistoryMode::Sql,
                show_line_numbers: true,
            }
            .render(frame, code_area, theme, state);
        }
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "SQL is shown on Enter",
                Style::new().fg(theme.muted),
            )))
            .block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(Style::new().fg(theme.border)),
            ),
            sections[1],
        );
    }
}

fn format_timestamp(millis: i64) -> String {
    DateTime::from_timestamp_millis(millis)
        .map(|value| {
            value
                .with_timezone(&Local)
                .format("%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "unknown time".into())
}

fn execution_status(item: &ExecutionHistory) -> &'static str {
    if item.certainty == HistoryResultCertainty::Unknown {
        "outcome unknown"
    } else if item.status == HistoryExecutionStatus::Cancelled {
        "stopped"
    } else {
        format_status(item.status)
    }
}

fn format_status(status: crate::model::sql_history::HistoryExecutionStatus) -> &'static str {
    use crate::model::sql_history::HistoryExecutionStatus::*;
    match status {
        Queued => "queued",
        Running => "running",
        Succeeded => "success",
        Failed => "failed",
        TimedOut => "timeout",
        Cancelled => "cancelled",
        Interrupted => "interrupted",
        NotExecuted => "not executed",
    }
}

fn format_transaction(
    outcome: crate::model::sql_history::HistoryTransactionOutcome,
) -> &'static str {
    use crate::model::sql_history::HistoryTransactionOutcome::*;
    match outcome {
        NotApplicable => "—",
        Pending => "pending",
        AutoCommitted => "auto-commit",
        Committed => "committed",
        RolledBack => "rolled back",
        RolledBackToSavepoint => "savepoint",
        Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_labels_have_a_fixed_six_cell_width() {
        for kind in [
            SqlStatementKind::Dql,
            SqlStatementKind::Dml,
            SqlStatementKind::Ddl,
            SqlStatementKind::Dcl,
            SqlStatementKind::Tcl,
            SqlStatementKind::Mixed,
            SqlStatementKind::Other,
        ] {
            assert_eq!(unicode_width::UnicodeWidthStr::width(type_label(kind)), 6);
        }
    }
}
