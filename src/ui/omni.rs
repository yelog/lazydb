use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph},
};
use unicode_width::UnicodeWidthChar;

use crate::{
    app::App,
    model::{
        omni::{OmniFilter, OmniItemId, OmniState, OmniStep},
        session::SessionStatus,
        workspace::ConnectionStatus,
    },
    security::sanitize_terminal_text,
};

use super::{
    HitRegion, HitTarget, UiState,
    icons::IconSet,
    render_text_input,
    shortcut_hints::{self, ShortcutHint},
    target_label,
    theme::Theme,
};

pub(super) struct OmniLayout {
    pub popup: Rect,
    pub input: Rect,
    pub results: Rect,
    pub status: Option<Rect>,
}

pub(super) fn layout(area: Rect, has_status: bool) -> Option<OmniLayout> {
    let width = area.width.min(88).saturating_sub(2);
    let height = area.height.min(22).saturating_sub(2);
    if width < 10 || height < 5 {
        return None;
    }

    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 3,
        width,
        height,
    );
    let inner = Rect::new(
        popup.x.saturating_add(1),
        popup.y.saturating_add(1),
        popup.width.saturating_sub(2),
        popup.height.saturating_sub(2),
    );
    let input = Rect::new(inner.x, inner.y, inner.width, 1);
    let status =
        has_status.then(|| Rect::new(inner.x, inner.bottom().saturating_sub(2), inner.width, 1));
    let results_height = inner.height.saturating_sub(4);
    let results = Rect::new(
        inner.x,
        inner.y.saturating_add(2),
        inner.width,
        results_height,
    );
    Some(OmniLayout {
        popup,
        input,
        results,
        status,
    })
}

fn scope_title(app: &App, omni: &OmniState, width: u16) -> String {
    match omni.step {
        OmniStep::Favorites => return " SQL FAVORITES • LOCAL ".to_owned(),
        OmniStep::NameConsole { profile_id, .. } => {
            let prefix = " NEW CONSOLE · ";
            let target = match profile_id {
                Some(id) => app.profiles.iter().find(|p| p.id == id).map_or_else(
                    || "Missing connection".to_owned(),
                    |p| {
                        target_label::connection(
                            p,
                            &app.profiles,
                            width.saturating_sub(prefix.cell_width()),
                        )
                    },
                ),
                None => "Unbound".to_owned(),
            };
            return format!("{prefix}{target}");
        }
        OmniStep::Root => {}
        _ => return " OMNI ".to_owned(),
    }

    let catalog = matches!(omni.filter, OmniFilter::All | OmniFilter::Catalog)
        .then(|| app.omni_catalog_profile(omni))
        .flatten();
    let scope = omni
        .profile_scope
        .and_then(|id| app.profiles.iter().find(|profile| profile.id == id));
    let connected = scope
        .or_else(|| app.active_profile())
        .is_some_and(|profile| {
            (app.connection.status == ConnectionStatus::Connected
                && app.connection.profile_id == Some(profile.id))
                || app.sessions.iter().any(|session| {
                    session.identity.profile_id == profile.id
                        && session.status == SessionStatus::Connected
                })
        });
    let source = match omni.filter {
        OmniFilter::Commands => "Commands · Local only",
        OmniFilter::Profiles => "Connections · Local only",
        _ if catalog.is_some() => "Local + catalog",
        _ if connected => "Local only",
        _ => "Offline · Local only",
    };
    if let Some(profile) = scope {
        let prefix = " OMNI · @";
        let suffix = format!(" · {source} ");
        let name = target_label::connection(
            profile,
            &app.profiles,
            width
                .saturating_sub(prefix.cell_width() + suffix.cell_width())
                .max(9),
        );
        format!("{prefix}{name}{suffix}")
    } else if let Some(profile) = catalog {
        let prefix = format!(" OMNI · {source} on @");
        let name = target_label::connection(
            profile,
            &app.profiles,
            width.saturating_sub(prefix.cell_width()),
        );
        format!("{prefix}{name}")
    } else {
        format!(" OMNI · {source} ")
    }
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    app: &App,
    state: &mut UiState,
    theme: Theme,
    icons: IconSet,
) {
    let Some(omni) = app.omni.as_ref() else {
        return;
    };
    let area = frame.area();
    let visible = omni.visible_items();
    let favorites = omni.step == OmniStep::Favorites;
    let root = omni.step == OmniStep::Root;
    let selecting_scope = root && matches!(omni.selected, Some(OmniItemId::Profile(_)));
    let status = omni
        .visible_status()
        .unwrap_or(if favorites && visible.is_empty() {
            "No matching SQL files. Use Save SQL as Favorite to create one."
        } else if favorites {
            "Enter opens an unbound copy    Ctrl-r refresh"
        } else if matches!(omni.step, OmniStep::NameConsole { .. }) {
            "Type a console name or press Enter for the default"
        } else if root && omni.profile_scope.is_some() && omni.query().is_empty() {
            "Backspace clears the connection filter"
        } else if root && omni.profile_scope.is_none() && omni.query().is_empty() {
            "> Commands   @ Connections   # SQL favorites   Consoles   Tables & views"
        } else if selecting_scope {
            "Enter limits search to this connection without connecting"
        } else if root && matches!(omni.selected, Some(OmniItemId::Catalog(_))) {
            "Shift-Tab shows table actions"
        } else if visible.is_empty() {
            "No matching actions or objects"
        } else {
            ""
        });
    let Some(layout) = layout(area, !status.is_empty()) else {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new("Terminal too small for Omni. Resize or press Esc.")
                .style(Style::new().fg(theme.text).bg(theme.surface)),
            area,
        );
        return;
    };
    let popup = layout.popup;
    let toggle_label = " Tab -> Help ";
    let toggle_width = toggle_label.cell_width();
    let title_width = popup.width.saturating_sub(2 + toggle_width);
    frame.render_widget(Clear, popup);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme.accent))
        .style(Style::new().fg(theme.text).bg(theme.surface_raised))
        .title(super::truncate_to_cell_width(
            &scope_title(app, omni, title_width),
            title_width,
        ))
        .title_top(
            Line::from(Span::styled(toggle_label, Style::new().fg(theme.muted)))
                .alignment(Alignment::Right),
        );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    render_text_input(
        frame,
        layout.input,
        if favorites {
            "# "
        } else if root {
            "/ "
        } else {
            "> "
        },
        &omni.query,
        Style::new().fg(theme.text).bg(theme.surface_raised),
        state,
    );
    state.hit_regions.push(HitRegion {
        area: popup,
        target: HitTarget::Omni,
    });
    state.hit_regions.push(HitRegion {
        area: Rect::new(
            popup.right().saturating_sub(1).saturating_sub(toggle_width),
            popup.y,
            toggle_width.min(popup.width.saturating_sub(2)),
            1,
        ),
        target: HitTarget::OmniTogglePanel,
    });

    let rows = usize::from(layout.results.height);
    state.omni_viewport_rows = Some(rows);
    let (start, end) = visible_window(
        visible.len(),
        rows,
        omni.scroll,
        omni.selected
            .as_ref()
            .and_then(|id| visible.iter().position(|item| &item.id == id)),
    );
    let scrollbar_track = Rect::new(
        layout.results.right().saturating_sub(1),
        layout.results.y,
        1,
        layout.results.height,
    );
    let scrollbar = crate::ui::scrollbar::geometry(scrollbar_track, rows, visible.len(), start);
    let list_area = scrollbar.map_or(layout.results, |_| {
        Rect::new(
            layout.results.x,
            layout.results.y,
            layout.results.width.saturating_sub(1),
            layout.results.height,
        )
    });
    let items = visible[start..end]
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let selected = Some(&item.id) == omni.selected.as_ref();
            let title = target_label::single_line(&item.title);
            let subtitle = sanitize_terminal_text(&item.subtitle);
            let width = usize::from(list_area.width);
            let marker = if selected { "> " } else { "  " };
            let marker_width = usize::from(marker.cell_width());
            let base_style = Style::new().fg(theme.text).bg(if selected {
                theme.selection
            } else {
                theme.surface_raised
            });
            let title_style = if selected {
                base_style.add_modifier(Modifier::BOLD)
            } else {
                base_style
            };
            let opened = if item.opened { " [open]" } else { "" };
            let opened_width = usize::from(opened.cell_width());
            let icon = match item.kind {
                crate::model::omni::OmniItemKind::Command
                | crate::model::omni::OmniItemKind::Action => icons.omni_command(),
                crate::model::omni::OmniItemKind::Connection(kind) => icons.database(kind),
                crate::model::omni::OmniItemKind::Console => icons.omni_console(),
                crate::model::omni::OmniItemKind::Catalog(kind) => icons.catalog(kind),
                crate::model::omni::OmniItemKind::Recent => icons.omni_recent(),
                crate::model::omni::OmniItemKind::Resume => icons.omni_resume(),
            };
            let icon_width = usize::from(icon.cell_width());
            let available = width.saturating_sub(marker_width);
            let (location_icon, location_name, location_path) = item
                .location
                .as_ref()
                .and_then(|location| {
                    app.profiles
                        .iter()
                        .find(|profile| profile.id == location.profile_id)
                        .map(|profile| {
                            let icon = icons.database(profile.kind).to_owned();
                            let name =
                                target_label::connection(profile, &app.profiles, list_area.width);
                            let mut path = Vec::new();
                            if let Some(database) =
                                location.database.as_deref().filter(|v| !v.is_empty())
                            {
                                path.push(sanitize_terminal_text(database));
                            }
                            if let Some(schema) =
                                location.schema.as_deref().filter(|v| !v.is_empty())
                            {
                                path.push(sanitize_terminal_text(schema));
                            }
                            (Some(icon), name, path.join(" / "))
                        })
                })
                .unwrap_or_else(|| {
                    let name =
                        match item.id {
                            OmniItemId::Console {
                                profile_id: Some(id),
                                ..
                            } => app.profiles.iter().find(|p| p.id == id).map(|p| {
                                target_label::connection(p, &app.profiles, list_area.width)
                            }),
                            _ => None,
                        };
                    (None, name.unwrap_or(subtitle), String::new())
                });
            let right_text_width = usize::from(location_name.cell_width())
                + usize::from(location_path.cell_width())
                + opened_width
                + if location_path.is_empty() { 0 } else { 3 };
            let right_icon_width = location_icon
                .as_deref()
                .map_or(0, |value| usize::from(value.cell_width()) + 1);
            let right_width = right_text_width + right_icon_width;
            // Reserve room for the object even when its qualified path is
            // longer than the entire popup. Short names still leave room for metadata.
            let text_budget = available.saturating_sub(icon_width + 1);
            let title_width = text_budget
                .saturating_sub(right_width.saturating_add(2))
                .max(text_budget * 2 / 5);
            let title = match item.id {
                OmniItemId::Profile(id) => app
                    .profiles
                    .iter()
                    .find(|profile| profile.id == id)
                    .map(|profile| {
                        target_label::connection(profile, &app.profiles, title_width as u16)
                    }),
                _ => None,
            }
            .unwrap_or_else(|| truncate_cells_ellipsis(&title, title_width, icons));
            let left_width = icon_width + 1 + usize::from(title.cell_width());
            let right_budget = available.saturating_sub(left_width + 2).min(right_width);
            let metadata_budget = right_budget.saturating_sub(right_icon_width);
            let opened_budget = opened_width.min(metadata_budget);
            let metadata = truncate_cells_ellipsis(
                &format!(
                    "{}{}{}",
                    location_name,
                    if location_path.is_empty() { "" } else { " / " },
                    location_path
                ),
                metadata_budget.saturating_sub(opened_budget),
                icons,
            );
            let gap = available.saturating_sub(
                left_width + right_icon_width + usize::from(metadata.cell_width()) + opened_budget,
            );
            let mut spans = vec![Span::styled(
                marker,
                if selected {
                    base_style.fg(theme.accent)
                } else {
                    base_style
                },
            )];
            spans.push(Span::styled(icon, base_style.fg(theme.accent)));
            spans.push(Span::styled(" ", base_style));
            spans.push(Span::styled(title, title_style));
            spans.push(Span::styled(" ".repeat(gap.max(2)), base_style));
            if let Some(location_icon) = location_icon {
                spans.push(Span::styled(location_icon, base_style.fg(theme.accent)));
                spans.push(Span::styled(" ", base_style));
            }
            spans.push(Span::styled(metadata, base_style.fg(theme.muted)));
            if !opened.is_empty() {
                spans.push(Span::styled(opened, base_style.fg(theme.success)));
            }
            let line = Line::from(spans);
            let row = inner.y.saturating_add(2).saturating_add(offset as u16);
            state.hit_regions.push(HitRegion {
                area: Rect::new(list_area.x, row, list_area.width, 1),
                target: HitTarget::OmniItem(start + offset),
            });
            ListItem::new(line).style(base_style)
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        List::new(items).style(Style::new().bg(theme.surface_raised)),
        list_area,
    );
    if let Some(geometry) = scrollbar {
        let track = scrollbar_track;
        let before = geometry.thumb_start;
        let after = track
            .height
            .saturating_sub(before)
            .saturating_sub(geometry.thumb_length);
        let mut lines = Vec::with_capacity(track.height as usize);
        lines.push(Line::from(Span::styled("▲", Style::new().fg(theme.muted))));
        lines.extend(
            (0..before).map(|_| Line::from(Span::styled("│", Style::new().fg(theme.muted)))),
        );
        lines.extend(
            (0..geometry.thumb_length)
                .map(|_| Line::from(Span::styled("┃", Style::new().fg(theme.accent)))),
        );
        lines.extend(
            (0..after).map(|_| Line::from(Span::styled("│", Style::new().fg(theme.muted)))),
        );
        lines.push(Line::from(Span::styled("▼", Style::new().fg(theme.muted))));
        frame.render_widget(
            Paragraph::new(lines).style(Style::new().bg(theme.surface_raised)),
            track,
        );
        state.hit_regions.push(HitRegion {
            area: Rect::new(track.x, track.y + 1, 1, before),
            target: HitTarget::OmniScrollbarPage {
                offset: start.saturating_sub(rows),
            },
        });
        state.hit_regions.push(HitRegion {
            area: geometry.thumb_area(),
            target: HitTarget::OmniScrollbarThumb {
                track_start: geometry.rail.y,
                track_length: geometry.rail.height,
                thumb_start: geometry.thumb_start + geometry.rail.y,
                thumb_length: geometry.thumb_length,
                max_offset: geometry.max_offset,
            },
        });
        state.hit_regions.push(HitRegion {
            area: Rect::new(track.x, geometry.thumb_area().bottom(), 1, after),
            target: HitTarget::OmniScrollbarPage {
                offset: start.saturating_add(rows).min(geometry.max_offset),
            },
        });
    }

    if let Some(status_area) = layout.status {
        frame.render_widget(
            Paragraph::new(sanitize_terminal_text(status))
                .style(Style::new().fg(theme.muted).bg(theme.surface_raised)),
            status_area,
        );
    }
    let footer = if root {
        [
            ShortcutHint::with_keys(
                "↑/↓",
                "select",
                [KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)],
            ),
            ShortcutHint::with_keys(
                "Enter",
                if selecting_scope { "filter" } else { "open" },
                [KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)],
            ),
            ShortcutHint::with_keys(
                "Esc",
                "close",
                [KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)],
            ),
        ]
    } else {
        [
            ShortcutHint::with_keys(
                "↑/↓",
                "select",
                [KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)],
            ),
            ShortcutHint::with_keys(
                "Enter",
                "continue",
                [KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)],
            ),
            ShortcutHint::with_keys(
                "Esc",
                "back",
                [KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)],
            ),
        ]
    };
    shortcut_hints::render_interactive(
        frame,
        Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1),
        &footer,
        theme,
        theme.surface_raised,
        Alignment::Center,
        state,
    );
}

fn visible_window(
    item_count: usize,
    row_count: usize,
    suggested_start: usize,
    selected: Option<usize>,
) -> (usize, usize) {
    if item_count == 0 || row_count == 0 {
        return (0, 0);
    }
    let max_start = item_count.saturating_sub(row_count);
    let mut start = suggested_start.min(max_start);
    if let Some(selected) = selected {
        if selected < start {
            start = selected;
        } else if selected >= start.saturating_add(row_count) {
            start = selected.saturating_sub(row_count.saturating_sub(1));
        }
        start = start.min(max_start);
    }
    (start, start.saturating_add(row_count).min(item_count))
}

fn truncate_cells(value: &str, width: usize) -> String {
    let mut used = 0;
    value
        .chars()
        .take_while(|character| {
            let next = character.width().unwrap_or(0);
            if used + next > width {
                false
            } else {
                used += next;
                true
            }
        })
        .collect()
}

fn truncate_cells_ellipsis(value: &str, width: usize, icons: IconSet) -> String {
    if usize::from(value.cell_width()) <= width {
        return value.to_owned();
    }
    let ellipsis = if matches!(icons.mode(), super::icons::IconMode::Ascii) {
        "..."
    } else {
        "…"
    };
    let ellipsis_width = usize::from(ellipsis.cell_width());
    truncate_cells(value, width.saturating_sub(ellipsis_width)) + ellipsis
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;

    use super::layout;

    #[test]
    fn layout_keeps_results_and_status_separate() {
        let layout = layout(Rect::new(4, 3, 80, 24), true).unwrap();
        assert!(layout.popup.x >= 4);
        assert!(layout.popup.right() <= 84);
        assert!(layout.popup.y >= 3);
        assert!(layout.popup.bottom() <= 27);
        assert!(!layout.results.intersects(layout.status.unwrap()));
        assert!(layout.results.bottom() <= layout.popup.bottom());
    }

    #[test]
    fn layout_rejects_terminal_that_is_too_small() {
        assert!(layout(Rect::new(0, 0, 9, 4), false).is_none());
    }
}
