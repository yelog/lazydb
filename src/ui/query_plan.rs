//! Presentation only. The grid retains the database's original row and cell indices.
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::{
    icons::{IconMode, IconSet},
    theme::Theme,
};
use crate::{
    db::{query::ResultSet, value::CellValue},
    model::{
        tab::{ConsoleTab, ExecutionResult},
        workspace::QueryStatus,
    },
    sql::SqlDialect,
};

pub(super) fn is_text_plan(tab: &ConsoleTab, result: &ResultSet) -> bool {
    let Some(last) = tab.last_execution.as_ref() else {
        return false;
    };
    tab.query_status == QueryStatus::Idle
        && tab.derived.is_none()
        && last.result == ExecutionResult::Succeeded
        && last.draft.query_generation.checked_add(1) == Some(tab.generation)
        && last.draft.dialect == SqlDialect::Postgres
        && last.draft.statement_count == 1
        && matches!(result.columns.as_slice(), [column] if column.name == "QUERY PLAN" && column.type_name.eq_ignore_ascii_case("text"))
        && matches!(
            result.rows.first().and_then(|row| row.first()),
            Some(CellValue::Text(text)) if text.starts_with(|c: char| c.is_ascii_alphabetic())
        )
        && last
            .draft
            .sql
            .trim_start()
            .split([' ', '\n', '\r', '\t', '('])
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("explain"))
}

/// Project only the bounded, terminal-sanitized portion of each visible row.
pub(super) fn line(text: &str, icons: IconSet, theme: Theme) -> Line<'static> {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    if text.starts_with("Execution Time:") || text.starts_with("Planning Time:") {
        return Line::styled(text.to_owned(), bold.fg(theme.success));
    }
    let trimmed = text.trim_start_matches(' ');
    let mut spans = Vec::new();
    let node = if let Some(child) = trimmed.strip_prefix("->") {
        let indent = text.len() - trimmed.len();
        let (guide, branch) = if icons.mode() == IconMode::Ascii {
            ("| ", "+-")
        } else {
            ("│ ", "├─")
        };
        // PostgreSQL indents the first child by two spaces and deeper levels by six.
        let prefix = guide.repeat(indent.saturating_sub(2) / 6);
        spans.push(Span::styled(
            format!("{prefix}{branch} "),
            Style::new().fg(theme.muted),
        ));
        child.trim_start()
    } else if text.starts_with(' ') {
        return Line::styled(text.to_owned(), Style::new().fg(theme.muted));
    } else {
        text
    };
    let (estimate, runtime) = node.split_at(node.find("(actual ").unwrap_or(node.len()));
    let (label, cost) = estimate.split_at(estimate.find("(cost=").unwrap_or(estimate.len()));
    spans.push(Span::styled(label.to_owned(), bold.fg(theme.accent)));
    if !cost.is_empty() {
        spans.push(Span::styled(cost.to_owned(), Style::new().fg(theme.action)));
    }
    if !runtime.is_empty() {
        spans.push(Span::styled(runtime.to_owned(), bold.fg(theme.success)));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_plan_lines_preserve_estimates_and_actual_measurements() {
        let theme = Theme::deep_space();
        let text = "        ->  Index Scan  (cost=0.0..2.0) (actual time=0.0..1.0)";
        let row = line(text, IconSet::new(IconMode::Unicode), theme);
        assert_eq!(
            row.to_string(),
            "│ ├─ Index Scan  (cost=0.0..2.0) (actual time=0.0..1.0)"
        );
        assert_eq!(row.spans[1].style.fg, Some(theme.accent));
        assert_eq!(row.spans[2].style.fg, Some(theme.action));
        assert_eq!(row.spans[3].style.fg, Some(theme.success));
        assert_eq!(
            line(text, IconSet::new(IconMode::Ascii), theme).spans[0].content,
            "| +- "
        );
    }

    #[test]
    fn only_current_text_explain_results_use_the_full_width_and_keep_grid_targets() {
        use crate::{
            db::query::ColumnMeta,
            model::{
                execution_target::ExecutionTarget, tab::LastExecution,
                workspace::ConnectionIdentity,
            },
            sql::{ExecutionDraft, ScopeKind, ScopeSource, TextRange},
            ui::{HitTarget, UiState, render_result_table},
        };
        use ratatui::{Terminal, backend::TestBackend};

        let mut tab = ConsoleTab::new("query");
        let sql = "explain select 1";
        let profile_id = uuid::Uuid::nil();
        let draft = ExecutionDraft::new(
            tab.id,
            0,
            ConnectionIdentity {
                profile_id,
                generation: 1,
            },
            ExecutionTarget {
                profile_id,
                database: "db".into(),
                schema: None,
            },
            0,
            0,
            ScopeKind::CurrentStatement,
            ScopeSource::Contiguous(TextRange::new(0, sql.len())),
            sql.into(),
            SqlDialect::Postgres,
            tab.transaction_mode,
            tab.transaction_state,
        );
        tab.generation = 1;
        tab.last_execution = Some(LastExecution {
            draft,
            result: ExecutionResult::Succeeded,
        });
        let raw = "  ->  Index Scan on items (cost=0.0..1.0) (actual time=0.0..0.2)";
        let mut result = ResultSet {
            columns: vec![ColumnMeta {
                name: "QUERY PLAN".into(),
                type_name: "TEXT".into(),
            }],
            rows: vec![
                vec![CellValue::Text("Sort".into())],
                vec![CellValue::Text(raw.into())],
            ],
            affected_rows: 0,
        };
        assert!(is_text_plan(&tab, &result));
        for width in [28, 100] {
            let mut terminal = Terminal::new(TestBackend::new(width, 5)).unwrap();
            let mut state = UiState::new();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render_result_table(frame, area, &tab, &result, Theme::deep_space(), &mut state)
                })
                .unwrap();
            let row = (0..width)
                .map(|x| terminal.backend().buffer()[(x, 2)].symbol())
                .collect::<String>();
            assert!(row.contains("Index Scan"), "{row}");
            assert_eq!(row.contains("actual time"), width == 100);
            assert!(state.hit_regions.iter().any(|region| matches!(
                region.target,
                HitTarget::ResultCell { row: 1, column: 0 }
            )));
            assert!(
                !state
                    .hit_regions
                    .iter()
                    .any(|region| matches!(region.target, HitTarget::GridColumnSort(_)))
            );
        }
        assert_eq!(result.rows[1][0], CellValue::Text(raw.into()));
        tab.generation += 1;
        assert!(!is_text_plan(&tab, &result));
        tab.generation -= 1;
        result.columns[0].type_name = "JSON".into();
        assert!(!is_text_plan(&tab, &result));
        result.columns[0].type_name = "TEXT".into();
        tab.last_execution.as_mut().unwrap().draft.sql = "SELECT 'Sort' AS \"QUERY PLAN\"".into();
        assert!(!is_text_plan(&tab, &result));
    }
}
