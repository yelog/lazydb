use lazydb::{
    model::sql_history::{
        ExecutionHistory, HistoryExecutionStatus, HistoryResultCertainty, HistoryTransactionOutcome,
    },
    persistence::sql_history::{HistoryPageRequest, HistoryStore},
};
use tempfile::TempDir;
use uuid::Uuid;

fn history(id: Uuid, sql: &str) -> ExecutionHistory {
    ExecutionHistory {
        metadata_only: false,
        execution_id: id,
        operation_id: Uuid::new_v4(),
        transaction_id: None,
        sql: sql.into(),
        source_sql: None,
        error_category: None,
        status: HistoryExecutionStatus::Running,
        certainty: HistoryResultCertainty::Confirmed,
        transaction_outcome: HistoryTransactionOutcome::NotApplicable,
        affected_rows: None,
        returned_rows: None,
        requested_at: 0,
        elapsed_millis: None,
        profile_id: None,
        database: None,
        schema: None,
        language: lazydb::model::sql_history::HistoryLanguage::Sql,
        mongo_command: None,
    }
}

#[tokio::test]
async fn store_round_trips_full_sql_and_updates_completion_idempotently() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let id = Uuid::new_v4();
    store
        .insert(history(id, "SELECT '完整的 SQL';"))
        .await
        .unwrap();
    store
        .finish(
            id,
            HistoryExecutionStatus::Succeeded,
            HistoryResultCertainty::Confirmed,
            Some(0),
            Some(1),
            Some(12),
        )
        .await
        .unwrap();
    store
        .finish(
            id,
            HistoryExecutionStatus::Succeeded,
            HistoryResultCertainty::Confirmed,
            Some(0),
            Some(1),
            Some(12),
        )
        .await
        .unwrap();

    let detail = store.detail(id).await.unwrap().unwrap();
    assert_eq!(detail.sql, "SELECT '完整的 SQL';");
    assert_eq!(detail.status, HistoryExecutionStatus::Succeeded);
    assert_eq!(detail.affected_rows, Some(0));
    assert_eq!(detail.returned_rows, Some(1));
    assert_eq!(detail.database, None);
}

#[tokio::test]
async fn mongo_history_stores_only_command_summary_and_survives_sql_history_paging() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let profile = Uuid::new_v4();
    store
        .insert_mongo_summary(&lazydb::model::sql_history::MongoCommandHistory {
            execution_id: id,
            profile_id: profile,
            database: "app".into(),
            command_name: "find".into(),
            status: HistoryExecutionStatus::Running,
            certainty: HistoryResultCertainty::Confirmed,
            returned_documents: None,
            elapsed_millis: None,
            redacted: false,
        })
        .await
        .unwrap();
    store
        .finish_mongo_summary(
            id,
            HistoryExecutionStatus::Succeeded,
            HistoryResultCertainty::Confirmed,
            Some(3),
            Some(9),
        )
        .await
        .unwrap();
    let detail = store.detail(id).await.unwrap().unwrap();
    assert_eq!(
        detail.language,
        lazydb::model::sql_history::HistoryLanguage::Mongo
    );
    assert_eq!(detail.mongo_command.as_deref(), Some("find"));
    assert_eq!(detail.source_sql, None);
    assert!(!detail.sql.contains("filter"));
    assert_eq!(detail.returned_rows, Some(3));
    let mut other = history(Uuid::new_v4(), "SELECT 'find'");
    other.profile_id = Some(Uuid::new_v4());
    other.database = Some("app".into());
    store.insert(other).await.unwrap();
    let page = store
        .page(HistoryPageRequest {
            limit: 10,
            cursor: None,
            search: Some("find".into()),
            status: None,
            transaction_outcome: None,
            profile_id: Some(profile),
            database: None,
        })
        .await
        .unwrap();
    assert_eq!(page.items, [detail]);
    assert!(page.next_cursor.is_none());
}

#[tokio::test]
async fn history_search_treats_like_metacharacters_and_backslashes_as_literal_text() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let expected = history(
        Uuid::new_v4(),
        r"SELECT '10%', 'C:\tmp\_a' FROM order_items",
    );
    store.insert(expected.clone()).await.unwrap();
    store
        .insert(history(
            Uuid::new_v4(),
            r"SELECT '100', 'C:\tmp\a' FROM orderXitems",
        ))
        .await
        .unwrap();
    for term in ["ORDER_items", "10%", r"C:\tmp\_a", r"\_"] {
        let page = store
            .page(HistoryPageRequest {
                limit: 10,
                cursor: None,
                search: Some(term.to_owned()),
                status: None,
                transaction_outcome: None,
                profile_id: None,
                database: None,
            })
            .await
            .unwrap();
        assert_eq!(
            page.items.as_slice(),
            std::slice::from_ref(&expected),
            "literal search for {term:?}"
        );
    }
}

#[tokio::test]
async fn page_uses_a_stable_cursor_when_timestamps_are_equal() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    for sql in ["one", "two", "three"] {
        store.insert(history(Uuid::new_v4(), sql)).await.unwrap();
    }

    let first = store
        .page(HistoryPageRequest {
            limit: 2,
            cursor: None,
            search: None,
            status: None,
            transaction_outcome: None,
            profile_id: None,
            database: None,
        })
        .await
        .unwrap();
    assert_eq!(first.items.len(), 2);
    assert!(first.next_cursor.is_some());

    let second = store
        .page(HistoryPageRequest {
            limit: 2,
            cursor: first.next_cursor,
            search: None,
            status: None,
            transaction_outcome: None,
            profile_id: None,
            database: None,
        })
        .await
        .unwrap();
    assert_eq!(second.items.len(), 1);
    assert!(second.next_cursor.is_none());
    assert!(first.items.iter().all(|item| {
        second
            .items
            .iter()
            .all(|other| other.execution_id != item.execution_id)
    }));
}

#[tokio::test]
async fn invalid_cursor_column_returns_an_error_and_keeps_the_row_for_repair() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("history.sqlite3");
    let store = HistoryStore::open(&path).await.unwrap();
    let id = Uuid::new_v4();
    store.insert(history(id, "SELECT 1")).await.unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let page = HistoryPageRequest {
        limit: 10,
        cursor: None,
        search: None,
        status: None,
        transaction_outcome: None,
        profile_id: None,
        database: None,
    };
    sqlx::query("UPDATE history_executions SET requested_at = 'invalid'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(store.page(page.clone()).await.is_err());
    sqlx::query("UPDATE history_executions SET requested_at = 42")
        .execute(&pool)
        .await
        .unwrap();
    let restored = store.page(page).await.unwrap();
    assert!(restored.next_cursor.is_none());
    assert_eq!(restored.items[0].execution_id, id);
    assert_eq!(restored.items[0].sql, "SELECT 1");
}

#[tokio::test]
async fn opening_an_older_history_schema_adds_new_summary_columns() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("history.sqlite3");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    sqlx::query(include_str!("../src/persistence/sql_history/schema_v1.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE history_executions DROP COLUMN record_kind")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE history_executions DROP COLUMN elapsed_millis")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE history_executions DROP COLUMN source_sql")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE history_executions DROP COLUMN error_category")
        .execute(&pool)
        .await
        .unwrap();
    let old_id = Uuid::new_v4();
    let old_sql = "SELECT * FROM (SELECT 1) AS __lazydb_page LIMIT 11 OFFSET 0";
    sqlx::query(
        "INSERT INTO history_executions
         (execution_id, operation_id, requested_at, sql, status, certainty, transaction_outcome)
         VALUES (?, ?, 0, ?, 'succeeded', 'confirmed', 'not_applicable')",
    )
    .bind(old_id.to_string())
    .bind(Uuid::new_v4().to_string())
    .bind(old_sql)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let (store, reader) =
        tokio::try_join!(HistoryStore::open(&path), HistoryStore::open(&path)).unwrap();
    let old = reader.detail(old_id).await.unwrap().unwrap();
    assert_eq!(old.source_sql, None);
    assert_eq!(old.error_category, None);
    assert_eq!(old.display_sql(), old_sql);
    assert!(!old.metadata_only);
    let id = Uuid::new_v4();
    let mut new = history(id, old_sql);
    new.source_sql = Some("SELECT 1;".into());
    new.status = HistoryExecutionStatus::Failed;
    new.error_category = Some(lazydb::db::ErrorCategory::Permission);
    store.insert(new.clone()).await.unwrap();
    let detail = reader.detail(id).await.unwrap().unwrap();
    assert_eq!(detail, new);
    assert_eq!(detail.display_sql(), "SELECT 1;");
    assert_eq!(detail.elapsed_millis, None);
    assert_eq!(detail.profile_id, None);
    assert_eq!(detail.database, None);
    assert_eq!(detail.schema, None);
}

#[tokio::test]
async fn page_filters_by_status_transaction_outcome_and_database() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let mut success = history(Uuid::new_v4(), "SELECT success");
    success.status = HistoryExecutionStatus::Succeeded;
    success.transaction_outcome = HistoryTransactionOutcome::Committed;
    success.database = Some("app".into());
    let mut failure = history(Uuid::new_v4(), "SELECT failure");
    failure.status = HistoryExecutionStatus::Failed;
    failure.transaction_outcome = HistoryTransactionOutcome::Unknown;
    failure.database = Some("audit".into());
    store.insert(success.clone()).await.unwrap();
    store.insert(failure).await.unwrap();

    let page = store
        .page(HistoryPageRequest {
            limit: 10,
            cursor: None,
            search: None,
            status: Some(HistoryExecutionStatus::Succeeded),
            transaction_outcome: Some(HistoryTransactionOutcome::Committed),
            profile_id: None,
            database: Some("app".into()),
        })
        .await
        .unwrap();
    assert_eq!(page.items, vec![success]);
}

#[tokio::test]
async fn profile_filter_applies_before_paging_and_combines_with_other_filters() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let profile = Uuid::new_v4();
    let other = Uuid::new_v4();
    // Equal timestamps, same database and overlapping targets on every page.
    // The two matching entries contain the search text only in their source.
    for n in 1..=9 {
        let mut item = history(Uuid::from_u128(n), "SELECT 1");
        item.source_sql = Some("SELECT * FROM orders_2025".into());
        item.profile_id = Some(profile);
        item.database = Some("app".into());
        item.status = HistoryExecutionStatus::Succeeded;
        item.transaction_outcome = HistoryTransactionOutcome::Committed;
        match n {
            1 | 4 => {}
            2 | 8 => item.profile_id = Some(other),
            3 => item.profile_id = None, // Legacy entry, no profile information.
            5 => item.source_sql = Some("SELECT * FROM ordersX2025".into()),
            6 => item.status = HistoryExecutionStatus::Failed,
            7 => item.transaction_outcome = HistoryTransactionOutcome::RolledBack,
            9 => item.database = Some("audit".into()),
            _ => unreachable!(),
        }
        store.insert(item).await.unwrap();
    }
    let mut request = HistoryPageRequest {
        limit: 1,
        cursor: None,
        search: Some("orders_2025".into()),
        status: Some(HistoryExecutionStatus::Succeeded),
        transaction_outcome: Some(HistoryTransactionOutcome::Committed),
        profile_id: Some(profile),
        database: Some("app".into()),
    };
    let first = store.page(request.clone()).await.unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].execution_id, Uuid::from_u128(4));
    assert!(first.next_cursor.is_some());
    request.cursor = first.next_cursor;
    let second = store.page(request.clone()).await.unwrap();
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].execution_id, Uuid::from_u128(1));
    assert!(second.next_cursor.is_none());

    request.cursor = None;
    request.limit = 10;
    request.profile_id = None;
    let all = store.page(request).await.unwrap();
    assert_eq!(all.items.len(), 5);
    assert!(all.items.iter().any(|item| item.profile_id.is_none()));
    assert!(all.next_cursor.is_none());
}

#[tokio::test]
async fn metadata_only_redacts_before_storage_and_excludes_text_search() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let marker = "PRIVACY_METADATA_MARKER_18247";
    let mut row = history(Uuid::new_v4(), marker);
    let id = row.execution_id;
    let profile = Uuid::new_v4();
    row.profile_id = Some(profile);
    row.metadata_only = true;
    row.source_sql = Some(marker.into());
    row.database = Some(marker.into());
    row.schema = Some(marker.into());
    row.error_category = Some(lazydb::db::ErrorCategory::Constraint);
    store.insert(row).await.unwrap();
    let result = store.detail(id).await.unwrap().unwrap();
    assert!(result.metadata_only && result.sql.is_empty() && result.display_sql().is_empty());
    assert_eq!(result.database, None);
    assert_eq!(result.schema, None);
    assert_eq!(result.source_sql, None);
    assert_eq!(result.error_category, None);
    let mut request = HistoryPageRequest {
        limit: 10,
        cursor: None,
        search: None,
        status: None,
        transaction_outcome: None,
        profile_id: Some(profile),
        database: None,
    };
    assert_eq!(store.page(request.clone()).await.unwrap().items, [result]);
    request.search = Some(marker.into());
    assert!(store.page(request).await.unwrap().items.is_empty());
    for file in std::fs::read_dir(temp.path()).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        assert!(
            !bytes
                .windows(marker.len())
                .any(|window| window == marker.as_bytes())
        );
    }
}

#[tokio::test]
async fn retention_protects_entire_transactions_and_rechecks_before_delete() {
    use lazydb::persistence::sql_history::{CleanupRequest, CleanupResult};
    use std::num::NonZeroU32;
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let mut old = history(Uuid::new_v4(), "old");
    old.status = HistoryExecutionStatus::Succeeded;
    old.transaction_id = Some(Uuid::new_v4());
    old.transaction_outcome = HistoryTransactionOutcome::Committed;
    store.insert(old.clone()).await.unwrap();
    let mut recent = old.clone();
    recent.execution_id = Uuid::new_v4();
    recent.requested_at = 86_400_000;
    store.insert(recent.clone()).await.unwrap();
    let days = NonZeroU32::new(1);
    let mut uncertain = old.clone();
    uncertain.execution_id = Uuid::new_v4();
    uncertain.transaction_id = None;
    uncertain.certainty = HistoryResultCertainty::Unknown;
    store.insert(uncertain.clone()).await.unwrap();
    let mut pending = old.clone();
    pending.execution_id = Uuid::new_v4();
    pending.transaction_id = Some(Uuid::new_v4());
    pending.transaction_outcome = HistoryTransactionOutcome::Pending;
    store.insert(pending.clone()).await.unwrap();
    store
        .insert(history(Uuid::new_v4(), "running"))
        .await
        .unwrap();
    for lang in [
        lazydb::model::sql_history::HistoryLanguage::Rest,
        lazydb::model::sql_history::HistoryLanguage::Mongo,
    ] {
        let mut other = old.clone();
        other.execution_id = Uuid::new_v4();
        other.transaction_id = None;
        other.language = lang;
        store.insert(other).await.unwrap();
    }
    assert_eq!(
        store
            .preview_cleanup(172_800_000, days)
            .await
            .unwrap()
            .count,
        0
    );
    let plan = store.preview_cleanup(172_800_001, days).await.unwrap();
    assert_eq!(
        (plan.count, plan.oldest, plan.newest),
        (2, Some(0), Some(86_400_000))
    );
    let mut late = old.clone();
    late.execution_id = Uuid::new_v4();
    late.status = HistoryExecutionStatus::Running;
    store.insert(late.clone()).await.unwrap();
    assert!(store.cleanup(CleanupRequest::Confirm(plan)).await.is_err());
    assert!(store.detail(old.execution_id).await.unwrap().is_some());
    store
        .finish(
            late.execution_id,
            HistoryExecutionStatus::Succeeded,
            HistoryResultCertainty::Confirmed,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let CleanupResult::Review(plan) = store
        .cleanup(CleanupRequest::Startup(NonZeroU32::new(7)))
        .await
        .unwrap()
    else {
        panic!("new policy needs confirmation")
    };
    assert_eq!(plan.count, 3);
    assert_eq!(
        store.cleanup(CleanupRequest::Confirm(plan)).await.unwrap(),
        CleanupResult::Removed(3)
    );
    assert!(store.detail(old.execution_id).await.unwrap().is_none());
    assert!(store.detail(recent.execution_id).await.unwrap().is_none());
    assert!(
        store
            .detail(uncertain.execution_id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(store.detail(pending.execution_id).await.unwrap().is_some());
    assert_eq!(
        store
            .cleanup(CleanupRequest::Startup(NonZeroU32::new(7)))
            .await
            .unwrap(),
        CleanupResult::Removed(0)
    );
    assert!(matches!(
        store.cleanup(CleanupRequest::Startup(days)).await.unwrap(),
        CleanupResult::Review(_)
    ));
}
