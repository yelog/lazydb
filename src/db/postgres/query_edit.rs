//! Bind a console result to physical PostgreSQL attributes. Display names are
//! deliberately ignored: a label can be an alias or occur more than once.
use super::{
    CatalogId, CatalogKind, Oid, PgConnection, PgParameterMode, PgParameterType, PostgresAdapter,
    postgres_parameter_type,
};
use crate::db::{
    mutation::MetadataFingerprint,
    query::{QueryEditColumn, QueryEditMetadata, QueryEditTable, ResultSet},
    value::CellValue,
};
use sqlx::Row;
use std::collections::HashSet;

// The update backend needs the full row shape for RETURNING *, including
// unselected columns. Restrict targets to the same independent ordinary tables
// as validate_postgres_mutation_relation and exclude session-local tables.
const EDIT_COLUMNS: &str = r#"
SELECT c.oid AS relation_oid, pg_catalog.current_database() AS database_name,
       n.nspname AS schema_name, c.relname AS table_name,
       k.conkey, a.attnum, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod) AS native_type,
       NOT a.attnotnull AS nullable,
       a.attgenerated = '' AND a.attidentity = ''
           AND pg_catalog.has_column_privilege(c.oid, a.attnum, 'UPDATE') AS writable
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_constraint k ON k.conrelid = c.oid AND k.contype = 'p'
JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
WHERE c.oid = ANY($1::oid[]) AND c.relkind = 'r' AND NOT c.relispartition
  AND c.relpersistence <> 't' AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i
                  WHERE i.inhrelid = c.oid OR i.inhparent = c.oid)
  AND pg_catalog.has_table_privilege(c.oid, 'SELECT')
ORDER BY c.oid, a.attnum
"#;

impl PostgresAdapter {
    pub(in crate::db) async fn query_edit_metadata(
        &self,
        connection: &mut PgConnection,
        sql: &str,
        origins: &[Option<(u32, i16)>],
        result: &ResultSet,
    ) -> Option<QueryEditMetadata> {
        let mut seen = HashSet::new();
        let oids: Vec<_> = origins
            .iter()
            .flatten()
            .filter(|(oid, attnum)| *attnum > 0 && seen.insert(*oid))
            .map(|(oid, _)| Oid(*oid))
            .collect();
        if oids.is_empty()
            || origins.len() != result.columns.len()
            || !crate::sql::postgres_editable_query(sql)
        {
            return None;
        }
        let mut rows = Self::relation_child_rows(connection, EDIT_COLUMNS, oids.clone())
            .await
            .ok()?;
        let mut edit = QueryEditMetadata {
            tables: Vec::new(),
            columns: vec![None; origins.len()],
        };
        for oid in oids {
            let Some(columns) = rows.remove(&oid) else {
                continue;
            };
            let first = columns.first()?;
            let database: String = first.try_get("database_name").ok()?;
            let schema: String = first.try_get("schema_name").ok()?;
            if !self.catalog_scope.allows_schema(&database, &schema) {
                continue;
            }
            let name: String = first.try_get("table_name").ok()?;
            let key: Vec<i16> = first.try_get("conkey").ok()?;
            let mut metadata = MetadataFingerprint {
                relation: name.clone(),
                columns: Vec::with_capacity(columns.len()),
                primary_key: Vec::with_capacity(key.len()),
            };
            // attnum can contain holes left by DROP COLUMN. Its position in
            // attnum order, not attnum - 1, is the metadata/RETURNING index.
            let mut attributes = Vec::with_capacity(columns.len());
            let mut writable = Vec::with_capacity(columns.len());
            for column in columns {
                attributes.push(column.try_get::<i16, _>("attnum").ok()?);
                writable.push(column.try_get::<bool, _>("writable").ok()?);
                metadata.columns.push((
                    column.try_get("attname").ok()?,
                    column.try_get("native_type").ok()?,
                    column.try_get("nullable").ok()?,
                ));
            }
            let comparable = |column: usize| {
                postgres_parameter_type(&metadata.columns[column].1, PgParameterMode::Equality)
                    .is_ok()
            };
            let key_columns = key
                .iter()
                .map(|attnum| {
                    let column = attributes.binary_search(attnum).ok()?;
                    let position = origins
                        .iter()
                        .position(|origin| *origin == Some((oid.0, *attnum)))?;
                    if !comparable(column)
                        || result.rows.iter().any(|row| {
                            matches!(
                                row.get(position),
                                None | Some(CellValue::Null | CellValue::Unsupported { .. })
                            )
                        })
                    {
                        return None;
                    }
                    metadata
                        .primary_key
                        .push(metadata.columns[column].0.clone());
                    Some(position)
                })
                .collect::<Option<Vec<_>>>();
            let Some(key_columns) = key_columns.filter(|keys| !keys.is_empty()) else {
                // A missing key on one side of a join does not invalidate
                // other tables that can still be addressed unambiguously.
                continue;
            };
            for (position, origin) in origins.iter().enumerate() {
                let Some((source, attnum)) = origin else {
                    continue;
                };
                if *source != oid.0 || *attnum <= 0 {
                    continue;
                }
                let column = attributes.binary_search(attnum).ok()?;
                edit.columns[position] = Some(QueryEditColumn {
                    table: edit.tables.len(),
                    column,
                    editable: !key.contains(attnum)
                        && writable[column]
                        && postgres_parameter_type(
                            &metadata.columns[column].1,
                            PgParameterMode::Assignment,
                        )
                        .is_ok_and(|kind| {
                            !matches!(kind, PgParameterType::Point | PgParameterType::Bytea)
                        })
                        && result.rows.iter().all(|row| {
                            !matches!(
                                row.get(position),
                                None | Some(CellValue::Unsupported { .. })
                            )
                        }),
                });
            }
            edit.tables.push(QueryEditTable {
                relation: CatalogId::new(
                    self.connection_id,
                    CatalogKind::Table,
                    [database, schema, name, oid.0.to_string()],
                ),
                metadata,
                key_columns,
            });
        }
        edit.columns
            .iter()
            .flatten()
            .any(|binding| binding.editable)
            .then_some(edit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{
            query::{QueryBudget, QueryOptions, QueryOutcome, QueryStream},
            transaction::TransactionBackend,
        },
        identity::ConnectionIdentity,
        model::{
            execution_target::ExecutionTarget, pagination::PageRequest,
            query_result_edit::QueryResultEditSession,
        },
        profile::{CatalogScope, DatabaseKind, import_connection_url},
        sql::{SqlDialect, build_derived_paginated_query, build_paginated_query},
    };
    use futures_util::FutureExt;
    use uuid::Uuid;

    async fn console(adapter: &PostgresAdapter, sql: &str) -> QueryOutcome {
        adapter
            .execute_pool_with_budget(
                sql,
                QueryOptions {
                    budget: QueryBudget::INTERACTIVE,
                    stream: Some(QueryStream::new(10)),
                },
            )
            .await
            .unwrap()
    }

    async fn check_json_updates(adapter: &PostgresAdapter, database: &str, schema: &str) {
        adapter
            .execute(&format!(
                r#"CREATE TABLE {schema}.documents
            (id int PRIMARY KEY, body json, data jsonb, raw bytea, location point);
            INSERT INTO {schema}.documents (id,body) VALUES (1, ' {{ "before": 1 }} ');"#
            ))
            .await
            .unwrap();
        let select = format!("SELECT * FROM {schema}.documents");
        let outcome = console(adapter, &select).await;
        let mut edit =
            QueryResultEditSession::new(&outcome.result_sets[0], *outcome.stats.edit.unwrap());
        assert_eq!(edit.editable_column_count(), 2);
        let body = r#"  {"n": 123456789012345678901234567890,"n":0}  "#;
        let data = r#"{"n": 123456789012345678901234567890}"#;
        assert!(edit.update_cell(0, 1, CellValue::Text(body.into())));
        assert!(edit.update_cell(0, 2, CellValue::Text(data.into())));
        let target = ExecutionTarget {
            profile_id: adapter.connection_id,
            database: database.to_owned(),
            schema: Some(schema.into()),
        };
        let connection = ConnectionIdentity {
            profile_id: target.profile_id,
            generation: 1,
        };
        let requests = edit
            .requests(
                Uuid::new_v4(),
                1,
                1,
                connection,
                &target,
                &adapter.catalog_scope,
            )
            .unwrap();
        let mut backend = adapter.transaction_backend().await.unwrap();
        backend.begin().await.unwrap();
        for request in &requests {
            backend.relation_mutation(request.clone()).await.unwrap();
        }
        backend.commit().await.unwrap();
        let saved = adapter.execute(&select).await.unwrap();
        assert_eq!(
            saved.result_sets[0].rows[0][1],
            CellValue::Text(body.into())
        );
        assert_eq!(
            saved.result_sets[0].rows[0][2],
            CellValue::Text(data.into())
        );
        backend.begin().await.unwrap();
        let conflict = backend
            .relation_mutation(requests[0].clone())
            .await
            .unwrap_err();
        assert!(conflict.relation_diagnostic().is_some());
        backend.rollback().await.unwrap();
        adapter
            .execute(&format!(
                "ALTER TABLE {schema}.documents DROP CONSTRAINT documents_pkey"
            ))
            .await
            .unwrap();
        backend.begin().await.unwrap();
        let stale = backend
            .relation_mutation(requests[0].clone())
            .await
            .unwrap_err();
        assert!(stale.0.contains("primary key changed"));
        backend.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn postgres_console_binds_real_attributes_after_pagination_and_filtering() {
        let Ok(url) = std::env::var("LAZYDB_TEST_POSTGRES_URL") else {
            return;
        };
        let imported = import_connection_url(&url, None).unwrap();
        let mut adapter =
            PostgresAdapter::connect(&imported.profile, imported.transient_password.as_ref())
                .await
                .unwrap();
        let schema = format!("console_{}", Uuid::new_v4().simple());
        let database = adapter.probe().await.unwrap().database;
        adapter.catalog_scope =
            CatalogScope::for_profile(DatabaseKind::Postgres, &database, Some(&schema));
        adapter.execute(&format!("CREATE SCHEMA {schema};
            CREATE TABLE {schema}.job (id int, obsolete text, label text, cfg int, tenant int, PRIMARY KEY (tenant, id));
            ALTER TABLE {schema}.job DROP COLUMN obsolete;
            CREATE TABLE {schema}.config (id int PRIMARY KEY, label text, derived int GENERATED ALWAYS AS (id + 1) STORED);
            INSERT INTO {schema}.job VALUES (1, 'job1', 8, 4), (2, 'job2', 8, 4);
            INSERT INTO {schema}.config (id, label) VALUES (8, 'shared');")).await.unwrap();

        let check = std::panic::AssertUnwindSafe(async {
            let join = format!(
                "SELECT j.id AS job_id, j.label AS job_label, c.id AS config_id, c.label AS config_label, j.tenant, c.derived,
                        EXISTS(SELECT 1 FROM {schema}.job other WHERE other.cfg = c.id) AS shared
                 FROM {schema}.job j JOIN {schema}.config c ON j.cfg = c.id"
            );
            let page = PageRequest::first(Default::default());
            let dialect = SqlDialect::Postgres;
            let paginated = build_paginated_query(&join, dialect, page).unwrap();
            let derived = build_derived_paginated_query(&join, "tenant = 4", "job_id DESC", dialect, page).unwrap();
            for source in [&join, &paginated.page_sql, &derived.page_sql] {
                let outcome = console(&adapter, source).await;
                assert_eq!(outcome.stats.row_count, 2);
                let edit = outcome.stats.edit.unwrap();
                assert_eq!(edit.tables.len(), 2);
                assert_eq!(edit.tables[0].metadata.relation, "job");
                assert_eq!(edit.tables[0].metadata.columns.len(), 4);
                assert_eq!(edit.tables[0].metadata.primary_key, ["tenant", "id"]);
                assert_eq!(edit.tables[0].key_columns, [4, 0]);
                assert_eq!(edit.tables[1].key_columns, [2]);
                assert_eq!(edit.columns[1], Some(QueryEditColumn { table: 0, column: 1, editable: true }));
                assert_eq!(edit.columns[3], Some(QueryEditColumn { table: 1, column: 1, editable: true }));
                for index in [0, 2, 4, 5] {
                    assert!(!edit.columns[index].unwrap().editable);
                }
                assert_eq!(edit.columns[6], None);
            }
            let missing_key = join.replace("j.tenant,", "");
            let partial = console(&adapter, &missing_key).await.stats.edit.unwrap();
            assert_eq!(partial.tables.len(), 1);
            assert_eq!(partial.columns[1], None);
            assert!(partial.columns[3].unwrap().editable);
            let star = format!("SELECT * FROM {schema}.job");
            let single = console(&adapter, &star).await.stats.edit.unwrap();
            assert_eq!(single.tables[0].key_columns, [3, 0]);
            assert!(adapter.execute(&star).await.unwrap().stats.edit.is_none());
            check_json_updates(&adapter, &database, &schema).await;
            adapter.read_only = true;
            assert!(console(&adapter, &star).await.stats.edit.is_none());
        }).catch_unwind().await;
        adapter
            .execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        adapter.close().await;
        if let Err(error) = check {
            std::panic::resume_unwind(error);
        }
    }
}
