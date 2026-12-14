use std::collections::BTreeSet;

use anyhow::{Context, Result, bail, ensure};
use tokio_util::sync::CancellationToken;

use super::common;
use crate::{
    data_ops::{BackupObject, BackupScope, BackupSelection, ResolvedEndpoint, TableRef},
    db::{
        DatabaseConnection,
        query::QueryOutcome,
        transaction::{TransactionBackend, TransactionError},
        value::CellValue,
    },
    profile::DatabaseKind,
};

fn schema_name(name: &str) -> Result<String> {
    ensure!(
        !name.starts_with("pg_") && name != "information_schema",
        "PostgreSQL system schemas cannot be selected for backup"
    );
    common::quote_identifier(name, false)
}

// pg_dump parses patterns even when arguments are supplied directly to Command.
// Double-quote each identifier independently to make dots and globs literal.
pub(super) fn arguments(scope: &BackupScope) -> Result<Vec<String>> {
    if scope.is_database() {
        return Ok(vec![]);
    }
    let mut args = vec!["--strict-names".into()];
    match scope {
        BackupScope::Tables { tables } => {
            for table in tables {
                let schema = schema_name(table.schema.as_deref().context("missing table schema")?)?;
                let name = common::quote_identifier(&table.name, false)?;
                args.push(format!("--table={schema}.{name}"));
            }
        }
        BackupScope::Schemas { schemas } => {
            for schema in schemas {
                args.push(format!("--schema={}", schema_name(schema)?));
            }
        }
        BackupScope::Database {} => unreachable!(),
    }
    ensure!(args.len() > 1, "PostgreSQL backup selection is empty");
    Ok(args)
}

fn catalog_sql(scope: &BackupScope) -> Result<String> {
    let mut rows = Vec::new();
    match scope {
        BackupScope::Tables { tables } => {
            for table in tables {
                let schema = table.schema.as_deref().context("missing table schema")?;
                rows.push(format!(
                    "({}, {})",
                    common::pg_literal(schema),
                    common::pg_literal(&table.name)
                ));
            }
        }
        BackupScope::Schemas { schemas } => {
            for schema in schemas {
                rows.push(format!("({}, NULL::text)", common::pg_literal(schema)));
            }
        }
        BackupScope::Database {} => bail!("expected a partial PostgreSQL scope"),
    }
    Ok(format!(
        include_str!("selection.sql"),
        requested = rows.join(", ")
    ))
}

fn inventory(
    scope: &BackupScope,
    source: &ResolvedEndpoint,
    outcome: QueryOutcome,
) -> Result<BackupSelection> {
    ensure!(
        !outcome.stats.truncated,
        "PostgreSQL object inventory was truncated. Select fewer objects."
    );
    let mut tables = Vec::new();
    let mut objects = Vec::new();
    let mut dependencies = BTreeSet::new();
    // Keep stored dependency diagnostics within the scope of the task.
    // A profile may lose access to other schemas after this review.
    let selected_schemas: BTreeSet<&str> = match scope {
        BackupScope::Schemas { schemas } => schemas.iter().map(String::as_str).collect(),
        BackupScope::Tables { tables } => {
            tables.iter().filter_map(|t| t.schema.as_deref()).collect()
        }
        BackupScope::Database {} => bail!("expected a partial PostgreSQL scope"),
    };
    let rows = outcome
        .result_sets
        .into_iter()
        .next()
        .context("PostgreSQL selection returned no result")?
        .rows;
    for row in rows {
        let [
            CellValue::Text(kind),
            CellValue::Text(schema),
            CellValue::Text(name),
        ] = row.as_slice()
        else {
            bail!("unexpected PostgreSQL catalog metadata");
        };
        if kind.starts_with("requires ") && !selected_schemas.contains(schema.as_str()) {
            dependencies.insert("Requires an object outside the selected schemas".to_owned());
            continue;
        }
        let namespace = common::quote_identifier(schema, false)?;
        let qualified = format!("{namespace}.{}", common::quote_identifier(name, false)?);
        match kind.as_str() {
            "extension member" => bail!(
                "PostgreSQL extension members cannot be backed up separately. Select a full database."
            ),
            "unsupported" => bail!(
                "PostgreSQL partitions, inherited tables and foreign tables require a full database backup."
            ),
            "table" => {
                tables.push(TableRef {
                    schema: Some(schema.clone()),
                    name: name.clone(),
                });
                if matches!(scope, BackupScope::Tables { .. }) && schema != "public" {
                    dependencies.insert(format!(
                        "Requires schema {namespace}. Select the entire schema to include it."
                    ));
                }
            }
            k if k.starts_with("requires ") => {
                dependencies.insert(format!("{kind} {qualified}"));
                continue;
            }
            _ if matches!(scope, BackupScope::Schemas { .. }) => objects.push(BackupObject {
                schema: schema.clone(),
                kind: kind.clone(),
                name: name.clone(),
            }),
            _ => bail!("PostgreSQL table selection requires ordinary tables"),
        }
    }
    tables.sort();
    objects.sort();
    let selection = BackupSelection {
        tables,
        objects,
        external_dependencies: dependencies.into_iter().collect(),
    };
    scope
        .validate_selection(DatabaseKind::Postgres, &source.database, &selection)
        .context(
            "A requested PostgreSQL table or schema is missing or contains no supported objects",
        )?;
    Ok(selection)
}

fn sql_error(error: TransactionError) -> anyhow::Error {
    anyhow::anyhow!(error.0)
}

pub(super) struct Dump<'a> {
    pub expected: &'a BackupSelection,
    pub process: &'a mut common::Process,
    pub redactor: &'a common::Redactor,
    pub route: &'a crate::db::transport::ConnectionRoute,
}

// Keep the exporting transaction alive until pg_dump exits. Catalog checks
// and the dump see precisely the same snapshot, including schema membership.
pub(super) async fn inspect(
    connection: &DatabaseConnection,
    source: &ResolvedEndpoint,
    scope: &BackupScope,
    cancellation: &CancellationToken,
    dump: Option<Dump<'_>>,
) -> Result<(BackupSelection, String)> {
    let DatabaseConnection::Postgres(adapter) = connection else {
        bail!("expected a PostgreSQL source");
    };
    let args = arguments(scope)?;
    let sql = catalog_sql(scope)?;
    let mut transaction = tokio::select! {
        biased;
        () = cancellation.cancelled() => bail!("data operation cancelled"),
        result = adapter.transaction_backend() => result?,
    };
    let catalog = async {
        transaction.begin().await.map_err(sql_error)?;
        transaction.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY; SET LOCAL search_path TO pg_catalog").await.map_err(sql_error)?;
        let selection = inventory(
            scope,
            source,
            transaction.execute(&sql).await.map_err(sql_error)?,
        )?;
        if dump.is_some() {
            let snapshot = common::scalar(
                &transaction
                    .execute("SELECT pg_export_snapshot()")
                    .await
                    .map_err(sql_error)?,
            )?;
            Ok((selection, Some(snapshot)))
        } else {
            Ok((selection, None))
        }
    };
    let result: Result<_> = tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(anyhow::anyhow!("data operation cancelled")),
        result = catalog => result,
    };
    let result = async {
        let (selection, snapshot) = result?;
        let mut stderr = String::new();
        if let Some(Dump {
            expected,
            process,
            redactor,
            route,
        }) = dump
        {
            ensure!(
                selection == *expected,
                "PostgreSQL selection changed after review. Create a new plan."
            );
            process.command.args(args).arg(format!(
                "--snapshot={}",
                snapshot.context("missing PostgreSQL snapshot")?
            ));
            stderr = process
                .run(cancellation, redactor, Some(route), None)
                .await?
                .stderr;
        }
        Ok((selection, stderr))
    }
    .await;
    // Discard this private catalog connection even when cancellation interrupted SQL.
    transaction.force_close().await.map_err(sql_error)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::query::ResultSet, profile::import_connection_url};
    use std::time::Duration;

    fn table(schema: &str, name: &str) -> TableRef {
        TableRef {
            schema: Some(schema.to_owned()),
            name: name.to_owned(),
        }
    }

    fn source() -> ResolvedEndpoint {
        let profile = import_connection_url(
            "postgresql://user@localhost/test?currentSchema=public",
            None,
        )
        .unwrap()
        .profile;
        ResolvedEndpoint {
            profile,
            database: "test".into(),
            password: None,
        }
    }

    fn catalog(rows: &[[&str; 3]]) -> QueryOutcome {
        QueryOutcome::from_result_set(
            ResultSet {
                rows: rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|text| CellValue::Text(text.to_string()))
                            .collect()
                    })
                    .collect(),
                ..ResultSet::default()
            },
            Duration::ZERO,
            Duration::ZERO,
        )
    }

    #[test]
    fn dump_patterns_quote_each_identifier_and_never_fall_back_to_full_backup() {
        let scope = BackupScope::Tables {
            tables: vec![table("Public", "a.b*?"), table("a\"s", "--x[1]")],
        };
        assert_eq!(
            arguments(&scope).unwrap(),
            [
                "--strict-names",
                r#"--table="Public"."a.b*?""#,
                r#"--table="a""s"."--x[1]""#
            ]
        );
        let schemas = BackupScope::Schemas {
            schemas: vec!["*".into(), "with.space".into()],
        };
        assert_eq!(
            arguments(&schemas).unwrap(),
            [
                "--strict-names",
                r#"--schema="*""#,
                r#"--schema="with.space""#
            ]
        );
        assert!(arguments(&BackupScope::Database {}).unwrap().is_empty());
        for scope in [
            BackupScope::Schemas { schemas: vec![] },
            BackupScope::Tables { tables: vec![] },
            BackupScope::Tables {
                tables: vec![table("pg_catalog", "pg_class")],
            },
            BackupScope::Tables {
                tables: vec![table("public", &"a".repeat(64))],
            },
        ] {
            assert!(arguments(&scope).is_err());
        }
    }

    #[test]
    fn table_inventory_requires_an_exact_set_and_hides_restricted_dependencies() {
        let src = source();
        let scope = BackupScope::Tables {
            tables: vec![table("public", "order")],
        };
        let rows = catalog(&[
            ["table", "public", "order"],
            ["requires relation", "public", "users"],
            ["requires type", "hidden", "condition"],
        ]);
        let found = inventory(&scope, &src, rows).unwrap();
        assert_eq!(found.tables, vec![table("public", "order")]);
        assert_eq!(
            found.external_dependencies,
            [
                "Requires an object outside the selected schemas",
                r#"requires relation "public"."users""#
            ]
        );
        for invalid in [
            ["table", "public", "Order"],
            ["table", "other", "order"],
            ["view", "public", "order"],
            ["unsupported", "public", "order"],
            ["extension member", "public", "order"],
        ] {
            assert!(inventory(&scope, &src, catalog(&[invalid])).is_err());
        }
        let mut incomplete = catalog(&[["table", "public", "order"]]);
        incomplete.stats.truncated = true;
        assert!(inventory(&scope, &src, incomplete).is_err());
    }

    #[test]
    fn table_only_dump_needs_its_nondefault_schema_but_schema_dump_includes_it() {
        let scope = BackupScope::Tables {
            tables: vec![table("sales", "records")],
        };
        let src = source();
        let rows = catalog(&[["table", "sales", "records"]]);
        let selection = inventory(&scope, &src, rows.clone()).unwrap();
        assert!(selection.external_dependencies[0].contains(r#"schema "sales""#));
        let schemas = BackupScope::Schemas {
            schemas: vec!["sales".into(), "audit".into()],
        };
        assert!(inventory(&schemas, &src, rows).is_err());
        let rows = catalog(&[["view", "audit", "summary"], ["table", "sales", "records"]]);
        let selection = inventory(&schemas, &src, rows).unwrap();
        assert!(selection.external_dependencies.is_empty());
        assert_eq!(
            selection.objects[0].to_string(),
            r#"view "audit"."summary""#
        );
    }
}
