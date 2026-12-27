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

const SQLITE_COLUMNS: &[&str] = &["id", "parent", "notused", "detail"];
const MYSQL_COLUMNS: &[&str] = &[
    "id",
    "select_type",
    "table",
    "partitions",
    "type",
    "possible_keys",
    "key",
    "key_len",
    "ref",
    "rows",
    "filtered",
    "Extra",
];
const BAR_WIDTH: u16 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    Postgres,
    Sqlite(std::sync::Arc<[Node]>),
    MySql { max_rows: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Node {
    parent: Option<usize>,
    has_sibling: bool,
}

/// Cache only the immutable execution's topology or scale. No SQL, labels or
/// result cells are retained by the UI.
#[derive(Debug, Default)]
pub(super) struct Cache(Option<(uuid::Uuid, u64, Plan)>);

impl Cache {
    pub(super) fn get(&mut self, tab: &ConsoleTab, result: &ResultSet) -> Option<Plan> {
        let last = tab.last_execution.as_ref()?;
        let outcome = tab.outcome.as_ref()?;
        if tab.query_status != QueryStatus::Idle
            || tab.derived.is_some()
            || last.result != ExecutionResult::Succeeded
            || last.draft.console_id != tab.id
            || last.draft.query_generation.checked_add(1) != Some(tab.generation)
            || last.draft.statement_count != 1
            || outcome.stats.truncated
            || outcome.stats.response_error.is_some()
            || !matches!(outcome.result_sets.as_slice(), [set] if std::ptr::eq(set, result))
            || result.rows.is_empty()
        {
            return None;
        }
        let cached = self.0.as_ref().and_then(|(id, generation, plan)| {
            ((*id, *generation) == (tab.id, tab.generation)).then_some(plan)
        });
        let plan = Plan::detect(last.draft.dialect, &last.draft.sql, result, cached)?;
        self.0 = Some((tab.id, tab.generation, plan.clone()));
        Some(plan)
    }
}

impl Plan {
    pub(crate) fn detect(
        dialect: SqlDialect,
        sql: &str,
        result: &ResultSet,
        cached: Option<&Self>,
    ) -> Option<Self> {
        let sql = sql.trim_start();
        let rest = sql.get(7..)?;
        if !sql[..7].eq_ignore_ascii_case("explain")
            || !rest.starts_with(|ch: char| ch.is_ascii_whitespace() || ch == '(')
        {
            return None;
        }
        let mut words = rest.split_ascii_whitespace();
        let columns_match = |names: &[&str]| {
            result
                .columns
                .iter()
                .map(|column| column.name.as_str())
                .eq(names.iter().copied())
        };
        match dialect {
            SqlDialect::Postgres
                if matches!(result.columns.as_slice(), [column] if column.name == "QUERY PLAN" && column.type_name.eq_ignore_ascii_case("text"))
                    && matches!(result.rows.first()?.as_slice(), [CellValue::Text(text)] if text.starts_with(|c: char| c.is_ascii_alphabetic()))
                    && (matches!(cached, Some(Self::Postgres))
                        || result
                            .rows
                            .iter()
                            .all(|row| matches!(row.as_slice(), [CellValue::Text(_)]))) =>
            {
                Some(Self::Postgres)
            }
            SqlDialect::Sqlite
                if columns_match(SQLITE_COLUMNS)
                    && words.next()?.eq_ignore_ascii_case("query")
                    && words.next()?.eq_ignore_ascii_case("plan") =>
            {
                if let Some(Self::Sqlite(nodes)) = cached
                    && nodes.len() == result.rows.len()
                {
                    return Some(Self::Sqlite(nodes.clone()));
                }
                sqlite_nodes(result).map(|nodes| Self::Sqlite(nodes.into()))
            }
            SqlDialect::MySql if columns_match(MYSQL_COLUMNS) => {
                if let Some(Self::MySql { max_rows }) = cached {
                    return Some(Self::MySql {
                        max_rows: *max_rows,
                    });
                }
                let mut max_rows = 0;
                for row in &result.rows {
                    if row.len() != MYSQL_COLUMNS.len()
                        || !matches!(&row[4], CellValue::Text(_) | CellValue::Null)
                        || !matches!(&row[6], CellValue::Text(_) | CellValue::Null)
                    {
                        return None;
                    }
                    let count = match row[9] {
                        CellValue::Integer(n) => u64::try_from(n).ok()?,
                        CellValue::Unsigned(n) => n,
                        CellValue::Null => 0,
                        _ => return None,
                    };
                    max_rows = max_rows.max(count);
                }
                Some(Self::MySql { max_rows })
            }
            _ => None,
        }
    }

    pub(super) fn fit(&self, widths: &mut [u16], available: u16, overrides: &[Option<u16>]) {
        let (index, width) = match self {
            Self::Postgres => (0, available.max(1)),
            Self::Sqlite(_) => {
                let rest = widths[..3].iter().fold(available, |left, width| {
                    left.saturating_sub(width.saturating_add(1))
                });
                (3, widths[3].max(rest))
            }
            Self::MySql { max_rows } if *max_rows > 0 => {
                (9, widths[9].saturating_add(BAR_WIDTH + 1))
            }
            Self::MySql { .. } => return,
        };
        if overrides.get(index).is_none_or(Option::is_none) {
            widths[index] = width;
        }
    }

    /// Only visible cells are projected, after bounding and terminal sanitization.
    pub(super) fn cell(
        &self,
        row: usize,
        column: usize,
        text: &str,
        width: u16,
        icons: IconSet,
        theme: Theme,
    ) -> Option<Line<'static>> {
        let ascii = icons.mode() == IconMode::Ascii;
        let bold = Style::new().add_modifier(Modifier::BOLD);
        match (self, column) {
            (Self::Postgres, 0) => Some(postgres_line(text, icons, theme)),
            (Self::Sqlite(nodes), 3) => {
                let mut prefix = Vec::new();
                let mut parent = nodes[row].parent;
                while let Some(index) = parent
                    && prefix.len() < usize::from(width / 4)
                {
                    prefix.push(match (nodes[index].has_sibling, ascii) {
                        (false, _) => "  ",
                        (true, true) => "| ",
                        (true, false) => "│ ",
                    });
                    parent = nodes[index].parent;
                }
                prefix.reverse();
                prefix.push(match (nodes[row].has_sibling, ascii) {
                    (true, true) => "+- ",
                    (true, false) => "├─ ",
                    (false, true) => "\\- ",
                    (false, false) => "└─ ",
                });
                let color = if text.starts_with("SEARCH ") {
                    theme.success
                } else if text.starts_with("SCAN ") || text.starts_with("USE TEMP B-TREE") {
                    theme.warning
                } else {
                    theme.action
                };
                let (operation, index) = text.split_at(text.find(" USING ").unwrap_or(text.len()));
                Some(Line::from(vec![
                    Span::styled(prefix.concat(), Style::new().fg(theme.muted)),
                    Span::styled(operation.to_owned(), bold.fg(color)),
                    Span::styled(index.to_owned(), Style::new().fg(theme.accent)),
                ]))
            }
            (Self::MySql { .. }, 4) => {
                let color = match text {
                    "ALL" => theme.warning,
                    "index" => theme.action,
                    "eq_ref" | "ref" | "range" | "ref_or_null" | "const" | "system" => {
                        theme.success
                    }
                    _ => theme.text,
                };
                Some(Line::styled(text.to_owned(), bold.fg(color)))
            }
            (Self::MySql { .. }, 6) => Some(Line::styled(text.to_owned(), bold.fg(theme.accent))),
            (Self::MySql { max_rows }, 9) if *max_rows > 0 => {
                let count = text.parse::<u64>().ok()?;
                let mut line = Line::styled(text.to_owned(), bold.fg(theme.text));
                if count <= *max_rows && width as usize > text.len() + BAR_WIDTH as usize {
                    let size =
                        (u128::from(count) * u128::from(BAR_WIDTH)).div_ceil(u128::from(*max_rows));
                    let bars = if ascii { "#" } else { "▰" }.repeat(size as usize);
                    line.push_span(Span::styled(
                        format!(" {bars}"),
                        Style::new().fg(theme.action),
                    ));
                }
                Some(line)
            }
            _ => None,
        }
    }
}

/// SQLite emits a preorder traversal. Keep parent indices and sibling flags
/// instead of building indentation strings for all rows on every redraw.
fn sqlite_nodes(result: &ResultSet) -> Option<Vec<Node>> {
    let mut seen = std::collections::HashSet::new();
    let mut path: Vec<(i64, usize)> = Vec::new();
    let mut nodes: Vec<Node> = Vec::with_capacity(result.rows.len());
    for (index, row) in result.rows.iter().enumerate() {
        let [
            CellValue::Integer(id),
            CellValue::Integer(parent),
            CellValue::Integer(_),
            CellValue::Text(_),
        ] = row.as_slice()
        else {
            return None;
        };
        if *id <= 0 || !seen.insert(*id) {
            return None;
        }
        let mut sibling = None;
        while path.last().map_or(0, |&(id, _)| id) != *parent {
            sibling = Some(path.pop()?.1);
        }
        if let Some(previous) = sibling {
            nodes[previous].has_sibling = true;
        }
        nodes.push(Node {
            parent: path.last().map(|&(_, i)| i),
            has_sibling: false,
        });
        path.push((*id, index));
    }
    Some(nodes)
}

/// Project only the bounded, terminal-sanitized portion of each visible row.
fn postgres_line(text: &str, icons: IconSet, theme: Theme) -> Line<'static> {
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
mod tests;
