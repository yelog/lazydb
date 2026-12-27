//! The replayable subset is intentionally narrower than SqlRisk::ReadOnly.
//! Only a simple column projection from one ordinary table is supported. The
//! driver must additionally verify that table and the result column signature.
use sqlparser::{
    ast::{
        BinaryOperator, Expr, GroupByExpr, Ident, LimitClause, ObjectName, OrderByKind, Query,
        SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableFactor,
        UnaryOperator, Value,
    },
    parser::Parser,
};

use super::{
    SqlDialect, SqlRisk, classify_sql, derived_result::filtered_source, dialect::parser_dialect,
    quote_identifier, validate_relation_preview_options,
};
use crate::model::data_query::DataQueryOptions;

const UNSAFE: &str = "All rows requires a simple, replayable SELECT from one ordinary table";
const FILTER: &str = "The filter or order cannot safely be replayed. Export loaded rows instead";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReadQuery {
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) qualified: bool,
    pub(crate) console: bool,
    pub(crate) sql: String,
    pub(crate) summary: String,
}

impl ReadQuery {
    pub(crate) fn relation(
        schema: &str,
        table: &str,
        dialect: SqlDialect,
        options: &DataQueryOptions,
    ) -> Result<Self, String> {
        let source = format!(
            "SELECT * FROM {}.{}",
            quote_identifier(schema, dialect),
            quote_identifier(table, dialect)
        );
        Self::build(&source, None, dialect, options, false)
    }

    pub(crate) fn select(
        source: &str,
        default_schema: Option<&str>,
        dialect: SqlDialect,
        options: &DataQueryOptions,
    ) -> Result<Self, String> {
        Self::build(source, default_schema, dialect, options, true)
    }

    fn build(
        source: &str,
        default_schema: Option<&str>,
        dialect: SqlDialect,
        options: &DataQueryOptions,
        console: bool,
    ) -> Result<Self, String> {
        let mut query = simple_query(source, dialect)?;
        let table_name = table_name_mut(&mut query).ok_or(UNSAFE)?;
        let identifier = |ident: &Ident| {
            if dialect == SqlDialect::Postgres && ident.quote_style.is_none() {
                ident.value.to_ascii_lowercase()
            } else {
                ident.value.clone()
            }
        };
        let (schema, table, qualified) = match table_name.0.as_slice() {
            [name] => (
                default_schema.unwrap_or("public").to_owned(),
                identifier(name.as_ident().ok_or(UNSAFE)?),
                false,
            ),
            [schema, name] => (
                identifier(schema.as_ident().ok_or(UNSAFE)?),
                identifier(name.as_ident().ok_or(UNSAFE)?),
                true,
            ),
            _ => return Err(UNSAFE.into()),
        };
        if table.is_empty()
            || schema.is_empty()
            || match dialect {
                SqlDialect::Sqlite => {
                    schema != "main" || table.to_ascii_lowercase().starts_with("sqlite_")
                }
                SqlDialect::Postgres => {
                    schema.len() > 63
                        || table.len() > 63
                        || schema.starts_with("pg_")
                        || schema == "information_schema"
                }
                _ => true,
            }
        {
            return Err(UNSAFE.into());
        }
        // Pin resolution regardless of search_path. The original PostgreSQL
        // relation OID and SQLite namespace are checked separately.
        *table_name = ObjectName::from(vec![
            Ident::with_quote('"', &schema),
            Ident::with_quote('"', &table),
        ]);
        let opts = validate_relation_preview_options(
            options.where_clause.as_deref().unwrap_or_default(),
            options.order_by_clause.as_deref().unwrap_or_default(),
            dialect,
        )
        .map_err(|_| FILTER)?;
        let mut fragments = String::from("SELECT * FROM __source");
        if let Some(filter) = &opts.where_clause {
            fragments.push_str(" WHERE ");
            fragments.push_str(filter);
        }
        if let Some(order) = &opts.order_by_clause {
            fragments.push_str(" ORDER BY ");
            fragments.push_str(order);
        }
        let outer = simple_query(&fragments, dialect).map_err(|_| FILTER)?;
        let SetExpr::Select(select) = outer.body.as_ref() else {
            return Err(FILTER.into());
        };
        if outer.limit_clause.is_some()
            || select.selection.is_some() != opts.where_clause.is_some()
            || outer.order_by.is_some() != opts.order_by_clause.is_some()
        {
            return Err(FILTER.into());
        }
        let mut sql = query.to_string();
        // sqlparser's formatter can collapse consecutive quotes in an identifier
        // or a string literal. Never replay a changed source after pinning it.
        if !matches!(
            Parser::parse_sql(parser_dialect(dialect), &sql).as_deref(),
            Ok([Statement::Query(rendered)]) if rendered == &query
        ) {
            return Err(UNSAFE.into());
        }
        // The fragments passed both validation and the stricter replay allowlist
        // above. Use exactly the literals and identifiers seen by the grid.
        let predicate = opts.where_clause.as_deref();
        if console {
            // Preserve any explicit LIMIT/OFFSET inside the original query.
            // A derived filter applies AFTER that limit, even on page one.
            if opts != DataQueryOptions::default() {
                sql = filtered_source(&sql, dialect, predicate);
            }
            sql = format!("SELECT * FROM ({sql}) AS __lazydb_page");
        } else if let Some(filter) = predicate {
            sql.push_str(" WHERE ");
            sql.push_str(filter);
        }
        if let Some(order) = &opts.order_by_clause {
            sql.push_str(" ORDER BY ");
            sql.push_str(order);
        }
        let limit = query
            .limit_clause
            .as_ref()
            .map(|value| value.to_string().trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "No LIMIT".into());
        let order = if outer.order_by.is_some() {
            "grid order, ties may vary"
        } else if query.order_by.is_some() {
            "source order, ties may vary"
        } else {
            "order not guaranteed"
        };
        let summary = format!(
            "{}.{} · {limit} · {order}",
            quote_identifier(&schema, dialect),
            quote_identifier(&table, dialect)
        );
        Ok(Self {
            schema,
            table,
            qualified,
            console,
            sql,
            summary,
        })
    }
}

fn table_name_mut(query: &mut Query) -> Option<&mut ObjectName> {
    let SetExpr::Select(select) = query.body.as_mut() else {
        return None;
    };
    let [from] = select.from.as_mut_slice() else {
        return None;
    };
    let TableFactor::Table {
        name,
        alias,
        args: None,
        with_hints,
        version: None,
        with_ordinality: false,
        partitions,
        json_path: None,
        sample: None,
        index_hints,
    } = &mut from.relation
    else {
        return None;
    };
    (from.joins.is_empty()
        && with_hints.is_empty()
        && partitions.is_empty()
        && index_hints.is_empty()
        && alias
            .as_ref()
            .is_none_or(|a| a.columns.is_empty() && a.at.is_none()))
    .then_some(name)
}

fn simple_query(source: &str, dialect: SqlDialect) -> Result<Box<Query>, &'static str> {
    let risk = classify_sql(source, dialect);
    if risk.statement_count != 1 || risk.risks != [SqlRisk::ReadOnly] {
        return Err(UNSAFE);
    }
    let mut statements = Parser::parse_sql(parser_dialect(dialect), source).map_err(|_| UNSAFE)?;
    let Some(Statement::Query(mut query)) = statements.pop() else {
        return Err(UNSAFE);
    };
    if !statements.is_empty()
        || query.with.is_some()
        || !query.locks.is_empty()
        || query.fetch.is_some()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
        || table_name_mut(&mut query).is_none()
    {
        return Err(UNSAFE);
    }
    let SetExpr::Select(s) = query.body.as_ref() else {
        return Err(UNSAFE);
    };
    if !s.optimizer_hints.is_empty()
        || s.distinct.is_some()
        || s.select_modifiers.is_some()
        || s.top.is_some()
        || s.exclude.is_some()
        || s.into.is_some()
        || !s.lateral_views.is_empty()
        || s.prewhere.is_some()
        || !s.connect_by.is_empty()
        || !matches!(&s.group_by, GroupByExpr::Expressions(exprs, mods) if exprs.is_empty() && mods.is_empty())
        || !s.cluster_by.is_empty()
        || !s.distribute_by.is_empty()
        || !s.sort_by.is_empty()
        || s.having.is_some()
        || !s.named_window.is_empty()
        || s.qualify.is_some()
        || s.value_table_mode.is_some()
        || s.projection.is_empty()
        || !s.projection.iter().all(column_projection)
        || s.selection.as_ref().is_some_and(|expr| !allowed(expr, 0))
    {
        return Err(UNSAFE);
    }
    if let Some(order) = &query.order_by {
        let OrderByKind::Expressions(items) = &order.kind else {
            return Err(UNSAFE);
        };
        if order.interpolate.is_some()
            || !items
                .iter()
                .all(|item| item.with_fill.is_none() && (column(&item.expr) || integer(&item.expr)))
        {
            return Err(UNSAFE);
        }
    }
    if let Some(limit) = &query.limit_clause {
        let ok = match limit {
            LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            } => {
                limit_by.is_empty()
                    && limit.as_ref().is_none_or(integer)
                    && offset.as_ref().is_none_or(|v| integer(&v.value))
            }
            LimitClause::OffsetCommaLimit { offset, limit } => integer(offset) && integer(limit),
        };
        if !ok {
            return Err(UNSAFE);
        }
    }
    Ok(query)
}

fn column_projection(item: &SelectItem) -> bool {
    match item {
        SelectItem::Wildcard(opts)
        | SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(_), opts) => {
            *opts == Default::default()
        }
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => column(expr),
        _ => false,
    }
}

fn column(expr: &Expr) -> bool {
    match expr {
        Expr::CompoundIdentifier(_) => true,
        Expr::Identifier(ident) => {
            ident.quote_style.is_some()
                || !matches!(
                    ident.value.to_ascii_uppercase().as_str(),
                    "CURRENT_USER"
                        | "SESSION_USER"
                        | "SYSTEM_USER"
                        | "USER"
                        | "CURRENT_ROLE"
                        | "CURRENT_SCHEMA"
                        | "CURRENT_CATALOG"
                        | "CURRENT_TIME"
                        | "CURRENT_DATE"
                        | "CURRENT_TIMESTAMP"
                        | "LOCALTIMESTAMP"
                        | "LOCALTIME"
                )
        }
        _ => false,
    }
}

fn integer(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(v) if matches!(&v.value, Value::Number(n,false) if n.parse::<u64>().is_ok()))
}

// A closed expression set: no calls, variables, casts, placeholders, nested
// queries, locking clauses, custom operators, or new unreviewed syntax.
fn allowed(expr: &Expr, depth: u8) -> bool {
    if depth >= 64 {
        return false;
    }
    let check = |item: &Expr| allowed(item, depth + 1);
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => column(expr),
        Expr::Value(v) => matches!(
            &v.value,
            Value::Number(_, false)
                | Value::SingleQuotedString(_)
                | Value::Boolean(_)
                | Value::Null
        ),
        Expr::Nested(e)
        | Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e)
        | Expr::UnaryOp {
            op: UnaryOperator::Plus | UnaryOperator::Minus | UnaryOperator::Not,
            expr: e,
        } => check(e),
        Expr::BinaryOp { left, op, right } => {
            matches!(
                op,
                BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
            ) && check(left)
                && check(right)
        }
        Expr::InList { expr, list, .. } => check(expr) && list.iter().all(check),
        Expr::Between {
            expr, low, high, ..
        } => check(expr) && check(low) && check(high),
        _ => false,
    }
}
