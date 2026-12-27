use super::*;
use crate::{
    db::query::{QueryBudget, QueryOutcome},
    model::pagination::{PageRequest, PageSize},
    profile::import_connection_url,
    sql::build_derived_paginated_query,
};
use std::time::Duration;

async fn sqlite() -> (tempfile::TempDir, ConnectionProfile, DatabaseConnection) {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("export.sqlite");
    let profile = import_connection_url(&format!("sqlite://{}", db.display()), None)
        .unwrap()
        .profile;
    let connection = DatabaseConnection::connect(&profile, None).await.unwrap();
    connection
        .execute(
            "CREATE TABLE orders(id INTEGER PRIMARY KEY, note TEXT, \"__lazydb_row_version\" INT);
        INSERT INTO orders VALUES (1,NULL,71),(2,'',72),(3,'Alice''s',73);",
        )
        .await
        .unwrap();
    (root, profile, connection)
}

fn plan(
    profile: &ConnectionProfile,
    source: ExportSource,
    opts: &DataQueryOptions,
    outcome: &QueryOutcome,
) -> Result<ExportPlan, String> {
    ExportPlan::new(
        profile,
        &ExecutionTarget::from_profile(profile),
        source,
        opts,
        &outcome.result_sets[0].columns,
        &outcome.stats,
    )
}

async fn loaded(
    db: &DatabaseConnection,
    profile: &ConnectionProfile,
    sql: &str,
    opts: &DataQueryOptions,
) -> Result<ExportPlan, String> {
    let page = build_derived_paginated_query(
        sql,
        opts.where_clause.as_deref().unwrap_or(""),
        opts.order_by_clause.as_deref().unwrap_or(""),
        SqlDialect::for_database_kind(profile.kind),
        PageRequest::first(PageSize::Ten),
    )
    .unwrap();
    let outcome = db
        .execute_with_budget(&page.page_sql, QueryBudget::INTERACTIVE)
        .await
        .unwrap();
    plan(profile, ExportSource::Sql(sql.into()), opts, &outcome)
}

async fn ids(db: &DatabaseConnection, plan: &ExportPlan) -> Result<Vec<i64>, String> {
    let mut ids = Vec::new();
    stream(db, plan, &CancellationToken::new(), |row| {
        let CellValue::Integer(id) = row[0] else {
            panic!("invalid id")
        };
        ids.push(id);
        Ok(())
    })
    .await?;
    Ok(ids)
}

#[tokio::test]
async fn sqlite_replay_preserves_adjacent_quotes_in_grid_filters() {
    let (_root, profile, db) = sqlite().await;
    db.execute("INSERT INTO orders VALUES (4, 'Alice''''s', 74)")
        .await
        .unwrap();
    let opts = DataQueryOptions {
        where_clause: Some("\"note\" = 'Alice''''s'".into()),
        order_by_clause: Some("\"id\" DESC".into()),
    };
    let id = CatalogId::new(
        profile.id,
        CatalogKind::Table,
        [profile.database.as_deref().unwrap(), "main", "orders"],
    );
    let preview = db
        .preview_relation(&id, &opts, PageRequest::first(PageSize::Ten))
        .await
        .unwrap();
    assert_eq!(
        preview.result.result_sets[0].rows[0][0],
        CellValue::Integer(4)
    );
    let relation = plan(&profile, ExportSource::Relation(id), &opts, &preview.result).unwrap();
    assert_eq!(ids(&db, &relation).await.unwrap(), [4]);
    let console = loaded(&db, &profile, "SELECT id, note FROM orders", &opts)
        .await
        .unwrap();
    assert_eq!(ids(&db, &console).await.unwrap(), [4]);
}

#[tokio::test]
async fn sqlite_relation_skips_lookahead_and_streams_beyond_both_interactive_limits() {
    let (_root, profile, db) = sqlite().await;
    db.execute(
        "WITH RECURSIVE nums(i) AS (SELECT 4 UNION ALL SELECT i+1 FROM nums WHERE i<12050)
        INSERT INTO orders SELECT i, printf('%01800d',i),i+70 FROM nums;",
    )
    .await
    .unwrap();
    let id = CatalogId::new(
        profile.id,
        CatalogKind::Table,
        [profile.database.as_deref().unwrap(), "main", "orders"],
    );
    let options = DataQueryOptions {
        where_clause: Some("id <= 10005".into()),
        order_by_clause: Some("id".into()),
    };
    let preview = db
        .preview_relation(&id, &options, PageRequest::at(PageSize::FiveHundred, 500))
        .await
        .unwrap();
    assert_eq!(preview.result.result_sets[0].rows.len(), 500);
    let plan = plan(
        &profile,
        ExportSource::Relation(id),
        &options,
        &preview.result,
    )
    .unwrap();
    let (mut count, mut bytes) = (0, 0);
    stream(&db, &plan, &CancellationToken::new(), |row| {
        count += 1;
        assert_eq!(row.len(), 3);
        assert_eq!(row[0], CellValue::Integer(count));
        assert_eq!(row[2], CellValue::Integer(count + 70));
        if let CellValue::Text(text) = &row[1] {
            bytes += text.len()
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count, 10_005);
    assert!(bytes > 16 * 1024 * 1024);
    let sql = "SELECT id FROM orders ORDER BY id LIMIT 20 OFFSET 2;";
    let restricted = loaded(&db, &profile, sql, &DataQueryOptions::default())
        .await
        .unwrap();
    assert!(restricted.summary().contains("LIMIT 20 OFFSET 2"));
    assert_eq!(
        ids(&db, &restricted).await.unwrap(),
        (3..=22).collect::<Vec<_>>()
    );
    let filtered = loaded(
        &db,
        &profile,
        sql,
        &DataQueryOptions {
            where_clause: Some("id > 19".into()),
            order_by_clause: Some("id DESC".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(ids(&db, &filtered).await.unwrap(), [22, 21, 20]);
}

#[tokio::test]
async fn sqlite_stream_is_independent_cancellable_and_stops_on_consumer_failure() {
    let (_root, profile, db) = sqlite().await;
    let sql = "SELECT id, note FROM orders ORDER BY id";
    let export = loaded(&db, &profile, sql, &DataQueryOptions::default())
        .await
        .unwrap();
    let DatabaseConnection::Sqlite(adapter) = &db else {
        unreachable!()
    };
    // Occupy the only interactive connection. Export must not wait for the pool.
    let transaction = adapter.transaction_backend().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), ids(&db, &export))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, [1, 2, 3]);
    drop(transaction);
    let cancel = CancellationToken::new();
    let mut writes = 0;
    assert!(
        stream(&db, &export, &cancel, |_| {
            writes += 1;
            cancel.cancel();
            Ok(())
        })
        .await
        .is_err()
    );
    assert_eq!(writes, 1);
    assert!(
        stream(&db, &export, &cancel, |_| panic!("cancelled"))
            .await
            .is_err()
    );
    let err = stream(&db, &export, &CancellationToken::new(), |_| {
        Err("disk full".into())
    })
    .await
    .unwrap_err();
    assert_eq!(err, "disk full");
    assert_eq!(ids(&db, &export).await.unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn sqlite_stops_before_writing_an_oversized_row_and_reports_only_its_location() {
    let (_root, profile, db) = sqlite().await;
    let export = loaded(
        &db,
        &profile,
        "SELECT id, note FROM orders ORDER BY id",
        &DataQueryOptions::default(),
    )
    .await
    .unwrap();
    db.execute("UPDATE orders SET note=printf('%018000000d', 1) WHERE id=2")
        .await
        .unwrap();
    let mut seen = 0;
    let error = stream(&db, &export, &CancellationToken::new(), |_| {
        seen += 1;
        Ok(())
    })
    .await
    .unwrap_err();
    assert_eq!(seen, 1);
    assert_eq!(
        error,
        "Export row 2, column 2 exceeds the single-row byte limit"
    );
}

#[tokio::test]
async fn sqlite_refuses_views_temporary_shadows_stale_columns_and_schema_replacement() {
    let (_root, profile, db) = sqlite().await;
    let opts = DataQueryOptions::default();
    db.execute(
        "CREATE VIEW latest AS SELECT id FROM orders;
        CREATE TEMP TABLE orders(id INTEGER); INSERT INTO temp.orders VALUES(99);",
    )
    .await
    .unwrap();
    assert!(
        loaded(&db, &profile, "SELECT id FROM orders", &opts)
            .await
            .is_err()
    );
    let view = loaded(&db, &profile, "SELECT id FROM main.latest", &opts)
        .await
        .unwrap();
    assert!(ids(&db, &view).await.is_err());
    let sql = "SELECT o.id FROM main.orders AS o WHERE o.note = 'Alice''s'";
    let mut export = loaded(&db, &profile, sql, &opts).await.unwrap();
    assert_eq!(ids(&db, &export).await.unwrap(), [3]);
    export.columns[0].name = "another_column".into();
    assert_eq!(ids(&db, &export).await.unwrap_err(), CHANGED);
    export.columns[0].name = "id".into();
    db.execute("DROP TABLE main.orders; CREATE TABLE main.orders(id INTEGER, note TEXT);")
        .await
        .unwrap();
    assert_eq!(ids(&db, &export).await.unwrap_err(), CHANGED);
}

#[test]
fn only_simple_column_reads_and_safe_filters_can_replay() {
    for dialect in [SqlDialect::Postgres, SqlDialect::Sqlite] {
        let schema = if dialect == SqlDialect::Sqlite {
            "main"
        } else {
            "public"
        };
        let opts = DataQueryOptions::default();
        for sql in [
            "SELECT * FROM orders; SELECT id FROM orders",
            "SELECT id FROM orders FOR UPDATE",
            "SELECT * INTO x FROM orders",
            "UPDATE orders SET id=2 RETURNING id",
            "WITH d AS (DELETE FROM orders RETURNING id) SELECT id FROM d",
            "SELECT * FROM orders WHERE unknown_fn(id)",
            "SELECT * FROM orders ORDER BY random()",
            "SELECT * FROM orders WHERE id IN (SELECT id FROM customers)",
            "SELECT id FROM orders UNION SELECT id FROM customers",
            "SELECT id FROM orders JOIN customers USING(id)",
            "SELECT * FROM orders WHERE id = $1",
            "SELECT id FROM orders LIMIT f()",
            "SELECT id FROM orders WHERE EXISTS (SELECT 1)",
            "SELECT current_user FROM orders",
            "SELECT * FROM temp.orders WHERE now() > 0",
        ] {
            assert!(
                ReadQuery::select(sql, Some(schema), dialect, &opts).is_err(),
                "{dialect:?}: {sql}"
            );
        }
        for (filter, order) in [
            ("unknown_fn(id)=1", ""),
            ("", "unknown_fn(id)"),
            ("id IN (SELECT id FROM other)", ""),
            ("id > 0; DELETE FROM orders", ""),
        ] {
            let opts = DataQueryOptions {
                where_clause: Some(filter.into()),
                order_by_clause: Some(order.into()),
            };
            assert!(ReadQuery::relation(schema, "orders", dialect, &opts).is_err());
        }
        assert!(
            ReadQuery::select("SELECT * FROM orders", Some(schema), dialect, &opts)
                .unwrap()
                .summary
                .contains("order not guaranteed")
        );
        let query = ReadQuery::select(
            "SELECT id FROM orders WHERE note='LIMIT 501' AND id IN (1,2)",
            Some(schema),
            dialect,
            &opts,
        )
        .unwrap();
        assert!(query.sql.contains("'LIMIT 501'"));
        assert!(!query.sql.contains("OFFSET 0"));
        let opts = DataQueryOptions {
            where_clause: Some("note = 'Alice''''s'".into()),
            order_by_clause: Some("\"field\"\"\"\"name\" DESC".into()),
        };
        let replay = ReadQuery::relation(schema, "orders", dialect, &opts).unwrap();
        assert!(
            replay
                .sql
                .contains("WHERE note = 'Alice''''s' ORDER BY \"field\"\"\"\"name\" DESC")
        );
        // A source SELECT whose formatter changes literal data must fail closed.
        assert!(
            ReadQuery::select(
                "SELECT id FROM orders WHERE note='Alice''''s'",
                Some(schema),
                dialect,
                &DataQueryOptions::default()
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn postgres_export_preserves_bounds_oid_and_original_session_when_configured() {
    let Ok(url) = std::env::var("LAZYDB_TEST_EXPORT_POSTGRES_URL") else {
        return;
    };
    let imported = import_connection_url(&url, None).unwrap();
    let profile = imported.profile;
    let db = DatabaseConnection::connect(&profile, imported.transient_password.as_ref())
        .await
        .unwrap();
    {
        use crate::db::pgwire;
        use sqlx::{Connection, PgConnection};

        let options = pgwire::connect_options(&profile, imported.transient_password.as_ref(), 5432)
            .await
            .unwrap();
        let mut conn = PgConnection::connect_with(&options).await.unwrap();
        assert!(
            pgwire::optional_export_session(&mut conn)
                .await
                .unwrap()
                .is_some()
        );
        let mut tx = conn.begin().await.unwrap();
        assert!(
            pgwire::optional_export_session(&mut tx)
                .await
                .unwrap()
                .is_none()
        );
        tx.rollback().await.unwrap();
    }
    let name = format!("lazydb_export_{}", uuid::Uuid::new_v4().simple());
    let table = format!("public.{name}");
    db.execute(&format!(
        "CREATE TABLE {table}(id int PRIMARY KEY, note text, __lazydb_row_version int);
        INSERT INTO {table} SELECT i,repeat('x',1800),i+70 FROM generate_series(1,12050) i;"
    ))
    .await
    .unwrap();
    let opts = DataQueryOptions::default();
    let source = format!("SELECT id, note FROM {table} ORDER BY id LIMIT 20 OFFSET 2");
    let loaded = loaded(&db, &profile, &source, &opts).await.unwrap();
    assert_eq!(
        ids(&db, &loaded).await.unwrap(),
        (3..=22).collect::<Vec<_>>()
    );
    let mut changed = loaded.clone();
    if let ExportOrigin::Postgres { session, .. } = &mut changed.origin {
        session[0] ^= 1;
    }
    assert_eq!(ids(&db, &changed).await.unwrap_err(), CHANGED);
    let ExportOrigin::Postgres { oid, .. } = loaded.origin else {
        unreachable!()
    };
    let oid = oid.to_string();
    let id = CatalogId::new(
        profile.id,
        CatalogKind::Table,
        [profile.database.as_deref().unwrap(), "public", &name, &oid],
    );
    let options = DataQueryOptions {
        where_clause: Some("id <= 10005".into()),
        order_by_clause: Some("id".into()),
    };
    let preview = db
        .preview_relation(&id, &options, PageRequest::at(PageSize::FiveHundred, 500))
        .await
        .unwrap();
    let export = plan(
        &profile,
        ExportSource::Relation(id),
        &options,
        &preview.result,
    )
    .unwrap();
    let mut count = 0;
    stream(&db, &export, &CancellationToken::new(), |row| {
        count += 1;
        assert_eq!(row.len(), 3);
        assert_eq!(row[0], CellValue::Integer(count));
        assert_eq!(row[2], CellValue::Integer(count + 70));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count, 10_005);
    let cancel = CancellationToken::new();
    let mut seen = 0;
    assert!(
        stream(&db, &export, &cancel, |_| {
            seen += 1;
            cancel.cancel();
            Ok(())
        })
        .await
        .is_err()
    );
    assert_eq!(seen, 1);
    db.execute(&format!(
        "ALTER TABLE {table} ADD COLUMN numbers int[] DEFAULT ARRAY[1,2]"
    ))
    .await
    .unwrap();
    let source = format!("SELECT numbers FROM {table} LIMIT 1");
    let outcome = db
        .execute_with_budget(&source, QueryBudget::INTERACTIVE)
        .await
        .unwrap();
    let arrays = plan(&profile, ExportSource::Sql(source), &opts, &outcome).unwrap();
    let mut rows = Vec::new();
    stream(&db, &arrays, &CancellationToken::new(), |row| {
        rows.push(row.to_vec());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(rows, [vec![CellValue::Text("{1,2}".into())]]);
    assert_eq!(rows, outcome.result_sets[0].rows);
    db.execute(&format!("DROP TABLE {table}; CREATE TABLE {table}(id int PRIMARY KEY, note text, __lazydb_row_version int)")).await.unwrap();
    assert!(ids(&db, &loaded).await.is_err());
    db.execute(&format!("DROP TABLE {table}")).await.unwrap();
}
