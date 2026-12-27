use sqlparser::{
    ast::{GroupByExpr, JoinOperator, SelectItem, SetExpr, Statement, TableFactor},
    parser::Parser,
};

use super::{
    SqlDialect, dialect::parser_dialect, relation_filter::validate_relation_preview_options,
};
use crate::model::pagination::PageRequest;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DerivedQueryError(pub String);

impl std::fmt::Display for DerivedQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DerivedQueryError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaginatedSql {
    pub page_sql: String,
    pub count_sql: String,
}

pub fn derived_query_capable(source: &str, dialect: SqlDialect) -> bool {
    parse_source(source, dialect).is_ok()
}

/// The wire protocol identifies a table and column but cannot distinguish two
/// aliases of the same table. Check the row-producing FROM, not nested EXISTS
/// dependencies. Only peel the transparent wrappers produced below.
pub(crate) fn postgres_editable_query(sql: &str) -> bool {
    let Ok(statements) = Parser::parse_sql(parser_dialect(SqlDialect::Postgres), sql) else {
        return false;
    };
    let [Statement::Query(query)] = statements.as_slice() else {
        return false;
    };
    let mut query = query.as_ref();
    loop {
        let SetExpr::Select(select) = query.body.as_ref() else {
            return false;
        };
        let [from] = select.from.as_slice() else {
            return false;
        };
        if query.with.is_some()
            || !query.locks.is_empty()
            || select.into.is_some()
            || select.distinct.is_some()
            || select.having.is_some()
            || !matches!(&select.group_by, GroupByExpr::Expressions(exprs, _) if exprs.is_empty())
        {
            return false;
        }
        if let TableFactor::Derived {
            subquery,
            alias: Some(alias),
            ..
        } = &from.relation
            && matches!(
                alias.name.value.as_str(),
                "__lazydb_page" | "__lazydb_result"
            )
            && matches!(select.projection.as_slice(), [SelectItem::Wildcard(_)])
            && from.joins.is_empty()
        {
            query = subquery;
            continue;
        }
        if from.joins.iter().any(|join| {
            !matches!(
                join.join_operator,
                JoinOperator::Join(_) | JoinOperator::Inner(_)
            )
        }) {
            return false;
        }
        let mut names = std::collections::HashSet::new();
        return std::iter::once(&from.relation)
            .chain(from.joins.iter().map(|join| &join.relation))
            .all(|table| {
                let TableFactor::Table {
                    name, args: None, ..
                } = table
                else {
                    return false;
                };
                // Conservatively reject a repeated terminal name even if only
                // one reference is schema-qualified. PostgreSQL truncates long
                // identifiers, so those cannot prove distinctness either.
                name.0
                    .last()
                    .and_then(|part| part.as_ident())
                    .is_some_and(|ident| {
                        ident.value.len() <= 63 && names.insert(ident.value.to_ascii_lowercase())
                    })
            });
    }
}

/// Builds the default page query for a single read-only SELECT.
pub fn bounded_query(source: &str, dialect: SqlDialect) -> Option<String> {
    build_paginated_query(source, dialect, PageRequest::first(Default::default()))
        .ok()
        .map(|query| query.page_sql)
}

pub fn build_paginated_query(
    source: &str,
    dialect: SqlDialect,
    page: PageRequest,
) -> Result<PaginatedSql, DerivedQueryError> {
    let source = parse_source(source, dialect)?;
    Ok(wrap_paginated_source(&source, dialect, page, None))
}

pub fn build_derived_query(
    source: &str,
    where_clause: &str,
    order_by_clause: &str,
    dialect: SqlDialect,
) -> Result<String, DerivedQueryError> {
    Ok(build_derived_paginated_query(
        source,
        where_clause,
        order_by_clause,
        dialect,
        PageRequest::first(Default::default()),
    )?
    .page_sql)
}

pub fn build_derived_paginated_query(
    source: &str,
    where_clause: &str,
    order_by_clause: &str,
    dialect: SqlDialect,
    page: PageRequest,
) -> Result<PaginatedSql, DerivedQueryError> {
    let source = parse_source(source, dialect)?;
    let options = validate_relation_preview_options(where_clause, order_by_clause, dialect)
        .map_err(|error| DerivedQueryError(error.to_string()))?;
    let sql = filtered_source(&source, dialect, options.where_clause.as_deref());
    Ok(wrap_paginated_source(
        &sql,
        dialect,
        page,
        options.order_by_clause,
    ))
}

pub(super) fn filtered_source(
    source: &str,
    dialect: SqlDialect,
    predicate: Option<&str>,
) -> String {
    let mut sql = format!(
        "SELECT * FROM {}",
        derived_source(source, dialect, "__lazydb_result")
    );
    if let Some(clause) = predicate {
        sql.push_str(" WHERE ");
        sql.push_str(clause);
    }
    sql
}

fn wrap_paginated_source(
    source: &str,
    dialect: SqlDialect,
    page: PageRequest,
    order_by: Option<String>,
) -> PaginatedSql {
    let limit = page.size.lookahead_limit();
    let offset = page.offset;
    if dialect == SqlDialect::Oracle {
        let page_source = derived_source(source, dialect, "__lazydb_page");
        let count_source = derived_source(source, dialect, "__lazydb_count");
        let order_by = order_by
            .map(|clause| format!(" ORDER BY {clause}"))
            .unwrap_or_default();
        return PaginatedSql {
            page_sql: format!(
                "SELECT * FROM {page_source}{order_by} OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY"
            ),
            count_sql: format!("SELECT COUNT(*) FROM {count_source}"),
        };
    }
    if dialect == SqlDialect::SqlServer {
        let page_alias = derived_alias(dialect, "__lazydb_page");
        let count_alias = derived_alias(dialect, "__lazydb_count");
        let order_by = order_by.unwrap_or_else(|| "(SELECT NULL)".to_owned());
        return PaginatedSql {
            page_sql: format!(
                "SELECT * FROM ({source}) AS {page_alias} ORDER BY {order_by} OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY"
            ),
            count_sql: format!("SELECT COUNT(*) FROM ({source}) AS {count_alias}"),
        };
    }
    let order_by = order_by
        .map(|clause| format!(" ORDER BY {clause}"))
        .unwrap_or_default();
    PaginatedSql {
        page_sql: format!(
            "SELECT * FROM ({source}) AS __lazydb_page{order_by} LIMIT {limit} OFFSET {offset}"
        ),
        count_sql: format!("SELECT COUNT(*) FROM ({source}) AS __lazydb_count"),
    }
}

fn derived_source(source: &str, dialect: SqlDialect, name: &str) -> String {
    if dialect == SqlDialect::Oracle {
        return format!("(\n{source}\n) {}", name.trim_start_matches('_'));
    }
    format!("({source}) AS {}", derived_alias(dialect, name))
}

fn derived_alias(dialect: SqlDialect, name: &str) -> String {
    if dialect == SqlDialect::SqlServer {
        format!("[{name}]")
    } else {
        name.to_owned()
    }
}

fn parse_source(source: &str, dialect: SqlDialect) -> Result<String, DerivedQueryError> {
    // GoogleSQL value tables (SELECT AS STRUCT / VALUE), duplicate column names,
    // and ordering can change meaning inside a SELECT * wrapper. Keep execution
    // and result budgets in the adapter until a semantics-preserving path exists.
    if dialect == SqlDialect::BigQuery {
        return Err(DerivedQueryError(
            "derived result queries are not supported for GoogleSQL".into(),
        ));
    }
    let prepared = if dialect == SqlDialect::Oracle {
        super::oracle::prepare_oracle_statement(source)
            .map_err(|error| DerivedQueryError(error.to_string()))?
    } else {
        std::borrow::Cow::Borrowed(source)
    };
    let source = prepared.as_ref();
    let statements = Parser::parse_sql(parser_dialect(dialect), source)
        .map_err(|error| DerivedQueryError(format!("source query cannot be parsed: {error}")))?;
    let [Statement::Query(query)] = statements.as_slice() else {
        return Err(DerivedQueryError(
            "derived results require one read-only SELECT query".into(),
        ));
    };
    if !query.locks.is_empty() {
        return Err(DerivedQueryError(
            "lock-bearing queries are not supported".into(),
        ));
    }
    let risk = super::classify_sql(source, dialect);
    if risk.statement_count != 1 || risk.risks != [super::SqlRisk::ReadOnly] {
        return Err(DerivedQueryError(
            "derived results require one read-only SELECT query".into(),
        ));
    }
    if dialect == SqlDialect::Oracle {
        return Ok(source.trim_end().to_owned());
    }
    // Keep the original SQL for history. In the wrapper, only include the
    // statement itself so a terminator before a trailing comment stays out.
    let statement = source
        .get(..risk.statements[0].range.end)
        .ok_or_else(|| DerivedQueryError("source query has an invalid statement range".into()))?;
    let statement = statement.strip_suffix(';').unwrap_or(statement).trim_end();
    let mut wrapped = statement.to_owned();
    // A line comment on the final line would consume the generated closing
    // parenthesis, alias and LIMIT. Leave quoted comment markers untouched.
    let tail = statement.rsplit('\n').next().unwrap_or_default();
    if (tail.contains("--") || tail.contains('#') || tail.contains("//"))
        && sqlparser::tokenizer::Tokenizer::new(parser_dialect(dialect), statement)
            .tokenize()
            .is_ok_and(|tokens| {
                matches!(
                    tokens.last(),
                    Some(sqlparser::tokenizer::Token::Whitespace(
                        sqlparser::tokenizer::Whitespace::SingleLineComment { .. }
                    ))
                )
            })
    {
        wrapped.push('\n');
    }
    Ok(wrapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editable_postgres_projection_survives_console_wrappers() {
        for sql in [
            "SELECT * FROM users",
            "SELECT u.id AS key, u.name AS label, 1 FROM users u WHERE u.id > 1 ORDER BY key",
            "SELECT j.*, t.id AS config_id, t.mail_sql, EXISTS (SELECT 1 FROM mail_job other WHERE other.id <> j.id) AS shared FROM mail_job j JOIN mail_config t ON t.id = j.cfg",
            "SELECT t.*, e.* FROM tools.tasks t INNER JOIN events e ON t.id = e.task_id",
        ] {
            let page = PageRequest::first(Default::default());
            let dialect = SqlDialect::Postgres;
            let paged = build_paginated_query(sql, dialect, page).unwrap();
            let filtered =
                build_derived_paginated_query(sql, "id > 2", "id DESC", dialect, page).unwrap();
            for source in [sql, &paged.page_sql, &filtered.page_sql] {
                assert!(postgres_editable_query(source), "{source}");
            }
        }
    }

    #[test]
    fn postgres_editability_rejects_ambiguous_sources_and_non_row_queries() {
        for sql in [
            "SELECT a.id, b.name FROM users a JOIN public.users b ON a.boss = b.id",
            "SELECT * FROM (SELECT a.id, b.name FROM USERS a JOIN users b ON true) AS __lazydb_page",
            "SELECT * FROM a LEFT JOIN b ON a.id = b.id",
            "SELECT * FROM a, b",
            "SELECT DISTINCT * FROM a",
            "SELECT id, name FROM a GROUP BY id",
            "SELECT * FROM a UNION ALL SELECT * FROM b",
            "WITH t AS (SELECT * FROM a) SELECT * FROM t",
            "SELECT * FROM (SELECT * FROM a) t",
            "SELECT * FROM a FOR UPDATE",
            "SELECT * FROM a; SELECT * FROM b",
            "DELETE FROM a RETURNING *",
        ] {
            assert!(!postgres_editable_query(sql), "{sql}");
        }
    }

    #[test]
    fn wraps_source_and_fragments_with_limit() {
        assert_eq!(
            build_derived_query(
                "SELECT id FROM users;",
                "id > 1",
                "id DESC",
                SqlDialect::Sqlite
            )
            .unwrap(),
            "SELECT * FROM (SELECT * FROM (SELECT id FROM users) AS __lazydb_result WHERE id > 1) AS __lazydb_page ORDER BY id DESC LIMIT 501 OFFSET 0"
        );
    }

    #[test]
    fn page_and_count_wrappers_survive_trailing_comments_and_quoted_punctuation() {
        for dialect in [
            SqlDialect::Postgres,
            SqlDialect::Sqlite,
            SqlDialect::DuckDb,
            SqlDialect::MySql,
            SqlDialect::MariaDb,
            SqlDialect::ClickHouse,
            SqlDialect::SqlServer,
        ] {
            for suffix in [" -- tail", "; -- tail", "; /* tail */", " -- tail\n;"] {
                let source = format!("SELECT '雪;--' AS label{suffix}");
                let page = PageRequest::first(Default::default());
                for query in [
                    build_paginated_query(&source, dialect, page).unwrap(),
                    build_derived_paginated_query(
                        &source,
                        "label = '雪;--'",
                        "label ASC",
                        dialect,
                        page,
                    )
                    .unwrap(),
                ] {
                    for sql in [query.page_sql, query.count_sql] {
                        assert!(sql.contains("SELECT '雪;--' AS label"), "{sql}");
                        assert!(
                            matches!(
                                Parser::parse_sql(parser_dialect(dialect), &sql).as_deref(),
                                Ok([Statement::Query(_)])
                            ),
                            "{dialect:?}: {sql}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_unsafe_sources() {
        for source in [
            "SELECT 1; SELECT 2",
            "EXPLAIN SELECT 1",
            "UPDATE t SET x = 1 RETURNING x",
            "SELECT * FROM t FOR UPDATE",
        ] {
            assert!(
                !derived_query_capable(source, SqlDialect::Sqlite),
                "{source}"
            );
        }
    }

    #[test]
    fn bounds_uncapped_selects() {
        assert_eq!(
            bounded_query("SELECT * FROM users;", SqlDialect::Sqlite),
            Some("SELECT * FROM (SELECT * FROM users) AS __lazydb_page LIMIT 501 OFFSET 0".into())
        );
    }

    #[test]
    fn preserves_existing_limits() {
        assert_eq!(
            bounded_query("SELECT * FROM users LIMIT 20;", SqlDialect::Sqlite),
            Some(
                "SELECT * FROM (SELECT * FROM users LIMIT 20) AS __lazydb_page LIMIT 501 OFFSET 0"
                    .into()
            )
        );
    }

    #[test]
    fn preserves_offset_and_supports_set_queries() {
        assert_eq!(
            bounded_query("SELECT * FROM users OFFSET 10", SqlDialect::Postgres),
            Some(
                "SELECT * FROM (SELECT * FROM users OFFSET 10) AS __lazydb_page LIMIT 501 OFFSET 0"
                    .into()
            )
        );
        assert_eq!(
            bounded_query("SELECT id FROM users UNION SELECT id FROM admins", SqlDialect::Sqlite),
            Some(
                "SELECT * FROM (SELECT id FROM users UNION SELECT id FROM admins) AS __lazydb_page LIMIT 501 OFFSET 0".into()
            )
        );
    }

    #[test]
    fn builds_page_and_count_queries_for_requested_page() {
        let query = build_paginated_query(
            "SELECT id FROM users;",
            SqlDialect::Sqlite,
            PageRequest::at(crate::model::pagination::PageSize::Ten, 20),
        )
        .unwrap();

        assert_eq!(
            query.page_sql,
            "SELECT * FROM (SELECT id FROM users) AS __lazydb_page LIMIT 11 OFFSET 20"
        );
        assert_eq!(
            query.count_sql,
            "SELECT COUNT(*) FROM (SELECT id FROM users) AS __lazydb_count"
        );
    }

    #[test]
    fn builds_filtered_page_and_count_queries_together() {
        let query = build_derived_paginated_query(
            "SELECT id FROM users;",
            "id > 1",
            "id DESC",
            SqlDialect::Sqlite,
            PageRequest::at(crate::model::pagination::PageSize::OneThousand, 1000),
        )
        .unwrap();

        assert_eq!(
            query.page_sql,
            "SELECT * FROM (SELECT * FROM (SELECT id FROM users) AS __lazydb_result WHERE id > 1) AS __lazydb_page ORDER BY id DESC LIMIT 1001 OFFSET 1000"
        );
        assert_eq!(
            query.count_sql,
            "SELECT COUNT(*) FROM (SELECT * FROM (SELECT id FROM users) AS __lazydb_result WHERE id > 1) AS __lazydb_count"
        );
    }

    #[test]
    fn uses_sql_server_offset_fetch_and_bracketed_aliases() {
        let query = build_derived_paginated_query(
            "SELECT id FROM users;",
            "id > 1",
            "id DESC",
            SqlDialect::SqlServer,
            PageRequest::at(crate::model::pagination::PageSize::Ten, 20),
        )
        .unwrap();

        assert_eq!(
            query.page_sql,
            "SELECT * FROM (SELECT * FROM (SELECT id FROM users) AS [__lazydb_result] WHERE id > 1) AS [__lazydb_page] ORDER BY id DESC OFFSET 20 ROWS FETCH NEXT 11 ROWS ONLY"
        );
        assert_eq!(
            query.count_sql,
            "SELECT COUNT(*) FROM (SELECT * FROM (SELECT id FROM users) AS [__lazydb_result] WHERE id > 1) AS [__lazydb_count]"
        );
    }

    #[test]
    fn oracle_first_page_uses_offset_fetch_and_oracle_aliases() {
        let query = build_paginated_query(
            "SELECT * FROM MFGSUPPORT.ACCESSORY_BINDING;",
            SqlDialect::Oracle,
            PageRequest::first(crate::model::pagination::PageSize::default()),
        )
        .unwrap();

        assert_eq!(
            query.page_sql,
            "SELECT * FROM (\nSELECT * FROM MFGSUPPORT.ACCESSORY_BINDING\n) lazydb_page OFFSET 0 ROWS FETCH NEXT 501 ROWS ONLY"
        );
        assert_eq!(
            query.count_sql,
            "SELECT COUNT(*) FROM (\nSELECT * FROM MFGSUPPORT.ACCESSORY_BINDING\n) lazydb_count"
        );
    }

    #[test]
    fn oracle_filtered_page_and_count_use_oracle_aliases() {
        let query = build_derived_paginated_query(
            "SELECT id FROM sample_data;",
            "id > 1",
            "id DESC",
            SqlDialect::Oracle,
            PageRequest::at(crate::model::pagination::PageSize::Ten, 20),
        )
        .unwrap();

        assert_eq!(
            query.page_sql,
            "SELECT * FROM (\nSELECT * FROM (\nSELECT id FROM sample_data\n) lazydb_result WHERE id > 1\n) lazydb_page ORDER BY id DESC OFFSET 20 ROWS FETCH NEXT 11 ROWS ONLY"
        );
        assert_eq!(
            query.count_sql,
            "SELECT COUNT(*) FROM (\nSELECT * FROM (\nSELECT id FROM sample_data\n) lazydb_result WHERE id > 1\n) lazydb_count"
        );
    }

    #[test]
    fn oracle_prepares_terminators_without_changing_quoted_semicolons() {
        let query = build_paginated_query(
            "SELECT ';' AS value FROM dual; -- tail",
            SqlDialect::Oracle,
            PageRequest::first(crate::model::pagination::PageSize::Ten),
        )
        .unwrap();

        assert!(query.page_sql.contains("SELECT ';' AS value FROM dual"));
        assert!(query.page_sql.contains("-- tail\n) lazydb_page"));
        assert!(!query.page_sql.contains("dual;"));
    }

    #[test]
    fn oracle_rejects_multiple_statements_before_wrapping() {
        let error = build_paginated_query(
            "SELECT 1 FROM dual; SELECT 2 FROM dual",
            SqlDialect::Oracle,
            PageRequest::first(crate::model::pagination::PageSize::Ten),
        )
        .unwrap_err();

        assert!(error.to_string().contains("one SQL statement"));
    }

    #[test]
    fn ignores_non_select_statements() {
        assert_eq!(
            bounded_query("UPDATE users SET id = 1", SqlDialect::Sqlite),
            None
        );
        assert_eq!(
            bounded_query("SELECT 1; SELECT 2", SqlDialect::Sqlite),
            None
        );
    }
}
