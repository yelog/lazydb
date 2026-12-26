use crate::{
    app::App,
    model::{
        transaction::{TransactionMode, TransactionState},
        workspace::ExecutionConfirmFocus,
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

fn summary(draft: &ExecutionDraft, app: &App) -> Summary {
    let native_rest = is_search_rest(draft, app);
    let profile = app
        .profiles
        .iter()
        .find(|profile| profile.id == draft.target.profile_id);
    let product = profile
        .map(|profile| crate::db::descriptor::descriptor(profile.kind).display_name)
        .unwrap_or("Search REST");
    let scope = match draft.scope {
        crate::sql::ScopeKind::VisualChar => "Selected text",
        crate::sql::ScopeKind::VisualLine => "Selected lines",
        crate::sql::ScopeKind::VisualBlock => "Block selection",
        crate::sql::ScopeKind::CurrentStatement => "Current statement",
        crate::sql::ScopeKind::FullBuffer => "Entire editor (all SQL)",
    };
    let has_unknown = draft.risks.contains(&SqlRisk::Unknown);
    let mut counts = Vec::new();
    for (risk, label) in [
        (SqlRisk::ReadOnly, "read-only"),
        (SqlRisk::Dml, "data-changing or lock-acquiring"),
        (SqlRisk::Ddl, "schema changes"),
        (SqlRisk::TransactionControl, "transaction control"),
    ] {
        let count = draft
            .risks
            .iter()
            .filter(|candidate| **candidate == risk)
            .count();
        if count > 0 {
            counts.push(format!("{count} {label}"));
        }
    }
    if has_unknown {
        counts.push("effects could not be fully determined".into());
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
    let warning = (draft.dialect == SqlDialect::MySql
        && draft.transaction_mode == TransactionMode::Manual
        && draft.risks.contains(&SqlRisk::Ddl))
    .then(|| "MySQL DDL can implicitly commit changes".into());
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
        title: match profile {
            Some(profile) => format!(
                "[{}] {title}",
                super::profiles::environment_name(profile.environment)
            ),
            None => title,
        },
        scope: if native_rest {
            "Scope: One complete REST request".into()
        } else {
            format!("Scope: {scope}")
        },
        target,
        risks: if counts.is_empty() {
            "Effects could not be fully determined".into()
        } else {
            counts.join("; ")
        },
        transaction: if native_rest {
            "REST cannot be rolled back here".into()
        } else {
            transaction
        },
        warning,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    draft: &ExecutionDraft,
    focus: ExecutionConfirmFocus,
    offset: usize,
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
    // Layout must count terminal rows, including hard wraps of long paths.
    // Keep the safety information fixed even if the target itself needs scrolling.
    let mut summary_lines = vec![Line::styled(info.title, theme.title(true))];
    let risk_style = Style::new().fg(theme.warning);
    summary_lines.extend(
        super::wrap_cells(&format!("Risk: {}", info.risks), width)
            .into_iter()
            .map(|text| Line::styled(text, risk_style)),
    );
    summary_lines.push(Line::raw(format!("Transaction: {}", info.transaction)));
    if let Some(warning) = info.warning {
        summary_lines.push(Line::styled(
            warning,
            risk_style.add_modifier(Modifier::BOLD),
        ));
    }
    summary_lines.push(Line::raw(info.scope));
    // Reserve the actions, the preview heading, and at least one content row.
    let fixed_rows = usize::from(inner.height.saturating_sub(5));
    let summary_height = summary_lines.len().min(fixed_rows) as u16;
    let mut preview = summary_lines.split_off(usize::from(summary_height));
    // Pin each complete field that fits, so scrolling a large database path
    // never hides a short connection name or leaves a misleading partial name.
    for field in info.target {
        let field = sanitize_terminal_text(&field)
            .replace('\n', "<LF>")
            .replace('\t', "    ");
        let lines = super::wrap_cells(&field, width);
        if preview.is_empty() && summary_lines.len() + lines.len() <= fixed_rows {
            summary_lines.extend(lines.into_iter().map(Line::raw));
        } else {
            preview.extend(lines.into_iter().map(Line::raw));
        }
    }
    let has_target = !preview.is_empty();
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
            Constraint::Length(3),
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
    let actions = dialog::render_actions(
        frame,
        Rect::new(sections[2].x, sections[2].y, sections[2].width, 2),
        &[
            dialog::DialogButton {
                label: "Cancel",
                tone: dialog::DialogTone::Normal,
                emphasis: dialog::DialogEmphasis::Secondary,
                enabled: true,
            },
            dialog::DialogButton {
                label: "Execute",
                tone: dialog::DialogTone::Danger,
                emphasis: dialog::DialogEmphasis::Primary,
                enabled: true,
            },
        ],
        usize::from(focus == ExecutionConfirmFocus::Execute),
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
            sections[2].y.saturating_add(2),
            sections[2].width,
            1,
        ),
        "Tab / Left / Right switch   Enter activate   Up / Down preview   Esc cancel",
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
