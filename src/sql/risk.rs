use std::ops::ControlFlow;

use sqlparser::ast::{
    AlterTableOperation, BinaryOperator, Expr, FromTable, Ident, ObjectName, ObjectType, Query,
    Select, Spanned, Statement, TableFactor, UnaryOperator, Use, Value, Visit, Visitor,
};

use super::{SqlDialect, TextRange, dialect::parse_sql, scan_statements, split_sql_server_batches};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SqlRisk {
    ReadOnly,
    Dml,
    Ddl,
    TransactionControl,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SqlRiskAggregate {
    Empty,
    Single(SqlRisk),
    MultiStatement,
}

/// Explanations stay separate from SqlRisk so a locking read and an unbounded
/// update can retain the same conservative policy classification.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RiskLevel {
    ReadOnly,
    LockingRead,
    Review,
    Unknown,
    Destructive,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RiskReason {
    pub message: &'static str,
    pub object: Option<String>,
    pub level: RiskLevel,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatementRisk {
    pub number: usize,
    /// Byte offsets relative to the submitted SQL, including any leading comments.
    pub range: TextRange,
    pub risk: SqlRisk,
    pub reasons: Vec<RiskReason>,
    pub objects: Vec<String>,
    pub databases: Vec<String>,
    pub may_affect_all_rows: bool,
}

impl StatementRisk {
    fn new(number: usize, range: TextRange) -> Self {
        Self {
            number,
            range,
            risk: SqlRisk::ReadOnly,
            reasons: Vec::new(),
            objects: Vec::new(),
            databases: Vec::new(),
            may_affect_all_rows: false,
        }
    }

    fn reason(&mut self, message: &'static str, object: Option<&ObjectName>, level: RiskLevel) {
        self.reasons.push(RiskReason {
            message,
            object: object.map(ToString::to_string),
            level,
        });
    }

    fn finish(mut self) -> Self {
        if self.risk == SqlRisk::Unknown {
            self.reason(
                "Impact unknown. Object list may be incomplete",
                None,
                RiskLevel::Unknown,
            );
        } else if self.reasons.is_empty() {
            let (message, level) = match self.risk {
                SqlRisk::ReadOnly => ("Read-only", RiskLevel::ReadOnly),
                SqlRisk::Dml => ("Changes data. Rows unknown", RiskLevel::Review),
                SqlRisk::Ddl => ("Changes schema", RiskLevel::Review),
                SqlRisk::TransactionControl => ("Transaction control", RiskLevel::Review),
                SqlRisk::Unknown => unreachable!(),
            };
            self.reason(message, None, level);
        }
        self
    }

    pub fn high_risk(&self) -> bool {
        self.main_reason().level >= RiskLevel::Unknown
    }

    pub fn main_reason(&self) -> &RiskReason {
        self.reasons
            .iter()
            .rev()
            .max_by_key(|reason| reason.level)
            .expect("analyzed statements always have a reason")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqlRiskAnalysis {
    pub statement_count: usize,
    pub risks: Vec<SqlRisk>,
    pub aggregate: SqlRiskAggregate,
    pub statements: Vec<StatementRisk>,
}

pub(crate) fn highest_risk(statements: &[StatementRisk]) -> Option<&StatementRisk> {
    statements
        .iter()
        .rev()
        .max_by_key(|statement| statement.main_reason().level)
}

/// MySQL executable comments can contain SQL invisible in the parsed AST.
/// Check the lexer's tokens, so comment markers inside strings stay inert.
fn executable_comment(source: &str, dialect: SqlDialect) -> bool {
    use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};
    if !matches!(dialect, SqlDialect::MySql | SqlDialect::MariaDb)
        || !(source.contains("/*!") || source.contains("/*M!"))
    {
        return false;
    }
    // sqlparser expands /*!...*/ regardless of its server version guard.
    // Preserve locations but disable expansion during this lexical check.
    let masked = source.replace("/*!", "/*_");
    let lines = super::LineIndex::new(source);
    let Ok(tokens) =
        Tokenizer::new(super::dialect::parser_dialect(dialect), &masked).tokenize_with_location()
    else {
        return true;
    };
    tokens.iter().any(|token| {
        if !matches!(
            token.token,
            Token::Whitespace(Whitespace::MultiLineComment(_))
        ) {
            return false;
        }
        let start = token.span.start;
        let comment = &source[lines.offset(source, start.line, start.column)..];
        comment.starts_with("/*!")
            || (dialect == SqlDialect::MariaDb && comment.starts_with("/*M!"))
    })
}

pub fn classify_sql(sql: &str, dialect: SqlDialect) -> SqlRiskAnalysis {
    let batches = if dialect == SqlDialect::SqlServer {
        split_sql_server_batches(sql)
    } else {
        Ok(vec![sql])
    };
    let mut statements = Vec::new();
    if let Ok(batches) = batches {
        for batch in batches {
            // The batch splitter returns trimmed subslices, including after GO.
            let offset = batch.as_ptr().addr() - sql.as_ptr().addr();
            let ranges = scan_statements(batch, dialect);
            if (dialect == SqlDialect::Oracle
                && ranges.is_empty()
                && super::oracle::scan_statement_boundaries(batch).is_err())
                || (matches!(dialect, SqlDialect::MySql | SqlDialect::MariaDb)
                    && batch.contains('\\')
                    && [(true, false), (false, true), (true, true)].iter().any(
                        |&(ansi, no_escape)| {
                            super::scan_mysql_statements(batch, ansi, no_escape) != ranges
                        },
                    ))
            {
                // A different session SQL mode may change what the driver sends.
                analyze(&mut statements, None, dialect, TextRange::new(0, sql.len()));
                continue;
            }
            let mut batch_parse_failed = false;
            if dialect == SqlDialect::ClickHouse {
                // Settings and asynchronous mutations must fail closed even if
                // the lexer and parser disagree about statement boundaries.
                match parse_sql(dialect, batch) {
                    Ok(parsed) if parsed.len() == ranges.len() => {
                        for (statement, range) in parsed.iter().zip(ranges) {
                            analyze(&mut statements, Some(statement), dialect, range);
                        }
                        continue;
                    }
                    _ => batch_parse_failed = true,
                }
            }
            let start = statements.len();
            for range in ranges {
                let source = &batch[range.start..range.end];
                let range = TextRange::new(
                    offset + range.start,
                    offset + range.end
                        - usize::from(dialect == SqlDialect::Oracle && source.ends_with(';')),
                );
                if executable_comment(source, dialect) {
                    analyze(&mut statements, None, dialect, range);
                    continue;
                }
                match parse_sql(dialect, source) {
                    Ok(parsed) if !parsed.is_empty() => {
                        let lines = (parsed.len() > 1).then(|| super::LineIndex::new(source));
                        for statement in &parsed {
                            let location = lines.as_ref().and_then(|lines| {
                                let span = statement.span();
                                let local = lines.range(source, span.start, span.end);
                                (!local.is_empty()).then(|| {
                                    TextRange::new(
                                        range.start + local.start,
                                        range.start + local.end,
                                    )
                                })
                            });
                            analyze(
                                &mut statements,
                                Some(statement),
                                dialect,
                                location.unwrap_or(range),
                            );
                        }
                    }
                    _ => analyze(&mut statements, None, dialect, range),
                }
            }
            if batch_parse_failed
                && !statements[start..]
                    .iter()
                    .any(|detail| detail.risk == SqlRisk::Unknown)
            {
                statements.truncate(start);
                analyze(&mut statements, None, dialect, TextRange::new(0, sql.len()));
            }
        }
    } else {
        analyze(&mut statements, None, dialect, TextRange::new(0, sql.len()));
    }
    let risks: Vec<_> = statements.iter().map(|statement| statement.risk).collect();
    let statement_count = risks.len();
    let aggregate = match risks.as_slice() {
        [] => SqlRiskAggregate::Empty,
        [risk] => SqlRiskAggregate::Single(*risk),
        _ => SqlRiskAggregate::MultiStatement,
    };
    SqlRiskAnalysis {
        statement_count,
        risks,
        aggregate,
        statements,
    }
}

fn analyze(
    statements: &mut Vec<StatementRisk>,
    statement: Option<&Statement>,
    dialect: SqlDialect,
    range: TextRange,
) {
    let mut visitor = RiskVisitor {
        dialect,
        detail: StatementRisk::new(statements.len() + 1, range),
    };
    if let Some(statement) = statement {
        let _ = statement.visit(&mut visitor);
    } else {
        visitor.include(SqlRisk::Unknown);
    }
    statements.push(visitor.detail.finish());
}

fn classify_statement_for_dialect(statement: &Statement, dialect: SqlDialect) -> SqlRisk {
    if dialect == SqlDialect::ClickHouse
        && matches!(
            statement,
            Statement::Update(_)
                | Statement::Delete(_)
                | Statement::AlterTable(_)
                | Statement::Set(_)
                | Statement::Kill { .. }
                | Statement::OptimizeTable { .. }
                | Statement::Truncate(_)
                | Statement::CreateUser(_)
                | Statement::AlterUser(_)
                | Statement::CreateRole(_)
        )
    {
        return SqlRisk::Unknown;
    }
    if dialect == SqlDialect::BigQuery {
        // GoogleSQL execution is stateless and single-statement. Do not inherit
        // generic classifications for scripts, session controls or dynamic SQL.
        return match statement {
            Statement::Query(_) => SqlRisk::ReadOnly,
            Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_) => SqlRisk::Dml,
            Statement::CreateTable(_)
            | Statement::CreateView(_)
            | Statement::CreateSchema { .. }
            | Statement::CreateFunction(_)
            | Statement::AlterTable(_)
            | Statement::AlterSchema(_)
            | Statement::AlterView { .. }
            | Statement::Drop { .. }
            | Statement::DropFunction(_)
            | Statement::Truncate(_) => SqlRisk::Ddl,
            Statement::StartTransaction { .. }
            | Statement::Commit { .. }
            | Statement::Rollback { .. } => SqlRisk::TransactionControl,
            _ => SqlRisk::Unknown,
        };
    }
    classify_statement(statement)
}

fn classify_statement(statement: &Statement) -> SqlRisk {
    match statement {
        // Queries and nested statements are classified by RiskVisitor.
        Statement::Query(_) => SqlRisk::ReadOnly,
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_) => SqlRisk::Dml,
        Statement::Call(_) | Statement::Execute { .. } | Statement::Prepare { .. } => {
            SqlRisk::Unknown
        }
        Statement::Explain { .. } => SqlRisk::ReadOnly,
        Statement::ExplainTable { .. } => SqlRisk::ReadOnly,
        Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. } => SqlRisk::TransactionControl,
        Statement::CreateView(_)
        | Statement::CreateTable(_)
        | Statement::CreateVirtualTable { .. }
        | Statement::CreateIndex(_)
        | Statement::CreateRole(_)
        | Statement::CreateSecret { .. }
        | Statement::CreateServer(_)
        | Statement::CreatePolicy(_)
        | Statement::CreateConnector(_)
        | Statement::CreateOperator(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateOperatorClass(_)
        | Statement::AlterTable(_)
        | Statement::AlterSchema(_)
        | Statement::AlterIndex { .. }
        | Statement::AlterView { .. }
        | Statement::AlterFunction(_)
        | Statement::AlterType(_)
        | Statement::AlterCollation(_)
        | Statement::AlterOperator(_)
        | Statement::AlterOperatorFamily(_)
        | Statement::AlterOperatorClass(_)
        | Statement::AlterRole { .. }
        | Statement::AlterPolicy(_)
        | Statement::AlterConnector { .. }
        | Statement::AlterSession { .. }
        | Statement::Drop { .. }
        | Statement::DropFunction(_)
        | Statement::DropDomain(_)
        | Statement::DropProcedure { .. }
        | Statement::DropSecret { .. }
        | Statement::DropPolicy(_)
        | Statement::DropConnector { .. }
        | Statement::CreateExtension(_)
        | Statement::CreateCollation(_)
        | Statement::DropExtension(_)
        | Statement::DropOperator(_)
        | Statement::DropOperatorFamily(_)
        | Statement::DropOperatorClass(_)
        | Statement::CreateSchema { .. }
        | Statement::CreateDatabase { .. }
        | Statement::CreateFunction(_)
        | Statement::CreateTrigger(_)
        | Statement::DropTrigger(_)
        | Statement::CreateProcedure { .. }
        | Statement::CreateMacro { .. }
        | Statement::CreateStage { .. }
        | Statement::CreateSequence { .. }
        | Statement::CreateDomain(_)
        | Statement::CreateType { .. }
        | Statement::CreateUser(_)
        | Statement::AlterUser(_) => SqlRisk::Ddl,
        Statement::Truncate(_) => SqlRisk::Ddl,
        _ => SqlRisk::Unknown,
    }
}

struct RiskVisitor {
    dialect: SqlDialect,
    detail: StatementRisk,
}

impl RiskVisitor {
    fn include(&mut self, risk: SqlRisk) {
        self.detail.risk = self.detail.risk.max(risk);
    }

    fn function(&mut self, name: &ObjectName) {
        let Some(name) = name.0.last().and_then(|part| part.as_ident()) else {
            return;
        };
        if matches!(
            self.dialect,
            SqlDialect::Postgres
                | SqlDialect::MySql
                | SqlDialect::MariaDb
                | SqlDialect::DuckDb
                | SqlDialect::Generic
        ) && (self.function_name_is(name, "nextval") || self.function_name_is(name, "setval"))
        {
            self.detail
                .reason("Sequence may change", None, RiskLevel::Review);
            self.include(if self.dialect == SqlDialect::DuckDb {
                SqlRisk::Unknown
            } else {
                SqlRisk::Dml
            });
        }
        if self.dialect == SqlDialect::Snowflake {
            let name = name.value.to_ascii_uppercase();
            // SYSTEM$ includes administrative and state-changing APIs.
            // Keep the entire family behind explicit approval.
            if name.starts_with("SYSTEM$") || matches!(name.as_str(), "NEXTVAL" | "GETNEXTVAL") {
                self.include(SqlRisk::Unknown);
            }
        }
        if self.dialect == SqlDialect::DuckDb {
            let name = name.value.to_ascii_lowercase();
            if name.starts_with("read_csv")
                || name.starts_with("read_parquet")
                || name.starts_with("read_json")
                || name == "glob"
            {
                self.include(SqlRisk::Unknown);
            }
        }
    }

    fn function_name_is(&self, name: &Ident, expected: &str) -> bool {
        if self.dialect == SqlDialect::Postgres && name.quote_style.is_some() {
            name.value == expected
        } else {
            name.value.eq_ignore_ascii_case(expected)
        }
    }
}

fn unnest(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

/// Only prove tautologies from literals. In particular, a = a is nullable.
fn always_true(expr: &Expr, dialect: SqlDialect) -> bool {
    match unnest(expr) {
        Expr::Value(value) => match &value.value {
            Value::Boolean(true) => true,
            Value::Number(number, _) => {
                matches!(
                    dialect,
                    SqlDialect::MySql
                        | SqlDialect::MariaDb
                        | SqlDialect::Sqlite
                        | SqlDialect::DuckDb
                        | SqlDialect::ClickHouse
                        | SqlDialect::Snowflake
                ) && number
                    .parse::<f64>()
                    .is_ok_and(|n| n.is_finite() && n != 0.0)
            }
            _ => false,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Plus | UnaryOperator::Minus,
            expr,
        } if matches!(unnest(expr), Expr::Value(v) if matches!(v.value, Value::Number(..))) => {
            always_true(expr, dialect)
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            matches!((unnest(left), unnest(right)),
                (Expr::Value(a), Expr::Value(b)) if a.value == b.value
                    && matches!(a.value, Value::Number(..) | Value::Boolean(_) | Value::SingleQuotedString(_)))
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => always_true(left, dialect) || always_true(right, dialect),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => always_true(left, dialect) && always_true(right, dialect),
        _ => false,
    }
}

fn table_name(table: &TableFactor) -> Option<&ObjectName> {
    match table {
        TableFactor::Table { name, .. } => Some(name),
        _ => None,
    }
}

impl RiskVisitor {
    fn object(&mut self, name: &ObjectName, database: bool) {
        let label = name.to_string();
        if !self.detail.objects.contains(&label) {
            self.detail.objects.push(label);
        }
        let parts = &name.0;
        let qualifier = match self.dialect {
            SqlDialect::MySql
            | SqlDialect::MariaDb
            | SqlDialect::ClickHouse
            | SqlDialect::Sqlite => 2,
            _ => 3,
        };
        let index = if database {
            Some(0)
        } else {
            parts.len().checked_sub(qualifier)
        };
        if let Some(database) = index
            .and_then(|index| parts.get(index))
            .and_then(|part| part.as_ident())
            && !self.detail.databases.contains(&database.value)
        {
            self.detail.databases.push(database.value.clone());
        }
    }

    fn write_scope(
        &mut self,
        delete: bool,
        object: Option<&ObjectName>,
        selection: Option<&Expr>,
        joined: bool,
        limited: bool,
    ) {
        let (message, high) = match (delete, selection) {
            (true, None) => ("DELETE missing outer WHERE", true),
            (false, None) => ("UPDATE missing outer WHERE", true),
            (true, Some(expr)) if always_true(expr, self.dialect) => {
                ("DELETE WHERE is always true", true)
            }
            (false, Some(expr)) if always_true(expr, self.dialect) => {
                ("UPDATE WHERE is always true", true)
            }
            (true, _) => ("DELETE with WHERE", false),
            (false, _) => ("UPDATE with WHERE", false),
        };
        self.detail.reason(
            message,
            object,
            if high {
                RiskLevel::Destructive
            } else {
                RiskLevel::Review
            },
        );
        self.detail.may_affect_all_rows |= high && !limited;
        if joined {
            self.detail
                .reason("JOIN / FROM may restrict matches", None, RiskLevel::Review);
        }
        if limited {
            self.detail
                .reason("LIMIT may restrict matches", None, RiskLevel::Review);
        }
        self.detail.reason("Rows unknown", None, RiskLevel::Review);
    }

    fn drop_object(&mut self, name: &ObjectName, table: Option<&ObjectName>, database: bool) {
        self.object(name, database);
        // DROP INDEX i ON db.t and DROP TRIGGER tr ON schema.t can
        // qualify the table separately from the object being removed.
        if let Some(table) = table {
            self.object(table, false);
        }
        self.detail.reason(
            if table.is_some() {
                "DROP removes an object on"
            } else {
                "DROP removes an object"
            },
            Some(table.unwrap_or(name)),
            RiskLevel::Destructive,
        );
    }

    fn explain(&mut self, statement: &Statement) {
        use AlterTableOperation as Alter;
        match statement {
            Statement::Update(update) => {
                self.write_scope(
                    false,
                    table_name(&update.table.relation),
                    update.selection.as_ref(),
                    update.from.is_some() || !update.table.joins.is_empty(),
                    update.limit.is_some(),
                );
            }
            Statement::Delete(delete) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                for table in &delete.tables {
                    self.object(table, false);
                }
                let object = delete
                    .tables
                    .first()
                    .or_else(|| from.first().and_then(|table| table_name(&table.relation)));
                self.write_scope(
                    true,
                    object,
                    delete.selection.as_ref(),
                    delete.using.is_some()
                        || from.len() > 1
                        || from.iter().any(|table| !table.joins.is_empty()),
                    delete.limit.is_some(),
                );
            }
            Statement::Insert(insert) => {
                let target = match &insert.table {
                    sqlparser::ast::TableObject::TableName(name) => Some(name),
                    _ => None,
                };
                self.detail.reason(
                    "INSERT changes data. Rows unknown",
                    target,
                    RiskLevel::Review,
                );
            }
            Statement::Merge(merge) => self.detail.reason(
                "MERGE changes data. Rows unknown",
                table_name(&merge.table),
                RiskLevel::Review,
            ),
            Statement::CreateTable(table) if table.or_replace => self.detail.reason(
                "CREATE OR REPLACE TABLE may discard existing data",
                Some(&table.name),
                RiskLevel::Destructive,
            ),
            Statement::Drop {
                names,
                object_type,
                table,
                ..
            } => {
                for name in names {
                    self.drop_object(name, table.as_ref(), *object_type == ObjectType::Database);
                }
            }
            Statement::DropFunction(sqlparser::ast::DropFunction { func_desc, .. })
            | Statement::DropProcedure {
                proc_desc: func_desc,
                ..
            } => {
                for function in func_desc {
                    self.object(&function.name, false);
                    self.detail.reason(
                        "DROP removes a routine",
                        Some(&function.name),
                        RiskLevel::Destructive,
                    );
                }
            }
            Statement::DropDomain(domain) => self.drop_object(&domain.name, None, false),
            Statement::DropSecret { name, .. } | Statement::DropConnector { name, .. } => {
                self.drop_object(&name.clone().into(), None, false)
            }
            Statement::DropPolicy(policy) => {
                self.drop_object(&policy.name.clone().into(), Some(&policy.table_name), false)
            }
            Statement::DropExtension(extension) => {
                for name in &extension.names {
                    self.drop_object(&name.clone().into(), None, false);
                }
            }
            Statement::DropOperator(drop) => {
                for operator in &drop.operators {
                    self.drop_object(&operator.name, None, false);
                }
            }
            Statement::DropOperatorFamily(sqlparser::ast::DropOperatorFamily { names, .. })
            | Statement::DropOperatorClass(sqlparser::ast::DropOperatorClass { names, .. }) => {
                for name in names {
                    self.drop_object(name, None, false);
                }
            }
            Statement::DropTrigger(trigger) => {
                self.drop_object(&trigger.trigger_name, trigger.table_name.as_ref(), false)
            }
            Statement::Truncate(truncate) => {
                for table in &truncate.table_names {
                    self.detail.reason(
                        "TRUNCATE removes data. Rows unknown",
                        Some(&table.name),
                        RiskLevel::Destructive,
                    );
                }
            }
            Statement::AlterTable(alter) => {
                for operation in &alter.operations {
                    let message = match operation {
                        Alter::DropColumn { .. } => "ALTER TABLE DROP COLUMN",
                        Alter::DropPartitions { .. } => "ALTER TABLE DROP PARTITION",
                        Alter::DropPrimaryKey { .. }
                        | Alter::DropForeignKey { .. }
                        | Alter::DropConstraint { .. }
                        | Alter::DropIndex { .. }
                        | Alter::DropProjection { .. }
                        | Alter::DropClusteringKey => "ALTER TABLE drops a schema object",
                        _ => continue,
                    };
                    self.detail
                        .reason(message, Some(&alter.name), RiskLevel::Destructive);
                }
            }
            Statement::Use(Use::Database(name) | Use::Object(name) | Use::Catalog(name)) => {
                self.object(name, true)
            }
            _ => {}
        }
    }
}

impl Visitor for RiskVisitor {
    type Break = ();

    fn pre_visit_relation(&mut self, name: &ObjectName) -> ControlFlow<Self::Break> {
        self.object(name, false);
        ControlFlow::Continue(())
    }

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<Self::Break> {
        self.explain(statement);
        self.include(
            if self.dialect == SqlDialect::DuckDb
                && matches!(statement, Statement::CreateSecret { .. })
            {
                SqlRisk::Unknown
            } else {
                classify_statement_for_dialect(statement, self.dialect)
            },
        );
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if self.dialect == SqlDialect::BigQuery
            && query
                .pipe_operators
                .iter()
                .any(|operator| matches!(operator, sqlparser::ast::PipeOperator::Call { .. }))
        {
            self.include(SqlRisk::Unknown);
        }
        if !query.locks.is_empty() {
            self.detail.reason(
                "Locking read may acquire locks",
                None,
                RiskLevel::LockingRead,
            );
            self.include(SqlRisk::Dml);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<Self::Break> {
        if let Some(into) = &select.into {
            self.object(&into.name, false);
            self.detail.reason(
                "SELECT INTO writes data. Rows unknown",
                Some(&into.name),
                RiskLevel::Review,
            );
            self.include(SqlRisk::Dml);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expression: &Expr) -> ControlFlow<Self::Break> {
        match expression {
            Expr::Function(function) => self.function(&function.name),
            // Inspect AST nodes so literals and aliases do not trigger approval.
            Expr::CompoundIdentifier(parts)
                if self.dialect == SqlDialect::Snowflake
                    && parts
                        .last()
                        .is_some_and(|name| name.value.eq_ignore_ascii_case("nextval")) =>
            {
                self.include(SqlRisk::Unknown);
            }
            // Oracle sequence pseudocolumns are identifiers, not function calls.
            Expr::CompoundIdentifier(parts)
                if self.dialect == SqlDialect::Oracle
                    && parts.last().is_some_and(|name| {
                        name.quote_style.is_none() && name.value.eq_ignore_ascii_case("nextval")
                    }) =>
            {
                self.detail
                    .reason("Sequence may change", None, RiskLevel::Review);
                self.include(SqlRisk::Dml);
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        match factor {
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            }
            | TableFactor::Function { name, .. } => {
                self.function(name);
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}
