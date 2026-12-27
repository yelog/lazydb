use crate::{
    app::App,
    model::{
        transaction::{TransactionMode, TransactionState},
        workspace::{ExecutionConfirmFocus, ExecutionConfirmation},
    },
    security::sanitize_terminal_text,
    sql::{ExecutionDraft, SqlDialect, SqlRisk},
};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use super::{HitRegion, HitTarget, UiState, centered, dialog, sql_preview, theme::Theme};

#[derive(Clone, Debug, Eq, PartialEq)]
struct Summary {
    title: String,
    scope: String,
    target: Vec<String>,
    risks: String,
    transaction: String,
    warning: Option<String>,
}

fn is_search_rest(draft: &ExecutionDraft, app: &App) -> bool {
    app.profiles
        .iter()
        .any(|profile| profile.id == draft.target.profile_id && profile.kind.is_search_rest())
}

pub(super) fn sql_scope_label(scope: crate::sql::ScopeKind) -> &'static str {
    use crate::sql::ScopeKind;
    match scope {
        ScopeKind::VisualChar => "Selected text",
        ScopeKind::VisualLine => "Selected lines",
        ScopeKind::VisualBlock => "Block selection",
        ScopeKind::CurrentStatement => "Current statement",
        ScopeKind::FullBuffer => "Entire editor (all SQL)",
    }
}

fn summary(draft: &ExecutionDraft, app: &App) -> Summary {
    let native_rest = is_search_rest(draft, app);
    let profile = app
        .profiles
        .iter()
        .find(|profile| profile.id == draft.target.profile_id);
    let product = profile
        .map(|profile| crate::db::descriptor::descriptor(profile.kind).display_name)
        .unwrap_or("Search REST");
    let scope = sql_scope_label(draft.scope);
    let has_unknown = draft.risks.contains(&SqlRisk::Unknown);
    let mut counts = Vec::new();
    let lock_only = draft
        .statements
        .iter()
        .filter(|statement| statement.main_reason().level == crate::sql::RiskLevel::LockingRead)
        .count();
    for (risk, label) in [
        (SqlRisk::ReadOnly, "read-only"),
        (SqlRisk::Dml, "data-changing"),
        (SqlRisk::Ddl, "schema changes"),
        (SqlRisk::TransactionControl, "transaction control"),
    ] {
        let count = draft
            .risks
            .iter()
            .filter(|candidate| **candidate == risk)
            .count();
        let count = if risk == SqlRisk::Dml {
            count.saturating_sub(lock_only)
        } else {
            count
        };
        if count > 0 {
            counts.push(format!("{count} {label}"));
        }
    }
    if lock_only > 0 {
        counts.push(format!("{lock_only} locking read"));
    }
    if has_unknown {
        counts.push("impact unknown".into());
    }
    let transaction = match (draft.transaction_mode, draft.transaction_state) {
        (TransactionMode::Auto, TransactionState::Idle) => {
            "Auto-commit (no manual rollback)".into()
        }
        (TransactionMode::Manual, TransactionState::Idle) => "Start a manual transaction".into(),
        (TransactionMode::Manual, TransactionState::Active) => {
            "Join the current transaction".into()
        }
        _ => format!("{:?}/{:?}", draft.transaction_mode, draft.transaction_state),
    };
    let warning = (matches!(draft.dialect, SqlDialect::MySql | SqlDialect::MariaDb)
        && draft.transaction_mode == TransactionMode::Manual
        && draft.risks.contains(&SqlRisk::Ddl))
    .then(|| "DDL can implicitly commit changes".into());
    let connection = profile.map_or("unavailable connection", |profile| profile.name.as_str());
    let mut target = vec![format!("Connection: {connection}")];
    if native_rest {
        target.push(format!(
            "Review the REST request before sending it to {product}."
        ));
    } else {
        target.push(format!("Database: {}", draft.target.database));
        if draft.target.schema.as_deref() != Some(draft.target.database.as_str()) {
            target.push(format!(
                "Default schema: {}",
                draft.target.schema.as_deref().unwrap_or("none")
            ));
        }
    }
    let title = if native_rest {
        "Execute REST request?".into()
    } else if has_unknown || draft.statement_count == 0 {
        "Execute selected SQL?".into()
    } else {
        format!(
            "Execute {} SQL statement{}?",
            draft.statement_count,
            if draft.statement_count == 1 { "" } else { "s" }
        )
    };
    Summary {
        title,
        scope: if native_rest {
            "Scope: One complete REST request".into()
        } else {
            format!("Scope: {scope}")
        },
        target,
        risks: if counts.is_empty() {
            "Impact unknown".into()
        } else {
            counts.join(" · ")
        },
        transaction: if native_rest {
            "REST cannot be rolled back here".into()
        } else {
            transaction
        },
        warning,
    }
}

fn clean_field(text: &str) -> String {
    sanitize_terminal_text(text)
        .replace('\n', "<LF>")
        .replace('\t', "    ")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    draft: &ExecutionDraft,
    focus: ExecutionConfirmFocus,
    offset: usize,
    confirmation: &ExecutionConfirmation,
    app: &App,
    state: &mut UiState,
    theme: Theme,
) {
    let popup = centered(
        area,
        92.min(area.width.saturating_sub(4)),
        area.height.saturating_sub(2).clamp(8, 32),
    );
    let frame_inner = dialog::render_frame(frame, popup, " EXECUTION CONFIRMATION ", theme);
    let inner = frame_inner.inner(ratatui::layout::Margin {
        vertical: u16::from(frame_inner.height >= 15),
        horizontal: 1,
    });
    let width = usize::from(inner.width);
    let info = summary(draft, app);
    let risk_style = Style::new().fg(theme.warning);
    let safety = &confirmation.context;
    let title = format!(
        "[{}] {} #{}  {}",
        super::profiles::environment_name(safety.environment),
        if safety.read_only { "RO" } else { "RW" },
        safety.connection_label,
        info.title,
    );
    let mut summary_lines = vec![
        Line::styled(title, theme.title(true)),
        Line::raw(format!("Transaction: {}", info.transaction)),
    ];
    let mut details = vec![];
    if let Some(statement) = draft.highest_risk() {
        let reason = statement.main_reason();
        let mut headline = format!(
            "#{}/{}  {}",
            statement.number, draft.statement_count, reason.message
        );
        if let Some(object) = &reason.object {
            headline.push_str("  ");
            headline.push_str(&clean_field(object));
        }
        if headline.width() > width {
            headline = super::truncate_to_cells(&headline, width.saturating_sub(1)) + "…";
        }
        summary_lines.push(Line::styled(
            headline,
            risk_style.add_modifier(Modifier::BOLD),
        ));
        if statement.may_affect_all_rows {
            summary_lines.push(Line::styled(
                "May affect the entire table. Rows unknown",
                risk_style,
            ));
        }
        for statement in &draft.statements {
            let reasons = statement
                .reasons
                .iter()
                .map(|reason| match &reason.object {
                    Some(object) => format!("{} ({object})", reason.message),
                    None => reason.message.to_owned(),
                })
                .collect::<Vec<_>>()
                .join(" · ");
            let mut explanation = format!("#{}  {reasons}", statement.number);
            if !statement.objects.is_empty() {
                explanation.push_str(" · Objects: ");
                explanation.push_str(&statement.objects.join(", "));
            }
            details.push(explanation);
        }
    }
    if let Some(warning) = info.warning {
        summary_lines.push(Line::styled(
            warning,
            risk_style.add_modifier(Modifier::BOLD),
        ));
    }
    let counts = format!("Risk: {}", info.risks);
    if counts.width() > width {
        details.insert(0, counts.clone());
    }
    summary_lines.push(Line::styled(counts, risk_style));
    // The target input, actions, preview heading and a scrollable content row
    // each have reserved space, including on a 56x16 terminal.
    let actions_height = if width < 36 { 4 } else { 3 };
    let fixed_rows = usize::from(inner.height.saturating_sub(actions_height + 2));
    let mut preview = summary_lines.split_off(fixed_rows.min(summary_lines.len()));
    for field in info.target.into_iter().chain([info.scope]) {
        let lines = super::wrap_cells(&clean_field(&field), width);
        if preview.is_empty() && summary_lines.len() + lines.len() <= fixed_rows {
            summary_lines.extend(lines.into_iter().map(Line::raw));
        } else {
            preview.extend(lines.into_iter().map(Line::raw));
        }
    }
    let has_target = !preview.is_empty();
    for field in details {
        preview.extend(
            super::wrap_cells(&clean_field(&field), width)
                .into_iter()
                .map(Line::raw),
        );
    }
    preview.extend(sql_preview::lines(
        &draft.sql,
        draft.dialect,
        width.saturating_sub(7),
        theme,
    ));
    let sections = Layout::new(
        Direction::Vertical,
        [
            Constraint::Length(summary_lines.len() as u16),
            Constraint::Min(2),
            Constraint::Length(actions_height),
        ],
    )
    .split(inner);
    let available = usize::from(sections[1].height.saturating_sub(1));
    let start = offset.min(preview.len().saturating_sub(available));
    state.execution_preview_offset = Some(start);
    let end = (start + available).min(preview.len());
    let shown = preview[start..end].to_vec();
    frame.render_widget(Paragraph::new(summary_lines), sections[0]);
    let mut preview_lines = vec![Line::from(Span::styled(
        format!(
            "{}{} preview  Lines {}-{} of {}",
            if has_target { "Target + " } else { "" },
            if is_search_rest(draft, app) {
                "REST"
            } else {
                "SQL"
            },
            start + 1,
            end.max(start + 1),
            preview.len()
        ),
        Style::new().fg(theme.muted),
    ))];
    preview_lines.extend(shown);
    frame.render_widget(Paragraph::new(preview_lines), sections[1]);
    let mut buttons = sections[2];
    if let Some(word) = &safety.word {
        let input_area = Rect::new(buttons.x, buttons.y, buttons.width, 1);
        let focused = focus == ExecutionConfirmFocus::Target;
        let prefix = format!("{} Type {word} > ", if focused { ">" } else { " " });
        if focused {
            super::render_text_input(
                frame,
                input_area,
                &prefix,
                &confirmation.input,
                theme.title(true),
                state,
            );
        } else {
            frame.render_widget(
                Paragraph::new(format!(
                    "{prefix}{}",
                    clean_field(confirmation.input.value())
                )),
                input_area,
            );
        }
        state.hit_regions.push(HitRegion {
            area: input_area,
            target: HitTarget::ExecutionTargetInput,
        });
        buttons.y = buttons.y.saturating_add(1);
        buttons.height = buttons.height.saturating_sub(1);
    }
    let actions = dialog::render_actions_aligned(
        frame,
        Rect::new(
            buttons.x,
            buttons.y,
            buttons.width,
            buttons.height.saturating_sub(1),
        ),
        &[
            dialog::DialogButton {
                label: "Cancel",
                tone: dialog::DialogTone::Normal,
                emphasis: dialog::DialogEmphasis::Secondary,
                enabled: true,
            },
            dialog::DialogButton {
                label: if safety.word.is_some() {
                    if confirmation.enabled() {
                        "Execute once"
                    } else {
                        "Execute locked"
                    }
                } else {
                    "Execute"
                },
                tone: dialog::DialogTone::Danger,
                emphasis: dialog::DialogEmphasis::Primary,
                enabled: confirmation.enabled(),
            },
        ],
        match focus {
            ExecutionConfirmFocus::Cancel => Some(0),
            ExecutionConfirmFocus::Execute => Some(1),
            ExecutionConfirmFocus::Target => None,
        },
        dialog::DialogActionAlignment::Center,
        theme,
    );
    for action in actions {
        state.hit_regions.push(HitRegion {
            area: action.area,
            target: if action.index == 0 {
                HitTarget::ExecutionCancel
            } else {
                HitTarget::ExecutionConfirm
            },
        });
    }
    dialog::render_interactive_hint(
        frame,
        Rect::new(
            sections[2].x,
            sections[2].bottom().saturating_sub(1),
            sections[2].width,
            1,
        ),
        if width < 76 {
            "Tab focus   Enter apply   ↓ scroll   Esc cancel"
        } else {
            "Tab switch   Enter activate   Up / Down preview   Esc cancel"
        },
        theme,
        state,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_sanitizes_and_keeps_unicode_boundaries() {
        let lines = sql_preview::lines(
            "SELECT '中文';\r\n-- \u{1b}[31m",
            SqlDialect::Sqlite,
            8,
            Theme::deep_space(),
        );
        assert!(!lines.is_empty());
    }
}
