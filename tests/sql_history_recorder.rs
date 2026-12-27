use lazydb::{
    db::ErrorCategory,
    history::{HistoryRecorder, HistoryRecorderError},
    model::sql_history::{
        ExecutionHistory, HistoryExecutionStatus, HistoryResultCertainty, HistoryTransactionOutcome,
    },
    persistence::sql_history::HistoryStore,
};
use tempfile::TempDir;
use uuid::Uuid;

fn execution(id: Uuid) -> ExecutionHistory {
    ExecutionHistory {
        metadata_only: false,
        execution_id: id,
        operation_id: Uuid::new_v4(),
        transaction_id: Some(Uuid::new_v4()),
        sql: "UPDATE items SET active = true".into(),
        source_sql: None,
        error_category: None,
        status: HistoryExecutionStatus::Running,
        certainty: HistoryResultCertainty::Confirmed,
        transaction_outcome: HistoryTransactionOutcome::Pending,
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
async fn recorder_flushes_concurrent_events_and_keeps_completion_idempotent() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let recorder = HistoryRecorder::new(store.clone(), 8);
    let id = Uuid::new_v4();
    let transaction_id = execution(id).transaction_id.unwrap();
    let mut entry = execution(id);
    entry.transaction_id = Some(transaction_id);
    recorder.start(entry).await.unwrap();
    recorder
        .resolve_transaction(transaction_id, HistoryTransactionOutcome::RolledBack)
        .await
        .unwrap();

    let first = recorder.clone();
    let second = recorder.clone();
    let (first_result, second_result) = tokio::join!(
        first.finish(id, HistoryExecutionStatus::Succeeded, Some(2), None),
        second.finish(id, HistoryExecutionStatus::Succeeded, Some(2), None),
    );
    first_result.unwrap();
    second_result.unwrap();
    recorder.flush().await.unwrap();

    let saved = store.detail(id).await.unwrap().unwrap();
    assert_eq!(saved.status, HistoryExecutionStatus::Succeeded);
    assert_eq!(saved.affected_rows, Some(2));
    assert_eq!(
        saved.transaction_outcome,
        HistoryTransactionOutcome::RolledBack
    );
}

#[tokio::test]
async fn page_and_count_errors_survive_reopening_and_late_uncertain_completions() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("history.sqlite3");
    let recorder = HistoryRecorder::new(HistoryStore::open(&path).await.unwrap(), 8);
    let operation_id = Uuid::new_v4();
    let source = "SELECT * FROM items";
    let executions = [
        (Uuid::new_v4(), "*", ErrorCategory::Permission, 15),
        (Uuid::new_v4(), "COUNT(*)", ErrorCategory::Network, 27),
    ];
    for (id, columns, category, elapsed) in executions {
        let mut item = execution(id);
        item.operation_id = operation_id;
        item.sql = format!("SELECT {columns} FROM ({source}) AS t");
        item.source_sql = Some(source.into());
        recorder.start(item).await.unwrap();
        recorder
            .finish_error(
                id,
                HistoryExecutionStatus::Failed,
                HistoryResultCertainty::Confirmed,
                Some(elapsed),
                category,
            )
            .await
            .unwrap();
        recorder
            .finish_error(
                id,
                HistoryExecutionStatus::Interrupted,
                HistoryResultCertainty::Unknown,
                None,
                ErrorCategory::Internal,
            )
            .await
            .unwrap();
    }
    recorder.flush().await.unwrap();
    recorder.shutdown().await.unwrap();
    let store = HistoryStore::open(&path).await.unwrap();
    for (id, _, category, elapsed) in executions {
        let item = store.detail(id).await.unwrap().unwrap();
        assert_eq!(item.display_sql(), source);
        assert_eq!(item.status, HistoryExecutionStatus::Failed);
        assert_eq!(item.certainty, HistoryResultCertainty::Confirmed);
        assert_eq!(item.error_category, Some(category));
        assert_eq!(item.elapsed_millis, Some(elapsed));
    }
}

#[tokio::test]
async fn confirmed_success_clears_an_earlier_uncertain_error() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let recorder = HistoryRecorder::new(store.clone(), 8);
    let id = Uuid::new_v4();
    recorder.start(execution(id)).await.unwrap();
    recorder
        .finish_error(
            id,
            HistoryExecutionStatus::Failed,
            HistoryResultCertainty::Unknown,
            Some(3),
            ErrorCategory::Network,
        )
        .await
        .unwrap();
    recorder.flush().await.unwrap();
    let failed = store.detail(id).await.unwrap().unwrap();
    assert_eq!(failed.error_category, Some(ErrorCategory::Network));
    recorder
        .finish(id, HistoryExecutionStatus::Succeeded, Some(1), None)
        .await
        .unwrap();
    recorder
        .finish(id, HistoryExecutionStatus::Interrupted, None, None)
        .await
        .unwrap();
    recorder.flush().await.unwrap();
    let saved = store.detail(id).await.unwrap().unwrap();
    assert_eq!(saved.status, HistoryExecutionStatus::Succeeded);
    assert_eq!(saved.affected_rows, Some(1));
    assert_eq!(saved.error_category, None);
}

#[tokio::test]
async fn recorder_reports_shutdown_before_accepting_new_events() {
    let temp = TempDir::new().unwrap();
    let store = HistoryStore::open(temp.path().join("history.sqlite3"))
        .await
        .unwrap();
    let recorder = HistoryRecorder::new(store, 1);
    recorder.shutdown().await.unwrap();

    let error = recorder.start(execution(Uuid::new_v4())).await.unwrap_err();
    assert!(matches!(error, HistoryRecorderError::Closed));
}
