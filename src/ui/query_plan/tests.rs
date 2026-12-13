use crate::{
    db::query::{ColumnMeta, QueryOutcome},
    model::{execution_target::ExecutionTarget, tab::LastExecution, workspace::ConnectionIdentity},
    sql::{ExecutionDraft, ScopeKind, ScopeSource, TextRange},
    ui::{HitTarget, UiState, render_result_table},
};
use ratatui::{Terminal, backend::TestBackend};

use super::*;

#[test]
fn visible_plan_lines_preserve_estimates_and_actual_measurements() {
    let theme = Theme::deep_space();
    let text = "        ->  Index Scan  (cost=0.0..2.0) (actual time=0.0..1.0)";
    let row = postgres_line(text, IconSet::new(IconMode::Unicode), theme);
    assert_eq!(
        row.to_string(),
        "│ ├─ Index Scan  (cost=0.0..2.0) (actual time=0.0..1.0)"
    );
    assert_eq!(row.spans[1].style.fg, Some(theme.accent));
    assert_eq!(row.spans[2].style.fg, Some(theme.action));
    assert_eq!(row.spans[3].style.fg, Some(theme.success));
    assert_eq!(
        postgres_line(text, IconSet::new(IconMode::Ascii), theme).spans[0].content,
        "| +- "
    );
}

fn finished_tab(dialect: SqlDialect, sql: &str, outcome: QueryOutcome) -> ConsoleTab {
    let mut tab = ConsoleTab::new("query");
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
        dialect,
        tab.transaction_mode,
        tab.transaction_state,
    );
    tab.generation = 1;
    tab.last_execution = Some(LastExecution {
        draft,
        result: ExecutionResult::Succeeded,
    });

    tab.outcome = Some(outcome);
    tab
}

fn completed_plan(tab: &ConsoleTab) -> Option<Plan> {
    Cache::default().get(tab, &tab.outcome.as_ref()?.result_sets[0])
}

#[test]
fn only_current_text_explain_results_use_the_full_width_and_keep_grid_targets() {
    let raw = "  ->  Index Scan on items (cost=0.0..1.0) (actual time=0.0..0.2)";
    let result = ResultSet {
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

    let mut tab = finished_tab(
        SqlDialect::Postgres,
        "explain select 1",
        QueryOutcome::from_result_set(result, Default::default(), Default::default()),
    );
    let result = &tab.outcome.as_ref().unwrap().result_sets[0];
    assert!(matches!(completed_plan(&tab), Some(Plan::Postgres)));
    for width in [28, 100] {
        let mut terminal = Terminal::new(TestBackend::new(width, 5)).unwrap();
        let mut state = UiState::new();
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_result_table(
                    frame,
                    area,
                    &tab,
                    result,
                    &tab.grid,
                    Theme::deep_space(),
                    &mut state,
                )
            })
            .unwrap();
        let row = (0..width)
            .map(|x| terminal.backend().buffer()[(x, 2)].symbol())
            .collect::<String>();
        assert!(row.contains("Index Scan"), "{row}");
        assert_eq!(row.contains("actual time"), width == 100);
        assert!(
            state
                .hit_regions
                .iter()
                .any(|region| matches!(region.target, HitTarget::ResultCell { row: 1, column: 0 }))
        );
        assert!(
            !state
                .hit_regions
                .iter()
                .any(|region| matches!(region.target, HitTarget::GridColumnSort(_)))
        );
    }
    assert_eq!(result.rows[1][0], CellValue::Text(raw.into()));
    tab.generation += 1;
    assert!(completed_plan(&tab).is_none());
    tab.generation -= 1;
    tab.outcome.as_mut().unwrap().result_sets[0].columns[0].type_name = "JSON".into();
    assert!(completed_plan(&tab).is_none());
    tab.outcome.as_mut().unwrap().result_sets[0].columns[0].type_name = "TEXT".into();
    tab.last_execution.as_mut().unwrap().draft.sql = "SELECT 'Sort' AS \"QUERY PLAN\"".into();
    assert!(completed_plan(&tab).is_none());
}

#[tokio::test]
async fn sqlite_plan_uses_the_real_parent_ids_and_preserves_grid_values() {
    let profile = crate::profile::import_connection_url("sqlite::memory:", Some("test"))
        .unwrap()
        .profile;
    let db = crate::db::DatabaseConnection::connect(&profile, None)
        .await
        .unwrap();
    db.execute("CREATE TABLE items(id INTEGER PRIMARY KEY, title TEXT)")
        .await
        .unwrap();
    let sql = "EXPLAIN QUERY PLAN SELECT id FROM items WHERE id=1 UNION ALL SELECT id FROM items";
    let mut tab = finished_tab(SqlDialect::Sqlite, sql, db.execute(sql).await.unwrap());
    let result = &tab.outcome.as_ref().unwrap().result_sets[0];
    let mut cache = Cache::default();
    let plan = cache.get(&tab, result).unwrap();
    let Plan::Sqlite(ref nodes) = plan else {
        panic!("expected SQLite tree")
    };
    let Plan::Sqlite(second) = cache.get(&tab, result).unwrap() else {
        unreachable!()
    };
    assert!(std::sync::Arc::ptr_eq(nodes, &second));
    let mut state = UiState::new();
    state.activity_icons = IconSet::new(IconMode::Ascii);
    let theme = Theme::deep_space();
    let mut terminal = Terminal::new(TestBackend::new(132, 12)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            render_result_table(frame, area, &tab, result, &tab.grid, theme, &mut state);
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    for (prefix, color) in [("SEARCH ", theme.success), ("SCAN ", theme.warning)] {
        let row = result
            .rows
            .iter()
            .position(|row| matches!(&row[3], CellValue::Text(text) if text.starts_with(prefix)))
            .unwrap();
        let target = state
            .hit_regions
            .iter()
            .find(|hit| matches!(hit.target,HitTarget::ResultCell{row:r,column:3} if r == row))
            .unwrap()
            .area;
        let detail = (target.x..target.right())
            .map(|x| buffer[(x, target.y)].symbol())
            .collect::<String>();
        let label = detail.find(prefix).unwrap();
        assert!(detail[..label].contains("\\- "), "{detail}");
        assert_eq!(buffer[(target.x + label as u16, target.y)].fg, color);
        assert!(result.rows[row][3].clipboard_text().starts_with(prefix));
    }
    tab.outcome.as_mut().unwrap().stats.truncated = true;
    assert!(completed_plan(&tab).is_none());
}

fn fixture(names: &[&str], rows: Vec<Vec<CellValue>>) -> ResultSet {
    ResultSet {
        columns: names
            .iter()
            .map(|name| ColumnMeta {
                name: name.to_string(),
                type_name: String::new(),
            })
            .collect(),
        rows,
        affected_rows: 0,
    }
}

#[test]
fn sqlite_malformed_trees_fall_back_to_plain_results() {
    let row = |id, parent| {
        vec![
            CellValue::Integer(id),
            CellValue::Integer(parent),
            CellValue::Integer(0),
            CellValue::Text("SCAN items".into()),
        ]
    };
    for rows in [
        vec![row(1, 1)],
        vec![row(1, 0), row(1, 0)],
        vec![row(1, 0), row(2, 8)],
        vec![row(1, 0), row(2, 0), row(3, 1)],
    ] {
        let result = fixture(SQLITE_COLUMNS, rows);
        assert!(
            Plan::detect(
                SqlDialect::Sqlite,
                "EXPLAIN QUERY PLAN SELECT 1",
                &result,
                None
            )
            .is_none()
        );
    }
}

#[test]
fn mysql_access_index_and_relative_row_estimates_keep_raw_values() {
    let row = |kind: &str, count| {
        let mut row = vec![CellValue::Null; MYSQL_COLUMNS.len()];
        row[4] = CellValue::Text(kind.into());
        row[6] = CellValue::Text("idx_id".into());
        row[9] = CellValue::Unsigned(count);
        row
    };
    let mut result = fixture(MYSQL_COLUMNS, vec![row("ALL", u64::MAX), row("eq_ref", 1)]);
    let sql = "EXPLAIN SELECT id FROM items";
    let plan = Plan::detect(SqlDialect::MySql, sql, &result, None).unwrap();
    let theme = Theme::deep_space();
    let cell = |r: usize, c: usize, width| {
        plan.cell(
            r,
            c,
            &result.rows[r][c].clipboard_text(),
            width,
            IconSet::new(IconMode::Ascii),
            theme,
        )
        .unwrap()
    };
    assert_eq!(cell(0, 4, 12).style.fg, Some(theme.warning));
    assert_eq!(cell(1, 4, 12).style.fg, Some(theme.success));
    assert_eq!(cell(1, 6, 12).style.fg, Some(theme.accent));
    assert_eq!(cell(0, 9, 32).to_string(), format!("{} ######", u64::MAX));
    assert_eq!(cell(1, 9, 32).to_string(), "1 #");
    assert_eq!(cell(1, 9, 3).to_string(), "1");
    assert_eq!(result.rows[0][9], CellValue::Unsigned(u64::MAX));
    result.columns.swap(4, 5);
    assert!(Plan::detect(SqlDialect::MySql, sql, &result, None).is_none());
}

#[tokio::test]
#[ignore = "requires an isolated MySQL 8 database"]
async fn mysql_plan_matches_adapter_output() {
    let url = std::env::var("LAZYDB_TEST_MYSQL_URL").expect("MySQL test URL required");
    let imported = crate::profile::import_connection_url(&url, Some("mysql-query-plan")).unwrap();
    let db = crate::db::DatabaseConnection::connect(
        &imported.profile,
        imported.transient_password.as_ref(),
    )
    .await
    .unwrap();
    let sql = "EXPLAIN SELECT * FROM (SELECT 1 AS n UNION ALL SELECT 2) AS items";
    let tab = finished_tab(SqlDialect::MySql, sql, db.execute(sql).await.unwrap());
    db.close().await;
    assert!(matches!(
        completed_plan(&tab),
        Some(Plan::MySql { max_rows: 1.. })
    ));
}
