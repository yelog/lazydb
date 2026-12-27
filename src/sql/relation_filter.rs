use sqlparser::ast::{Expr, Ident, OrderByExpr, OrderByKind, Query, SetExpr, Statement};

use super::{SqlDialect, dialect::parse_sql, quote_identifier};
use crate::db::value::CellValue;
use crate::model::relation::RelationPreviewOptions;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RelationFilterError(pub String);

impl std::fmt::Display for RelationFilterError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RelationFilterError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RelationColumnSort {
    pub direction: SortDirection,
    pub priority: usize,
}

pub fn relation_column_sort_projection(
    order_by_clause: &str,
    columns: &[impl AsRef<str>],
    dialect: SqlDialect,
) -> Result<Vec<Option<RelationColumnSort>>, RelationFilterError> {
    let options = validate_relation_preview_options("", order_by_clause, dialect)?;
    let Some(clause) = options.order_by_clause else {
        return Ok(vec![None; columns.len()]);
    };
    let order_by = parse_order_by_items(Some(&clause), dialect)?;

    let mut projected = vec![None; columns.len()];
    for (priority, item) in order_by.iter().enumerate() {
        if let Some(column) = direct_column(item, columns, dialect) {
            projected[column].get_or_insert(RelationColumnSort {
                direction: direction(item),
                priority,
            });
        }
    }
    Ok(projected)
}

pub fn cycle_relation_column_sort(
    order_by_clause: &str,
    columns: &[impl AsRef<str>],
    column: usize,
    dialect: SqlDialect,
) -> Result<String, RelationFilterError> {
    let options = validate_relation_preview_options("", order_by_clause, dialect)?;
    let mut items = parse_order_by_items(options.order_by_clause.as_deref(), dialect)?;
    let target = columns
        .get(column)
        .ok_or_else(|| RelationFilterError("column index is out of range".into()))?;
    if items.is_empty() {
        items.push(order_by_column(target.as_ref(), dialect));
        items.last_mut().expect("just pushed").options.asc = Some(false);
        return Ok(format_order_by(&items, dialect));
    }

    let matches: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            (direct_column(item, columns, dialect) == Some(column)).then_some(index)
        })
        .collect();
    let next = match matches.first().copied() {
        None => SortDirection::Desc,
        Some(index) if items[index].options.asc == Some(false) => SortDirection::Asc,
        Some(_) => {
            for index in matches.into_iter().rev() {
                items.remove(index);
            }
            return Ok(format_order_by(&items, dialect));
        }
    };

    if let Some(index) = matches.first().copied() {
        items[index].options.asc = Some(next == SortDirection::Asc);
    } else {
        items.push(order_by_column(target.as_ref(), dialect));
        items.last_mut().expect("just pushed").options.asc = Some(next == SortDirection::Asc);
    }
    Ok(format_order_by(&items, dialect))
}

fn order_by_column(name: &str, dialect: SqlDialect) -> OrderByExpr {
    let quote = if dialect == SqlDialect::SqlServer {
        '['
    } else if matches!(
        dialect,
        SqlDialect::MySql | SqlDialect::MariaDb | SqlDialect::BigQuery | SqlDialect::ClickHouse
    ) {
        '`'
    } else {
        '"'
    };
    OrderByExpr::from(Ident::with_quote(quote, name))
}

fn parse_order_by_items(
    order_by_clause: Option<&str>,
    dialect: SqlDialect,
) -> Result<Vec<OrderByExpr>, RelationFilterError> {
    let statements = parse_preview_query(None, order_by_clause, dialect)?;
    let Some(Statement::Query(query)) = statements.first() else {
        return Err(RelationFilterError("invalid preview query shape".into()));
    };
    match query.order_by.as_ref().map(|order| &order.kind) {
        Some(OrderByKind::Expressions(items)) => Ok(items.clone()),
        Some(OrderByKind::All(_)) | None => Ok(Vec::new()),
    }
}

fn contains_clause_separator(fragment: &str, dialect: SqlDialect) -> bool {
    use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

    if ![";", "--", "/*", "*/", "#"]
        .into_iter()
        .any(|marker| fragment.contains(marker))
    {
        return false;
    }
    // Keep delimiters in quoted data intact. Mask MySQL's executable comment
    // prefix so the tokenizer reports it as a comment instead of expanding it.
    let masked;
    let fragment =
        if matches!(dialect, SqlDialect::MySql | SqlDialect::MariaDb) && fragment.contains("/*!") {
            masked = fragment.replace("/*!", "/*_");
            &masked
        } else {
            fragment
        };
    let tokens = if dialect == SqlDialect::BigQuery {
        super::bigquery::tokenize(fragment)
    } else {
        Tokenizer::new(super::dialect::parser_dialect(dialect), fragment).tokenize_with_location()
    };
    let Ok(tokens) = tokens else {
        return true;
    };
    tokens.iter().any(|token| {
        matches!(
            token.token,
            Token::SemiColon
                | Token::Whitespace(
                    Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_)
                )
        )
    })
}

pub fn validate_relation_preview_options(
    where_clause: &str,
    order_by_clause: &str,
    dialect: SqlDialect,
) -> Result<RelationPreviewOptions, RelationFilterError> {
    let where_clause = normalize(where_clause);
    let order_by_clause = normalize(order_by_clause);
    for fragment in [&where_clause, &order_by_clause].into_iter().flatten() {
        if contains_clause_separator(fragment, dialect) {
            return Err(RelationFilterError(
                "comments and multiple statements are not allowed".into(),
            ));
        }
    }
    let statements =
        parse_preview_query(where_clause.as_deref(), order_by_clause.as_deref(), dialect)?;
    let valid_shape = matches!(
        statements.first(),
        Some(Statement::Query(query))
            if matches!(query.as_ref(), Query { body, order_by, limit_clause, fetch, locks, .. }
                if matches!(body.as_ref(), SetExpr::Select(_))
                    && order_by.as_ref().is_none_or(|order| !matches!(order.kind, sqlparser::ast::OrderByKind::All(_)))
                    && order_by.is_some() == order_by_clause.is_some()
                    && query_select_has_where(body, where_clause.is_some())
                    && limit_clause.is_none()
                    && fetch.is_none()
                    && locks.is_empty())
    );
    if statements.len() != 1 || !valid_shape {
        return Err(RelationFilterError("invalid preview query shape".into()));
    }
    Ok(RelationPreviewOptions {
        where_clause,
        order_by_clause,
    })
}

/// Builds a relation preview predicate from typed cell values.
///
/// `None` means that at least one value is `NULL`, so the values do not
/// identify a referenced row. Callers should leave the current relation
/// unchanged in that case.
pub fn relation_filter_for_values(
    columns: &[String],
    values: &[CellValue],
    dialect: SqlDialect,
) -> Result<Option<String>, RelationFilterError> {
    if columns.is_empty() || columns.len() != values.len() {
        return Err(RelationFilterError(
            "foreign key columns and values must have the same non-zero length".into(),
        ));
    }
    if values.iter().any(|value| matches!(value, CellValue::Null)) {
        return Ok(None);
    }

    let predicates = columns
        .iter()
        .zip(values)
        .map(|(column, value)| {
            Ok(format!(
                "{} = {}",
                quote_identifier(column, dialect),
                relation_literal(value, dialect)?
            ))
        })
        .collect::<Result<Vec<_>, RelationFilterError>>()?;
    Ok(Some(predicates.join(" AND ")))
}

fn relation_literal(value: &CellValue, dialect: SqlDialect) -> Result<String, RelationFilterError> {
    match value {
        CellValue::Null => Err(RelationFilterError(
            "NULL foreign key values do not identify a referenced row".into(),
        )),
        CellValue::Boolean(value) => {
            if dialect == SqlDialect::SqlServer {
                Ok(if *value { "1" } else { "0" }.into())
            } else {
                Ok(value.to_string().to_ascii_uppercase())
            }
        }
        CellValue::Integer(value) => Ok(value.to_string()),
        CellValue::Unsigned(value) => Ok(value.to_string()),
        CellValue::Float(value) if value.is_finite() => Ok(value.to_string()),
        CellValue::Float(_) => Err(RelationFilterError(
            "non-finite floating-point values cannot be used in a foreign key filter".into(),
        )),
        CellValue::Text(value) => Ok(quote_string_literal(value)),
        CellValue::Date(value) => Ok(quote_string_literal(&value.format("%Y-%m-%d").to_string())),
        CellValue::Time(value) => Ok(quote_string_literal(&value.to_string())),
        CellValue::DateTime(value) => Ok(quote_string_literal(&value.to_string())),
        CellValue::Timestamp(value) => Ok(quote_string_literal(&value.to_rfc3339())),
        CellValue::Bytes(_) | CellValue::MySqlGeometry { .. } => Err(RelationFilterError(
            "binary foreign key values cannot be used in a relation filter".into(),
        )),
        CellValue::Unsupported { type_name, .. } => Err(RelationFilterError(format!(
            "foreign key values of type {type_name} cannot be used in a relation filter"
        ))),
    }
}

fn quote_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn parse_preview_query(
    where_clause: Option<&str>,
    order_by_clause: Option<&str>,
    dialect: SqlDialect,
) -> Result<Vec<Statement>, RelationFilterError> {
    let mut query = "SELECT * FROM __lazydb_relation".to_owned();
    if let Some(clause) = where_clause {
        query.push_str(" WHERE ");
        query.push_str(clause);
    }
    if let Some(clause) = order_by_clause {
        query.push_str(" ORDER BY ");
        query.push_str(clause);
    }
    parse_sql(dialect, &query)
        .map_err(|error| RelationFilterError(format!("invalid preview clause: {error}")))
}

fn direct_column(
    item: &OrderByExpr,
    columns: &[impl AsRef<str>],
    dialect: SqlDialect,
) -> Option<usize> {
    let name = match &item.expr {
        Expr::Identifier(identifier) => identifier,
        _ => return None,
    };
    columns.iter().position(|column| {
        if name.quote_style.is_some() {
            name.value == column.as_ref()
        } else {
            name.value.eq_ignore_ascii_case(column.as_ref())
                || quote_identifier(column.as_ref(), dialect) == name.to_string()
        }
    })
}

fn direction(item: &OrderByExpr) -> SortDirection {
    match item.options.asc {
        Some(true) | None => SortDirection::Asc,
        Some(false) => SortDirection::Desc,
    }
}

fn format_order_by(items: &[OrderByExpr], dialect: SqlDialect) -> String {
    items
        .iter()
        .map(|item| {
            if let Expr::Identifier(name) = &item.expr
                && (name.quote_style.is_some() || dialect == SqlDialect::BigQuery)
            {
                // Identifiers are unescaped when parsed. Quote them exactly
                // once on every cycle, including SQL Server's closing bracket.
                let mut item = item.clone();
                item.expr = Expr::Identifier(Ident::new(quote_identifier(&name.value, dialect)));
                item.to_string()
            } else {
                item.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn query_select_has_where(body: &SetExpr, expected: bool) -> bool {
    body.as_select()
        .is_some_and(|select| select.selection.is_some() == expected)
}

fn normalize(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_common_filter_and_order_fragments() {
        let options = validate_relation_preview_options(
            "id > 10 and name like 'John%'",
            "name desc, id asc",
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(
            options.where_clause.as_deref(),
            Some("id > 10 and name like 'John%'")
        );
        assert_eq!(
            options.order_by_clause.as_deref(),
            Some("name desc, id asc")
        );
    }

    #[test]
    fn rejects_multiple_statements_and_query_controls() {
        for (where_clause, order_by) in [
            ("id > 1; delete from users", ""),
            ("id > 1", "name desc limit 1"),
            ("id > 1", "name desc --"),
        ] {
            assert!(
                validate_relation_preview_options(where_clause, order_by, SqlDialect::Sqlite)
                    .is_err()
            );
        }
    }

    #[test]
    fn whitespace_only_clauses_are_absent() {
        assert_eq!(
            validate_relation_preview_options(" ", "\t", SqlDialect::Generic).unwrap(),
            RelationPreviewOptions::default()
        );
    }

    #[test]
    fn header_sort_projection_maps_direction_and_priority() {
        let projection = relation_column_sort_projection(
            "id DESC, name, created_at ASC",
            &["id", "name", "created_at", "other"],
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(
            projection,
            vec![
                Some(RelationColumnSort {
                    direction: SortDirection::Desc,
                    priority: 0,
                }),
                Some(RelationColumnSort {
                    direction: SortDirection::Asc,
                    priority: 1,
                }),
                Some(RelationColumnSort {
                    direction: SortDirection::Asc,
                    priority: 2,
                }),
                None,
            ]
        );
    }

    #[test]
    fn header_sort_projection_ignores_complex_terms_and_supports_quoted_names() {
        let projection = relation_column_sort_projection(
            "COALESCE(name, username) DESC, \"display, name\" ASC",
            &["name", "username", "display, name"],
            SqlDialect::Postgres,
        )
        .unwrap();
        assert_eq!(projection[0], None);
        assert_eq!(projection[1], None);
        assert_eq!(
            projection[2],
            Some(RelationColumnSort {
                direction: SortDirection::Asc,
                priority: 1,
            })
        );
    }

    #[test]
    fn header_sort_cycle_is_desc_asc_none_and_appends() {
        let columns = ["id", "name"];
        assert_eq!(
            cycle_relation_column_sort("", &columns, 0, SqlDialect::Postgres).unwrap(),
            "\"id\" DESC"
        );
        assert_eq!(
            cycle_relation_column_sort("id DESC", &columns, 0, SqlDialect::Postgres).unwrap(),
            "id ASC"
        );
        assert_eq!(
            cycle_relation_column_sort("id ASC", &columns, 0, SqlDialect::Postgres).unwrap(),
            ""
        );
        assert_eq!(
            cycle_relation_column_sort("id DESC", &columns, 1, SqlDialect::Postgres).unwrap(),
            "id DESC, \"name\" DESC"
        );
    }

    #[test]
    fn header_sort_cycle_preserves_other_order_modifiers() {
        assert_eq!(
            cycle_relation_column_sort(
                "created_at DESC NULLS LAST, id ASC",
                &["created_at", "id"],
                0,
                SqlDialect::Postgres,
            )
            .unwrap(),
            "created_at ASC NULLS LAST, id ASC"
        );
    }

    #[test]
    fn header_sort_cycle_quotes_special_names_for_each_dialect() {
        assert_eq!(
            cycle_relation_column_sort("", &["order"], 0, SqlDialect::MySql).unwrap(),
            "`order` DESC"
        );
        assert_eq!(
            cycle_relation_column_sort("", &["customer]id"], 0, SqlDialect::SqlServer).unwrap(),
            "[customer]]id] DESC"
        );
    }

    #[test]
    fn sort_cycles_preserve_embedded_delimiters_and_priority() {
        for (dialect, name, quoted) in [
            (SqlDialect::SqlServer, "a]b", "[a]]b]"),
            (SqlDialect::Postgres, "a\"\"b", "\"a\"\"\"\"b\""),
            (SqlDialect::MariaDb, "a``b", "`a````b`"),
            (SqlDialect::Sqlite, "a;b", "\"a;b\""),
        ] {
            let columns = ["id", name];
            let mut order = "id ASC".to_owned();
            for direction in ["DESC", "ASC"] {
                order = cycle_relation_column_sort(&order, &columns, 1, dialect).unwrap();
                assert_eq!(order, format!("id ASC, {quoted} {direction}"));
                let projection =
                    relation_column_sort_projection(&order, &columns, dialect).unwrap();
                assert_eq!(projection[1].unwrap().priority, 1);
            }
            assert_eq!(
                cycle_relation_column_sort(&order, &columns, 1, dialect).unwrap(),
                "id ASC"
            );
        }
    }

    #[test]
    fn foreign_key_filter_quotes_a_single_typed_value() {
        assert_eq!(
            relation_filter_for_values(
                &["parent_id".into()],
                &[CellValue::Integer(42)],
                SqlDialect::Sqlite,
            )
            .unwrap(),
            Some("\"parent_id\" = 42".into())
        );
    }

    #[test]
    fn foreign_key_filter_builds_all_parts_of_a_composite_key() {
        assert_eq!(
            relation_filter_for_values(
                &["tenant_id".into(), "code".into()],
                &[CellValue::Integer(7), CellValue::Text("a'b".into())],
                SqlDialect::Sqlite,
            )
            .unwrap(),
            Some("\"tenant_id\" = 7 AND \"code\" = 'a''b'".into())
        );
    }

    #[test]
    fn foreign_key_filter_declines_null_and_unsupported_values() {
        assert_eq!(
            relation_filter_for_values(
                &["parent_id".into()],
                &[CellValue::Null],
                SqlDialect::Sqlite,
            )
            .unwrap(),
            None
        );
        assert!(
            relation_filter_for_values(
                &["parent_id".into()],
                &[CellValue::Bytes(vec![1, 2])],
                SqlDialect::Sqlite,
            )
            .is_err()
        );
    }
}
