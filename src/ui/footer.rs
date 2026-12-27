use crate::{
    app::App,
    config::keybinding_display,
    help::ShortcutContext,
    model::{
        cell_editor::{CellEditorContent, TypedDraft},
        data_query::{DataQueryCapability, DataQueryInput},
        explorer::{ExplorerConnectionStatus, ExplorerNodeId, StatusRowKind},
        relation_edit::RelationGridMode,
        tab::WorkspaceTab,
        update::UpdateState,
        workspace::{ConnectionStatus, QueryStatus},
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{
    HitRegion, HitTarget, Theme, UiState,
    shortcut_hints::{self, ShortcutHint, bound},
};

type Hint = ShortcutHint<'static>;

fn help_hint(app: &App, context: ShortcutContext) -> Option<Hint> {
    if context == ShortcutContext::RelationDataEdit {
        return None;
    }
    if matches!(
        context,
        ShortcutContext::EditorInsert
            | ShortcutContext::DataQueryInput
            | ShortcutContext::RedisKeysFindEditing
    ) {
        // Printable help bindings such as '?' are text in an input.
        let event = app
            .key_bindings
            .configured_sequences("help")
            .iter()
            .find_map(|keys| match keys.as_slice() {
                [event] if !matches!(event.code, KeyCode::Char(_)) => Some(*event),
                _ => None,
            })?;
        return Some(ShortcutHint::with_keys(
            keybinding_display(&event),
            "Help",
            [event],
        ));
    }
    bound(app, "help", "Help")
}

fn key(code: KeyCode, label: &'static str) -> Hint {
    let event = KeyEvent::new(code, KeyModifiers::NONE);
    ShortcutHint::with_keys(keybinding_display(&event), label, [event])
}

fn ctrl(ch: char, label: &'static str) -> Hint {
    ShortcutHint::with_keys(
        format!("Ctrl-{ch}"),
        label,
        [KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)],
    )
}

fn explorer_primary(app: &App) -> Option<&'static str> {
    match app.explorer.selected_id()? {
        ExplorerNodeId::EmptyProfiles => Some("New"),
        ExplorerNodeId::Profile(id) => match app.explorer.normalized.profiles.get(id)?.status {
            ExplorerConnectionStatus::Offline | ExplorerConnectionStatus::Failed => Some("Connect"),
            ExplorerConnectionStatus::Linking => None,
            ExplorerConnectionStatus::Online | ExplorerConnectionStatus::Syncing => Some("Toggle"),
        },
        ExplorerNodeId::LoadMore { .. } => Some("More"),
        ExplorerNodeId::Status {
            kind: StatusRowKind::Retry | StatusRowKind::PermissionDenied | StatusRowKind::Stale,
            ..
        } => Some("Retry"),
        ExplorerNodeId::Status { .. }
        | ExplorerNodeId::Empty { .. }
        | ExplorerNodeId::PrincipalNotice { .. } => None,
        _ => Some("Open"),
    }
}

fn grid_hints(app: &App, tab: &WorkspaceTab) -> Option<Vec<Hint>> {
    let (relation, query) = match tab {
        WorkspaceTab::Sql(tab) => (false, &tab.query),
        WorkspaceTab::Relation(tab) => (true, &tab.query),
        _ => return None,
    };
    if let Some(input) = query.focus {
        return Some(if query.completion.is_some() {
            vec![key(KeyCode::Enter, "Accept"), key(KeyCode::Esc, "Dismiss")]
        } else {
            let switch = match input {
                DataQueryInput::Where => "Sort",
                DataQueryInput::OrderBy => "Filter",
            };
            vec![
                key(KeyCode::Enter, "Apply"),
                key(KeyCode::Tab, switch),
                key(KeyCode::Esc, "Cancel"),
            ]
        });
    }
    let mut hints = Vec::new();
    let mut dirty = false;
    if let Some(edit) = tab.grid_edit() {
        if let RelationGridMode::EditCell(cell) = &edit.mode {
            let stage = if matches!(
                cell.input.content,
                CellEditorContent::Typed {
                    draft: TypedDraft::Json(_),
                    ..
                }
            ) {
                ctrl('s', "Stage")
            } else {
                key(KeyCode::Enter, "Stage")
            };
            return Some(vec![stage, key(KeyCode::Esc, "Cancel")]);
        }
        if edit.has_pending_work() {
            return Some(hints);
        }
        dirty = edit.has_dirty_rows();
        if dirty {
            hints.push(ctrl('s', "Review"));
        }
        if edit.undo_depth > 0 {
            hints.push(key(KeyCode::Char('u'), "Undo"));
        }
        if edit.redo_depth > 0 {
            hints.push(ctrl('r', "Redo"));
        }
    }
    if let WorkspaceTab::Relation(collection) = tab
        && app.active_relation_is_mongodb()
    {
        let writable = app.profiles.iter().any(|profile| {
            profile.id == collection.descriptor.key.profile_id && !profile.read_only
        });
        let Some(edit) = &collection.edit else {
            return Some(hints);
        };
        if matches!(edit.mode, RelationGridMode::VisualLine { .. }) {
            hints.clear();
            if writable {
                hints.push(key(KeyCode::Char('d'), "Mark for deletion"));
            }
            hints.push(key(KeyCode::Char('V'), "Clear selection"));
            return Some(hints);
        }
        if let Some(document) = collection
            .mongodb_documents
            .as_ref()
            .and_then(|documents| documents.get(collection.grid.selected_row))
        {
            if writable
                && document.bson.contains_key("_id")
                && edit.mongodb_delete_notice.is_none()
                && edit
                    .rows
                    .get(collection.grid.selected_row)
                    .is_some_and(|row| {
                        matches!(
                            row.state,
                            crate::model::relation_edit::EditableRowState::Clean
                        )
                    })
            {
                let d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);
                hints.push(ShortcutHint::with_keys("dd", "Mark for deletion", [d, d]));
                hints.push(key(KeyCode::Char('e'), "Edit document"));
            }
            hints.push(key(KeyCode::Enter, "Row"));
        }
        return Some(hints);
    }
    if app.selected_export_rows().is_some() {
        return Some(vec![
            key(KeyCode::Char('Y'), "Copy rows"),
            key(KeyCode::Char('V'), "Clear"),
        ]);
    }
    let (rows, columns) = app.active_grid_dimensions_for_input();
    let has_cells = rows > 0 && columns > 0;
    if has_cells {
        let keys = if relation {
            "hjkl".to_owned()
        } else {
            let keys = [
                "results-move-left",
                "results-move-down",
                "results-move-up",
                "results-move-right",
            ]
            .iter()
            .filter_map(|command| bound(app, command, "Move").map(|hint| hint.key))
            .collect::<Vec<_>>();
            let separator = if keys.iter().all(|s| s.chars().count() == 1) {
                ""
            } else {
                "/"
            };
            keys.join(separator)
        };
        if !keys.is_empty() {
            hints.push(ShortcutHint::new(keys, "Move"));
        }
    }
    if matches!(
        query.capability,
        DataQueryCapability::Sql | DataQueryCapability::Relation
    ) && !dirty
    {
        hints.push(key(KeyCode::Char('/'), "Filter"));
        hints.push(key(KeyCode::Char('s'), "Sort"));
    }
    if has_cells {
        if relation {
            hints.push(key(KeyCode::Enter, "Row"));
        } else {
            hints.extend(bound(app, "results-open-record", "Row"));
        }
        if app.relation_cell_clear_available() {
            hints.push(key(KeyCode::Char('e'), "Edit"));
        }
    }
    Some(hints)
}

fn context_hints(app: &App, context: ShortcutContext) -> Option<Vec<Hint>> {
    if app.overlay.is_some() {
        return None;
    }
    let mut hints = Vec::new();
    if let Some(tab) = app.active_console_opt()
        && tab.query_running()
    {
        if tab.query_status == QueryStatus::CancelRequested {
            hints.push(ShortcutHint::new("Cancel", "requested"));
        } else {
            hints.push(ctrl('c', "Request cancel"));
        }
        return Some(hints);
    }
    match context {
        ShortcutContext::RedisKeys
        | ShortcutContext::RedisKeysFindEditing
        | ShortcutContext::RedisKeysFindConfirmed => {
            use crate::model::keyspace::KeyspaceStatus;
            let WorkspaceTab::RedisBrowser(tab) = app.tabs.get(app.active_tab)? else {
                return None;
            };
            if let Some(find) = &tab.find {
                if context == ShortcutContext::RedisKeysFindEditing {
                    return Some(vec![
                        key(
                            KeyCode::Enter,
                            if find.query.value().trim().is_empty() {
                                "Close"
                            } else {
                                "Find loaded"
                            },
                        ),
                        key(KeyCode::Esc, "Cancel"),
                    ]);
                }
                hints.push(key(KeyCode::Esc, "Clear local"));
                if find.matches.len() > 1 {
                    hints.push(ShortcutHint::new("n/N", "Match"));
                }
            } else {
                hints.push(key(KeyCode::Char('/'), "Find loaded"));
            }
            match tab.keyspace.status {
                KeyspaceStatus::Partial => hints.push(key(KeyCode::Char('r'), "Scan more")),
                KeyspaceStatus::Complete
                | KeyspaceStatus::CompleteEmpty
                | KeyspaceStatus::Stale => {
                    hints.push(key(KeyCode::Char('r'), "Rescan server"));
                }
                KeyspaceStatus::Failed(_) => hints.push(key(KeyCode::Char('r'), "Retry scan")),
                _ => {}
            }
            if tab.tree.selected.is_some()
                && tab
                    .find
                    .as_ref()
                    .is_none_or(|find| !find.matches.is_empty())
            {
                hints.push(key(KeyCode::Enter, "Open"));
            }
        }
        ShortcutContext::Explorer => {
            if let Some(label) = explorer_primary(app) {
                hints.push(key(KeyCode::Enter, label));
            }
            hints.extend(bound(app, "omni", "Find"));
            if app.connection.status == ConnectionStatus::Connected
                && app.connection.pending_profile_id.is_none()
                && app.connection.active_identity().is_some()
            {
                hints.extend(bound(app, "explorer-search", "Catalog"));
            }
            hints.extend(bound(app, "explorer-find", "Visible"));
            return Some(hints);
        }
        ShortcutContext::EditorNormal
        | ShortcutContext::EditorInsert
        | ShortcutContext::EditorVisual => {
            let tab = app.active_console_opt()?;
            if tab.completion.is_some() && context == ShortcutContext::EditorInsert {
                return Some(vec![
                    key(KeyCode::Enter, "Accept"),
                    key(KeyCode::Esc, "Dismiss"),
                ]);
            }
            let has_target = app.has_editor_profile();
            let can_run =
                has_target && !tab.has_result_changes() && !app.is_editor_target_switch_pending();
            if can_run {
                hints.extend(bound(app, "run-statement", "Run"));
            } else if !has_target {
                hints.extend(bound(app, "focus-previous-pane", "Explorer"));
            }
            if context == ShortcutContext::EditorNormal {
                hints.push(key(KeyCode::Char('i'), "Insert"));
            } else {
                hints.push(key(KeyCode::Esc, "Normal"));
            }
            if can_run && !app.active_console_is_search_rest() {
                hints.extend(bound(app, "run-buffer", "Run all"));
            }
            hints.extend(bound(app, "open-sql-history", "History"));
        }
        ShortcutContext::SqlResultsData
        | ShortcutContext::RelationDataBrowse
        | ShortcutContext::RelationDataVisual
        | ShortcutContext::RelationDataEdit
        | ShortcutContext::RelationDataBusy
        | ShortcutContext::DataQueryInput => {
            hints = grid_hints(app, app.tabs.get(app.active_tab)?)?;
            if matches!(
                context,
                ShortcutContext::RelationDataEdit | ShortcutContext::DataQueryInput
            ) {
                return Some(hints);
            }
        }
        _ => return None,
    }
    hints.extend(bound(app, "omni", "More"));
    Some(hints)
}

struct UpdateLabel {
    text: String,
    color: ratatui::style::Color,
    emphasized: bool,
}

fn update_label(app: &App, theme: Theme, icons: super::icons::IconSet) -> Option<UpdateLabel> {
    let marker = if icons.mode() == super::icons::IconMode::Ascii {
        "^"
    } else {
        "↑"
    };
    match &app.update_state {
        UpdateState::Checking { .. } => Some(UpdateLabel {
            text: " Checking".to_owned(),
            color: theme.muted,
            emphasized: false,
        }),
        UpdateState::Available(_) | UpdateState::ManagerActionRequired(_) => Some(UpdateLabel {
            text: format!(" {marker} Update"),
            color: theme.warning,
            emphasized: true,
        }),
        UpdateState::Installing { .. } => Some(UpdateLabel {
            text: " Updating".to_owned(),
            color: theme.action,
            emphasized: false,
        }),
        UpdateState::ReadyToRestart(_) => Some(UpdateLabel {
            text: " Restart".to_owned(),
            color: theme.success,
            emphasized: true,
        }),
        UpdateState::Failed { .. } => Some(UpdateLabel {
            text: " ! Update failed".to_owned(),
            color: theme.error,
            emphasized: false,
        }),
        UpdateState::Idle | UpdateState::UpToDate(_) => None,
    }
}

fn connection_status(app: &App, theme: Theme) -> Option<(&'static str, ratatui::style::Color)> {
    if app.is_editor_target_switch_pending() {
        Some((" TARGET ", theme.warning))
    } else {
        match app.connection.status {
            ConnectionStatus::Connecting => Some((" LINKING ", theme.warning)),
            ConnectionStatus::Failed => Some((" FAILED ", theme.error)),
            ConnectionStatus::Disconnected | ConnectionStatus::Connected => None,
        }
    }
}

pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    theme: Theme,
    _sequence: Option<&crate::input::keymap::KeySequenceState>,
    state: &mut UiState,
) {
    let area = if let Some(badge) = app.workspace_badge() {
        let width = badge.cell_width().min(area.width);
        frame.render_widget(
            Paragraph::new(badge).style(
                Style::new()
                    .fg(theme.warning)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect { width, ..area },
        );
        if width == area.width {
            return;
        }
        Rect {
            x: area.x + width,
            width: area.width - width,
            ..area
        }
    } else {
        area
    };
    let badge = if let Some(job) = &app.export_job {
        Some(format!(" EXPORT {} rows ", job.rows))
    } else if app.focus == crate::model::workspace::Focus::Results && app.overlay.is_none() {
        app.selected_export_rows()
            .map(|(a, b)| format!(" {} selected ", b - a + 1))
    } else {
        None
    };
    let area = if let Some(badge) = badge {
        let width = badge.cell_width().min(area.width);
        frame.render_widget(
            Paragraph::new(badge).style(theme.title(true)),
            Rect { width, ..area },
        );
        Rect {
            x: area.x + width,
            width: area.width - width,
            ..area
        }
    } else {
        area
    };
    let connection = connection_status(app, theme);
    let tasks = app.data_operations.runs.len();
    let task_label;
    let brand = if tasks > 0
        && app.overlay.is_none()
        && app.omni.is_none()
        && !state.terminal_selection_mode
    {
        task_label = format!(" TASKS {tasks} ");
        state.hit_regions.push(HitRegion {
            area: Rect::new(area.x, area.y, task_label.cell_width().min(area.width), 1),
            target: HitTarget::DataOperation(Box::new(
                crate::model::data_ops::DataOperationAction::OpenTasks,
            )),
        });
        task_label.as_str()
    } else if area.width < 80 && connection.is_none() {
        ""
    } else {
        " LAZYDB "
    };
    let version = if area.width >= 100 {
        concat!(" v", env!("CARGO_PKG_VERSION"))
    } else {
        ""
    };
    let update = update_label(app, theme, state.activity_icons);
    let update_text = usize::from(update.as_ref().map_or(0, |value| value.text.cell_width()));
    let version_width =
        usize::from(brand.cell_width()) + usize::from(version.cell_width()) + update_text;
    let gap = if version_width == 0 { "" } else { "  " };
    let selection = state
        .terminal_selection_mode
        .then_some(" TERMINAL SELECTION | Esc ");
    let right_width =
        connection.map_or(0, |(text, _)| text.cell_width()) + selection.map_or(0, str::cell_width);
    let hint_width = area
        .width
        .saturating_sub(version_width as u16)
        .saturating_sub(right_width)
        .saturating_sub(gap.cell_width());
    let context = crate::help::shortcut_context(app);
    let hint_area = Rect::new(
        area.x
            .saturating_add(version_width as u16 + gap.cell_width()),
        area.y,
        hint_width,
        1,
    );
    let hint_line = if state.terminal_selection_mode {
        Line::default()
    } else if let Some(mut hints) = context_hints(app, context) {
        shortcut_hints::fit_with_trailing(&mut hints, help_hint(app, context), hint_width);
        let layout = shortcut_hints::single_line_layout(
            &hints,
            hint_area,
            theme,
            theme.surface,
            Alignment::Left,
        );
        for placement in layout.placements {
            if let Some(keys) = hints[placement.index].activation.take() {
                // Ctrl-c reverts to Quit when results arrive. A click from a
                // previous frame must still be a cancellation request.
                let target = if keys == [KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)]
                    && app
                        .active_console_opt()
                        .is_some_and(|tab| tab.query_running())
                {
                    HitTarget::QueryCancel
                } else {
                    HitTarget::Shortcut(keys)
                };
                state.hit_regions.push(HitRegion {
                    area: placement.area,
                    target,
                });
            }
        }
        layout.line
    } else {
        let hints = crate::help::footer_shortcuts_with_bindings(
            context,
            crate::help::shortcut_capabilities(app),
            Some(&app.key_bindings),
        )
        .into_iter()
        .map(|shortcut| {
            ShortcutHint::new(
                crate::help::configured_sequence(&shortcut, Some(&app.key_bindings)),
                shortcut.description,
            )
        })
        .collect::<Vec<_>>();
        shortcut_hints::line(&hints, hint_width, theme, theme.surface)
    };

    let mut spans = vec![Span::styled(
        brand,
        Style::new()
            .fg(theme.on_accent())
            .bg(theme.accent)
            .add_modifier(Modifier::BOLD),
    )];
    let version_start = area.x + brand.cell_width();
    spans.push(Span::styled(
        version,
        Style::new().fg(theme.muted).bg(theme.surface),
    ));
    if let Some(update) = update {
        let style = Style::new().fg(update.color).bg(theme.surface);
        spans.push(Span::styled(
            update.text,
            if update.emphasized {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            },
        ));
    }
    spans.push(Span::styled(gap, Style::new().bg(theme.surface)));
    spans.extend(hint_line.spans);
    if let Some((text, color)) = connection {
        spans.push(Span::styled(
            text,
            Style::new()
                .fg(color)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(text) = selection {
        spans.push(Span::styled(
            text,
            Style::new().fg(theme.warning).bg(theme.surface),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::new().bg(theme.surface)),
        area,
    );

    let visible_width = version_width.min(usize::from(area.width));
    let brand_width = usize::from(brand.cell_width());
    let available_after_brand = usize::from(area.width.saturating_sub(brand.cell_width()));
    let hit_width = visible_width
        .saturating_sub(brand_width)
        .min(available_after_brand);
    if hit_width > 0 {
        state.hit_regions.push(HitRegion {
            area: Rect::new(version_start, area.y, hit_width as u16, 1),
            target: HitTarget::UpdateCenter,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        action::Action,
        app::App,
        config::AppConfig,
        db::value::CellValue,
        input::{keymap::map_shortcut, mouse::map_mouse},
        model::{
            relation::RelationTab, relation_edit::RelationEditSession, update::UpdateOperation,
            workspace::Focus,
        },
        profile::import_connection_url,
        update::{InstallationManager, UpdateChannel, UpdateInspection, UpdateStage},
    };
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};

    fn footer(app: &App, width: u16) -> (String, UiState) {
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        let mut state = UiState::new();
        terminal
            .draw(|frame| {
                render(frame, frame.area(), app, Theme::default(), None, &mut state);
            })
            .unwrap();
        let line = (0..width)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        (line, state)
    }

    fn table() -> App {
        let mut app = App::new(Vec::new());
        let mut tab = RelationTab::new("items");
        tab.edit = Some(RelationEditSession::from_rows(vec![vec![
            CellValue::Integer(1),
        ]]));
        app.tabs = vec![WorkspaceTab::Relation(tab)];
        app.focus = Focus::Results;
        app
    }

    #[test]
    fn sql_results_use_configured_navigation_and_record_bindings() {
        use crate::db::query::{ColumnMeta, QueryOutcome, ResultSet};

        let mut app = App::new(Vec::new());
        app.focus = Focus::Results;
        app.active_console_mut().outcome = Some(QueryOutcome::from_result_set(
            ResultSet {
                columns: vec![ColumnMeta {
                    name: "id".into(),
                    type_name: "INT".into(),
                }],
                rows: vec![vec![CellValue::Integer(1)]],
                ..Default::default()
            },
            Default::default(),
            Default::default(),
        ));
        let mut bindings = AppConfig::default().keybindings;
        bindings
            .results
            .insert("move-left".into(), vec!["Left".into()]);
        bindings
            .results
            .insert("open-record".into(), vec!["F12".into()]);
        app.set_key_bindings(bindings.key_bindings().unwrap());
        let (line, state) = footer(&app, 120);
        assert!(
            line.contains("Left/j/k/l Move")
                && !line.contains("e Edit")
                && !line.contains("/ Filter"),
            "{line}"
        );
        let Some(HitTarget::Shortcut(keys)) =
            state.target_at(line.find("F12 Row").unwrap() as u16, 0)
        else {
            panic!("missing record shortcut in {line}");
        };
        assert_eq!(map_shortcut(keys, &app), Some(Action::OpenRecordView));
    }

    #[test]
    fn explorer_footer_respects_remaps_disabled_bindings_and_click_targets() {
        let mut app = app_with_state(UpdateState::Idle);
        app.focus = Focus::Explorer;
        app.explorer.normalized.selected = Some(ExplorerNodeId::Profile(app.profiles[0].id));
        let (line, _) = footer(&app, 80);
        for expected in ["Enter Connect", "F2 Find", "/ Visible", "F1 Help"] {
            assert!(line.contains(expected), "{line}");
        }
        assert!(!line.contains("f Catalog"));
        let id = app.profiles[0].id;
        app.connection.profile_id = Some(id);
        app.connection.status = ConnectionStatus::Connected;
        app.explorer
            .normalized
            .profiles
            .get_mut(&id)
            .unwrap()
            .status = ExplorerConnectionStatus::Online;
        let (line, _) = footer(&app, 56);
        for expected in [
            "Enter Toggle",
            "F2 Find",
            "f Catalog",
            "/ Visible",
            "F1 Help",
        ] {
            assert!(line.contains(expected), "{line}");
        }
        let mut bindings = AppConfig::default().keybindings;
        bindings.global.insert("omni".into(), vec!["F12".into()]);
        bindings.explorer.insert("find".into(), Vec::new());
        app.set_key_bindings(bindings.key_bindings().unwrap());
        let (line, state) = footer(&app, 56);
        assert!(
            !line.contains("F2 Find") && !line.contains("/ Visible"),
            "{line}"
        );
        let x = line.find("F12 Find").unwrap() as u16;
        let Some(HitTarget::Shortcut(keys)) = state.target_at(x, 0) else {
            panic!("missing click target in {line}");
        };
        assert_eq!(keys, &[KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)]);
        assert_eq!(map_shortcut(keys, &app), Some(Action::OpenOmni));
    }

    #[test]
    fn data_footer_fits_all_primary_actions_at_80_and_reserves_help_at_56() {
        let app = table();
        let (line, _) = footer(&app, 80);
        for expected in [
            "hjkl Move",
            "/ Filter",
            "s Sort",
            "Enter Row",
            "e Edit",
            "F2 More",
            "F1 Help",
        ] {
            assert!(line.contains(expected), "{line}");
        }
        let (narrow, _) = footer(&app, 56);
        assert!(
            narrow.contains("/ Filter") && narrow.contains("F1 Help") && !narrow.contains("..."),
            "{narrow}"
        );
        let mut empty = App::new(Vec::new());
        empty.focus = Focus::Results;
        let (line, _) = footer(&empty, 80);
        for unavailable in ["Move", "Filter", "Sort", "Row", "Edit"] {
            assert!(!line.contains(unavailable), "{line}");
        }
    }

    #[test]
    fn local_changes_prioritize_only_available_review_undo_and_redo() {
        let mut app = table();
        assert!(
            app.tabs[0]
                .grid_edit_mut()
                .unwrap()
                .update_cell(0, 0, CellValue::Integer(2))
        );
        let (line, state) = footer(&app, 56);
        assert!(
            line.contains("Ctrl-s Review") && line.contains("u Undo") && !line.contains("Redo"),
            "{line}"
        );
        let Some(HitTarget::Shortcut(keys)) =
            state.target_at(line.find("Review").unwrap() as u16, 0)
        else {
            panic!("missing review in {line}");
        };
        assert_eq!(
            map_shortcut(keys, &app),
            Some(Action::OpenTransactionControl)
        );
        assert!(app.tabs[0].grid_edit_mut().unwrap().undo());
        let (line, _) = footer(&app, 56);
        assert!(
            line.contains("Ctrl-r Redo") && !line.contains("Review") && !line.contains("Undo"),
            "{line}"
        );
    }

    #[test]
    fn filter_footer_switches_tab_action_and_completion_keys() {
        let mut app = table();
        for (focus, switch) in [
            (DataQueryInput::Where, "Tab Sort"),
            (DataQueryInput::OrderBy, "Tab Filter"),
        ] {
            let WorkspaceTab::Relation(tab) = &mut app.tabs[0] else {
                unreachable!()
            };
            tab.query.focus = Some(focus);
            let (line, _) = footer(&app, 56);
            assert!(
                line.contains("Enter Apply")
                    && line.contains(switch)
                    && line.contains("Esc Cancel"),
                "{line}"
            );
        }
        let WorkspaceTab::Relation(tab) = &mut app.tabs[0] else {
            unreachable!()
        };
        tab.query.completion = Some(crate::model::data_query::DataQueryCompletion {
            candidates: Vec::new(),
            selected: 0,
            replace: crate::sql::TextRange { start: 0, end: 0 },
        });
        let (line, _) = footer(&app, 56);
        assert!(
            line.contains("Enter Accept")
                && line.contains("Esc Dismiss")
                && !line.contains("Apply"),
            "{line}"
        );
    }

    #[test]
    fn running_footer_drops_run_and_does_not_replay_ctrl_c_after_cancellation() {
        let (offline, _) = footer(&App::new(Vec::new()), 80);
        assert!(
            offline.contains("Shift-Tab Explorer") && !offline.contains("F5 Run"),
            "{offline}"
        );
        let mut app = app_with_state(UpdateState::Idle);
        app.update(Action::NewConsole);
        app.focus = Focus::Editor;
        app.update(Action::ReplaceEditor("SELECT 1".into()));
        let (line, _) = footer(&app, 80);
        assert!(
            line.contains("F5 Run") && line.contains("F1 Help"),
            "{line}"
        );
        app.active_console_mut().query_status = QueryStatus::Running;
        let (line, state) = footer(&app, 56);
        assert!(
            line.contains("Ctrl-c Request cancel") && !line.contains("F5 Run"),
            "{line}"
        );
        assert_eq!(
            state.target_at(line.find("Ctrl-c").unwrap() as u16, 0),
            Some(&HitTarget::QueryCancel)
        );
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: line.find("Request cancel").unwrap() as u16,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            map_mouse(click, &state, &app),
            Some(Action::CancelActiveQuery)
        );
        app.active_console_mut().query_status = QueryStatus::CancelRequested;
        let (line, _) = footer(&app, 56);
        assert!(
            line.contains("Cancel requested") && !line.contains("Ctrl-c"),
            "{line}"
        );
        app.active_console_mut().query_status = QueryStatus::Idle;
        assert_eq!(map_mouse(click, &state, &app), None);
    }

    fn app_with_state(state: UpdateState) -> App {
        let profile = import_connection_url("sqlite::memory:", Some("footer-test"))
            .unwrap()
            .profile;
        let mut app = App::new(vec![profile]);
        app.update_state = state;
        app
    }

    fn inspection(status: crate::update::UpdateStatus) -> UpdateInspection {
        UpdateInspection {
            manager: InstallationManager::Native,
            channel: UpdateChannel::Stable,
            running_version: "0.1.6".to_owned(),
            installed_version: None,
            target_version: None,
            status,
            action: None,
            launcher_path: None,
        }
    }

    #[test]
    fn update_labels_encode_all_non_idle_states() {
        let theme = Theme::default();
        let cases = [
            (
                UpdateState::Checking {
                    request_id: 1,
                    automatic: true,
                },
                "Checking",
            ),
            (
                UpdateState::Available(inspection(crate::update::UpdateStatus::Available)),
                "↑ Update",
            ),
            (
                UpdateState::ManagerActionRequired(inspection(
                    crate::update::UpdateStatus::ManagerActionRequired,
                )),
                "↑ Update",
            ),
            (
                UpdateState::Installing {
                    request_id: 1,
                    inspection: inspection(crate::update::UpdateStatus::Available),
                    progress: crate::update::UpdateProgress {
                        stage: UpdateStage::Preparing,
                        downloaded_bytes: 0,
                        total_bytes: None,
                    },
                },
                "Updating",
            ),
            (
                UpdateState::ReadyToRestart(inspection(
                    crate::update::UpdateStatus::ReadyToRestart,
                )),
                "Restart",
            ),
            (
                UpdateState::Failed {
                    operation: UpdateOperation::Check,
                    message: "offline".to_owned(),
                },
                "Update failed",
            ),
        ];
        for (state, expected) in cases {
            let app = app_with_state(state);
            assert!(
                update_label(&app, theme, super::super::icons::IconSet::default())
                    .is_some_and(|label| label.text.contains(expected))
            );
        }
    }

    #[test]
    fn available_label_is_emphasized_and_idle_is_quiet() {
        let theme = Theme::default();
        let available = app_with_state(UpdateState::Available(inspection(
            crate::update::UpdateStatus::Available,
        )));
        assert!(
            update_label(&available, theme, super::super::icons::IconSet::default())
                .is_some_and(|label| label.emphasized && label.color == theme.warning)
        );
        let idle = app_with_state(UpdateState::Idle);
        assert!(update_label(&idle, theme, super::super::icons::IconSet::default()).is_none());
    }
}
