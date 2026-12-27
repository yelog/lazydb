//! Conservative, estimate-only statements. The driver's connection also enforces read-only access.
use super::{SqlDialect, SqlRisk, classify_sql, dialect::parse_sql};
use sqlparser::ast::{Expr, Query, SetExpr, Statement, TableFactor, Value, Visit, Visitor};
use std::ops::ControlFlow;

struct Check;

impl Visitor for Check {
    type Break = &'static str;
    fn pre_visit_statement(&mut self, node: &Statement) -> ControlFlow<Self::Break> {
        if matches!(node, Statement::Query(_)) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break("Only SELECT queries can be explained")
        }
    }
    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if !query.locks.is_empty()
            || !matches!(
                &*query.body,
                SetExpr::Select(_) | SetExpr::Query(_) | SetExpr::SetOperation { .. }
            )
        {
            return ControlFlow::Break("Locking reads and non-SELECT queries are not supported");
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_table_factor(&mut self, table: &TableFactor) -> ControlFlow<Self::Break> {
        match table {
            TableFactor::Table { args: None, .. }
            | TableFactor::Derived { .. }
            | TableFactor::NestedJoin { .. } => ControlFlow::Continue(()),
            _ => ControlFlow::Break("Table functions cannot be explained automatically"),
        }
    }
    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Value(v) if matches!(v.value, Value::Placeholder(_)) => {
                ControlFlow::Break("Replace placeholders with literal values first")
            }
            Expr::Function(f)
                if !matches!(
                    f.name.to_string().to_ascii_lowercase().as_str(),
                    "count"
                        | "sum"
                        | "avg"
                        | "min"
                        | "max"
                        | "lower"
                        | "upper"
                        | "length"
                        | "coalesce"
                        | "abs"
                        | "round"
                        | "row_number"
                        | "rank"
                        | "dense_rank"
                ) =>
            {
                ControlFlow::Break("The function is not supported for automatic plans")
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

pub(crate) fn statement(sql: &str, dialect: SqlDialect) -> Result<String, &'static str> {
    let prefix = match dialect {
        SqlDialect::Sqlite => "EXPLAIN QUERY PLAN",
        SqlDialect::Postgres => "EXPLAIN (FORMAT TEXT, ANALYZE FALSE)",
        _ => return Err("Estimated plans are available for SQLite and PostgreSQL"),
    };
    let invalid = "Select exactly one read-only SELECT statement";
    let parsed = parse_sql(dialect, sql).map_err(|_| invalid)?;
    let [stmt] = parsed.as_slice() else {
        return Err(invalid);
    };
    if let ControlFlow::Break(reason) = stmt.visit(&mut Check) {
        return Err(reason);
    }
    if classify_sql(sql, dialect).risks != [SqlRisk::ReadOnly] || sql.contains('\0') {
        return Err(invalid);
    }
    // SQLite's raw executor can run a batch. Reject ambiguous separators even if the
    // front-end dialect and the native tokenizer were to disagree on quoting.
    if dialect == SqlDialect::Sqlite && sql.trim_end().trim_end_matches(';').contains(';') {
        return Err("Embedded semicolons are not supported by SQLite plan preview");
    }
    let wrapped = format!("{prefix} {sql}");
    if classify_sql(&wrapped, dialect).risks != [SqlRisk::ReadOnly] {
        return Err("The estimated plan could not be classified safely");
    }
    Ok(wrapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_read_only_scope_without_paging_or_execution() {
        for dialect in [SqlDialect::Sqlite, SqlDialect::Postgres] {
            for sql in [
                "SELECT * FROM t LIMIT 20;",
                "WITH a AS (SELECT id FROM t) SELECT count(*) FROM a JOIN b ON b.id=a.id",
            ] {
                let generated = statement(sql, dialect).unwrap();
                assert!(generated.ends_with(sql));
                assert!(generated.starts_with(if dialect == SqlDialect::Sqlite {
                    "EXPLAIN QUERY PLAN "
                } else {
                    "EXPLAIN (FORMAT TEXT, ANALYZE FALSE) "
                }));
            }
            for sql in [
                "",
                "EXPLAIN SELECT 1",
                "SELECT 1; SELECT 2",
                "SELECT 1 INTO x",
                "DELETE FROM t",
                "SELECT * FROM t FOR UPDATE",
                "WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a",
                "SELECT dangerous()",
                "SELECT * FROM untrusted()",
                "SELECT $1",
                "SELECT ?",
            ] {
                assert!(statement(sql, dialect).is_err(), "{dialect:?} {sql}");
            }
        }
        assert!(statement("SELECT 1", SqlDialect::MySql).is_err());
    }
}
