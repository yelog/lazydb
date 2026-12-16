use std::ops::ControlFlow;

use sqlparser::ast::{
    AlterTableOperation, DropBehavior, Expr, ObjectName, ObjectType, RenameTableNameKind, Select,
    Statement, Visit, Visitor,
};

use super::{SqlDialect, dialect::parse_sql, split_sql_server_batches};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogChangeName {
    pub parts: Vec<String>,
}

impl CatalogChangeName {
    pub fn object(&self) -> &str {
        self.parts.last().map(String::as_str).unwrap_or_default()
    }

    fn from_object_name(name: &ObjectName, dialect: SqlDialect) -> Option<Self> {
        // Fold before dropping delimiters. A quoted dot is part of the name,
        // and a dynamic name must never be shortened to its static suffix.
        let mut parts = Vec::with_capacity(name.0.len());
        for part in &name.0 {
            let ident = part.as_ident()?;
            if ident.value.is_empty() {
                return None;
            }
            parts.push(match (dialect, ident.quote_style) {
                (SqlDialect::Postgres, None) => ident.value.to_ascii_lowercase(),
                (SqlDialect::Oracle | SqlDialect::Snowflake, None) => {
                    ident.value.to_ascii_uppercase()
                }
                _ => ident.value.clone(),
            });
        }
        (!parts.is_empty()).then_some(Self { parts })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogChangeKind {
    RenameTable,
    CreateTable,
    CreateView,
    AlterTable,
    AlterView,
    DropTable,
    DropView,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogChange {
    pub kind: CatalogChangeKind,
    pub old_name: CatalogChangeName,
    /// Same as `old_name` unless this is a rename.
    pub new_name: CatalogChangeName,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatalogChangeImpact {
    None,
    Changed(Vec<CatalogChange>),
    /// The statement may affect arbitrary objects or the session's visibility.
    Refresh,
    MultipleStatements {
        statement_count: usize,
    },
    ParseFailure {
        message: String,
    },
}

impl CatalogChangeImpact {
    pub fn merge(&mut self, other: Self) {
        // A later statement cannot narrow an ambiguous transaction.
        if self.is_none() || other.invalidates_visibility() {
            *self = other;
        } else if let (Self::Changed(changes), Self::Changed(mut more)) = (self, other) {
            changes.append(&mut more);
        }
    }

    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub(crate) const fn invalidates_visibility(&self) -> bool {
        matches!(
            self,
            Self::Refresh | Self::MultipleStatements { .. } | Self::ParseFailure { .. }
        )
    }
}

pub fn extract_catalog_change_impact(sql: &str, dialect: SqlDialect) -> CatalogChangeImpact {
    let batches = if dialect == SqlDialect::SqlServer {
        match split_sql_server_batches(sql) {
            Ok(batches) => batches,
            Err(_) => return CatalogChangeImpact::Refresh,
        }
    } else {
        vec![sql]
    };

    let mut statement_count = 0;
    let mut impact = CatalogChangeImpact::None;
    for batch in batches {
        let statements = match parse_sql(dialect, batch) {
            Ok(statements) => statements,
            Err(error) => {
                return CatalogChangeImpact::ParseFailure {
                    message: error.to_string(),
                };
            }
        };
        statement_count += statements.len();
        if impact.is_none() {
            for statement in &statements {
                impact = statement_impact(statement, dialect);
                if !impact.is_none() {
                    break;
                }
            }
        }
    }
    if statement_count > 1 && !impact.is_none() {
        CatalogChangeImpact::MultipleStatements { statement_count }
    } else {
        impact
    }
}

fn statement_impact(statement: &Statement, dialect: SqlDialect) -> CatalogChangeImpact {
    use CatalogChangeKind::*;
    if statement.visit(&mut VisibilityChange(dialect)).is_break() {
        return CatalogChangeImpact::Refresh;
    }
    let (kind, name, rename) = match statement {
        Statement::CreateTable(table)
            if !table.temporary && table.on_cluster.is_none() && table.partition_of.is_none() =>
        {
            (
                if table.or_replace {
                    AlterTable
                } else {
                    CreateTable
                },
                &table.name,
                None,
            )
        }
        Statement::CreateView(view) if !view.temporary && !view.materialized => (
            if view.or_replace || view.or_alter {
                AlterView
            } else {
                CreateView
            },
            &view.name,
            None,
        ),
        Statement::AlterView { name, .. } => (AlterView, name, None),
        Statement::AlterTable(table) if table.on_cluster.is_none() => {
            match table.operations.as_slice() {
                [
                    AlterTableOperation::RenameTable {
                        table_name: RenameTableNameKind::As(name) | RenameTableNameKind::To(name),
                    },
                ] => (RenameTable, &table.name, Some(name)),
                operations
                    if !operations.is_empty() && operations.iter().all(local_column_change) =>
                {
                    (AlterTable, &table.name, None)
                }
                _ => return CatalogChangeImpact::Refresh,
            }
        }
        Statement::Drop {
            object_type,
            names,
            cascade: false,
            temporary: false,
            ..
        } => match (object_type, names.as_slice()) {
            (ObjectType::Table, [name]) => (DropTable, name, None),
            (ObjectType::View, [name]) => (DropView, name, None),
            _ => return CatalogChangeImpact::Refresh,
        },
        Statement::Query(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_)
        | Statement::Explain { .. }
        | Statement::ExplainTable { .. }
        | Statement::ShowFunctions { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowCatalogs { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowProcessList { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowCharset(_)
        | Statement::ShowObjects { .. }
        | Statement::ShowTables { .. }
        | Statement::ShowViews { .. }
        | Statement::ShowCollation { .. }
        | Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::Truncate(_) => return CatalogChangeImpact::None,
        // Includes GRANT/REVOKE, SET ROLE, USE, dynamic SQL and other DDL.
        _ => return CatalogChangeImpact::Refresh,
    };
    let Some(old_name) = CatalogChangeName::from_object_name(name, dialect) else {
        return CatalogChangeImpact::Refresh;
    };
    let new_name = if let Some(rename) = rename {
        let Some(new_name) = CatalogChangeName::from_object_name(rename, dialect) else {
            return CatalogChangeImpact::Refresh;
        };
        new_name
    } else {
        old_name.clone()
    };
    CatalogChangeImpact::Changed(vec![CatalogChange {
        kind,
        old_name,
        new_name,
    }])
}

fn local_column_change(operation: &AlterTableOperation) -> bool {
    matches!(
        operation,
        AlterTableOperation::AddColumn { .. }
            | AlterTableOperation::DropColumn {
                drop_behavior: None | Some(DropBehavior::Restrict),
                ..
            }
            | AlterTableOperation::RenameColumn { .. }
            | AlterTableOperation::AlterColumn { .. }
            | AlterTableOperation::ChangeColumn { .. }
            | AlterTableOperation::ModifyColumn { .. }
    )
}

// SELECT INTO creates a table, and PostgreSQL can change the session identity
// through set_config inside an otherwise ordinary query or DML expression.
struct VisibilityChange(SqlDialect);

impl Visitor for VisibilityChange {
    type Break = ();

    fn pre_visit_query(&mut self, query: &sqlparser::ast::Query) -> ControlFlow<()> {
        if self.0 == SqlDialect::BigQuery
            && query
                .pipe_operators
                .iter()
                .any(|op| matches!(op, sqlparser::ast::PipeOperator::Call { .. }))
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if select.into.is_some() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.0 == SqlDialect::Postgres
            && let Expr::Function(function) = expr
            && function
                .name
                .0
                .last()
                .and_then(|part| part.as_ident())
                .is_some_and(|name| name.value.eq_ignore_ascii_case("set_config"))
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rename(sql: &str) -> CatalogChange {
        match extract_catalog_change_impact(sql, SqlDialect::Postgres) {
            CatalogChangeImpact::Changed(mut changes) => changes.remove(0),
            impact => panic!("expected rename impact, got {impact:?}"),
        }
    }

    #[test]
    fn extracts_alter_table_rename() {
        assert_eq!(
            rename("ALTER TABLE users RENAME TO accounts"),
            CatalogChange {
                kind: CatalogChangeKind::RenameTable,
                old_name: CatalogChangeName {
                    parts: vec!["users".into()]
                },
                new_name: CatalogChangeName {
                    parts: vec!["accounts".into()]
                },
            }
        );
    }

    #[test]
    fn preserves_quoted_identifiers_without_quote_delimiters() {
        let change = rename("ALTER TABLE \"User Accounts\" RENAME TO \"Customer Accounts\"");

        assert_eq!(change.old_name.object(), "User Accounts");
        assert_eq!(change.new_name.object(), "Customer Accounts");
    }

    #[test]
    fn preserves_schema_qualified_old_name() {
        let change = rename("ALTER TABLE tenant.users RENAME TO accounts");

        assert_eq!(change.old_name.parts, vec!["tenant", "users"]);
        assert_eq!(change.new_name.parts, vec!["accounts"]);
    }

    #[test]
    fn rejects_multi_statement_input_as_ambiguous() {
        assert_eq!(
            extract_catalog_change_impact(
                "ALTER TABLE users RENAME TO accounts; ALTER TABLE orders RENAME TO invoices",
                SqlDialect::Postgres,
            ),
            CatalogChangeImpact::MultipleStatements { statement_count: 2 }
        );
    }

    #[test]
    fn ignores_comments_around_statement() {
        assert!(matches!(
            extract_catalog_change_impact(
                "-- rename the table\nALTER TABLE users RENAME TO accounts /* done */",
                SqlDialect::Postgres,
            ),
            CatalogChangeImpact::Changed(_)
        ));
    }

    #[test]
    fn reports_parse_failure() {
        assert!(matches!(
            extract_catalog_change_impact("ALTER TABLE users RENAME", SqlDialect::Postgres),
            CatalogChangeImpact::ParseFailure { .. }
        ));
    }

    #[test]
    fn ignores_non_ddl_statements() {
        assert_eq!(
            extract_catalog_change_impact("SELECT * FROM users", SqlDialect::Postgres),
            CatalogChangeImpact::None
        );
    }

    #[test]
    fn tracks_the_relation_not_the_renamed_column_across_dialects() {
        use CatalogChangeKind::*;
        use SqlDialect::*;
        for (dialect, sql, kind, parts) in [
            (
                Postgres,
                r#"CREATE TABLE IF NOT EXISTS Foo."Dotted.Table" (id int)"#,
                CreateTable,
                vec!["foo", "Dotted.Table"],
            ),
            (
                Postgres,
                "ALTER TABLE Foo.Users ALTER COLUMN id TYPE BIGINT",
                AlterTable,
                vec!["foo", "users"],
            ),
            (
                Postgres,
                "ALTER TABLE Foo.Users DROP COLUMN id RESTRICT",
                AlterTable,
                vec!["foo", "users"],
            ),
            (
                Postgres,
                "DROP TABLE IF EXISTS Foo.Users",
                DropTable,
                vec!["foo", "users"],
            ),
            (
                Sqlite,
                "ALTER TABLE main.users RENAME COLUMN login TO name",
                AlterTable,
                vec!["main", "users"],
            ),
            (
                MySql,
                "ALTER TABLE `Store`.`Orders` CHANGE COLUMN id code INT",
                AlterTable,
                vec!["Store", "Orders"],
            ),
            (
                MariaDb,
                "ALTER TABLE orders MODIFY COLUMN id BIGINT",
                AlterTable,
                vec!["orders"],
            ),
            (
                SqlServer,
                "ALTER TABLE [dbo].[Order Lines] ADD n INT",
                AlterTable,
                vec!["dbo", "Order Lines"],
            ),
            (
                DuckDb,
                "CREATE OR REPLACE TABLE main.users AS SELECT 1",
                AlterTable,
                vec!["main", "users"],
            ),
            (
                Oracle,
                r#"CREATE VIEW Sales."Items" AS SELECT 1 FROM dual"#,
                CreateView,
                vec!["SALES", "Items"],
            ),
            (
                Snowflake,
                "CREATE OR REPLACE VIEW Sales.Orders AS SELECT 1",
                AlterView,
                vec!["SALES", "ORDERS"],
            ),
            (
                ClickHouse,
                "ALTER TABLE events ADD COLUMN data String",
                AlterTable,
                vec!["events"],
            ),
            (
                BigQuery,
                "DROP VIEW `project-42.dataset.View`",
                DropView,
                vec!["project-42", "dataset", "View"],
            ),
        ] {
            let impact = extract_catalog_change_impact(sql, dialect);
            let CatalogChangeImpact::Changed(changes) = &impact else {
                panic!("{sql}: {impact:?}");
            };
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].kind, kind);
            assert_eq!(changes[0].old_name.parts, parts);
            assert_eq!(changes[0].new_name, changes[0].old_name);
            assert!(!impact.invalidates_visibility());
        }
    }

    #[test]
    fn data_batches_and_quoted_ddl_are_not_catalog_changes() {
        for (dialect, sql) in [
            (
                SqlDialect::Postgres,
                "SELECT 'SET ROLE a'; INSERT INTO log VALUES ('DROP TABLE users'); UPDATE users SET id = 1",
            ),
            (SqlDialect::SqlServer, "SELECT 1\nGO\nDELETE FROM t\nGO"),
            (
                SqlDialect::MySql,
                "SHOW TABLES; SELECT * FROM t /* ALTER TABLE */",
            ),
        ] {
            assert_eq!(
                extract_catalog_change_impact(sql, dialect),
                CatalogChangeImpact::None
            );
        }
    }

    #[test]
    fn uncertain_changes_invalidate_visibility_even_after_more_local_ddl() {
        assert!(
            extract_catalog_change_impact(
                "FROM `data-project.analytics.events` |> CALL custom_proc()",
                SqlDialect::BigQuery,
            )
            .invalidates_visibility()
        );
        for sql in [
            "SET ROLE reader",
            "RESET ROLE",
            "SET SESSION AUTHORIZATION reader",
            "SELECT pg_catalog.set_config('role', 'reader', false)",
            "CREATE TABLE results AS SELECT set_config('role', 'reader', false)",
            "GRANT SELECT ON users TO reader",
            "REVOKE ALL ON users FROM reader",
            "ALTER TABLE users OWNER TO reader",
            "ALTER TABLE users DROP COLUMN id CASCADE",
            "DROP TABLE users CASCADE",
            "DROP SCHEMA tenant CASCADE",
            "SELECT 1; REVOKE ALL ON users FROM reader",
            "SELECT * INTO saved_users FROM users",
        ] {
            let mut impact = extract_catalog_change_impact(sql, SqlDialect::Postgres);
            assert!(impact.invalidates_visibility(), "{sql}: {impact:?}");
            impact.merge(extract_catalog_change_impact(
                "CREATE TABLE t (id INT)",
                SqlDialect::Postgres,
            ));
            assert!(impact.invalidates_visibility());
        }
    }

    #[test]
    fn merges_changes_and_preserves_ambiguity_conservatively() {
        let mut impact = extract_catalog_change_impact(
            "ALTER TABLE users RENAME TO accounts",
            SqlDialect::Postgres,
        );
        impact.merge(extract_catalog_change_impact(
            "ALTER TABLE orders RENAME TO invoices",
            SqlDialect::Postgres,
        ));
        assert!(matches!(impact, CatalogChangeImpact::Changed(ref changes) if changes.len() == 2));

        impact.merge(CatalogChangeImpact::ParseFailure {
            message: "unknown".into(),
        });
        assert!(matches!(impact, CatalogChangeImpact::ParseFailure { .. }));
    }
}
