use std::{path::Path, time::Duration};

use sqlx::{
    QueryBuilder, Row, Sqlite, SqlitePool, sqlite::SqliteConnectOptions, sqlite::SqlitePoolOptions,
};
use thiserror::Error;
use uuid::Uuid;

use crate::db::ErrorCategory;
use crate::model::sql_history::{
    ExecutionHistory, HistoryExecutionStatus, HistoryLanguage, HistoryResultCertainty,
    HistoryTransactionOutcome, error_category_name,
};

mod retention;
pub use retention::{CleanupPreview, CleanupRequest, CleanupResult};

const SCHEMA: &str = include_str!("sql_history/schema_v1.sql");

#[derive(Debug, Error)]
pub enum HistoryStoreError {
    #[error("history changed during cleanup. Review the remaining rows and retry")]
    StaleCleanup,
    #[error("history database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("invalid history identifier: {0}")]
    InvalidId(String),
    #[error("invalid history enum value: {0}")]
    InvalidEnum(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryCursor {
    pub requested_at: i64,
    pub execution_id: Uuid,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryPageRequest {
    pub limit: u32,
    pub cursor: Option<HistoryCursor>,
    pub search: Option<String>,
    pub status: Option<HistoryExecutionStatus>,
    pub transaction_outcome: Option<HistoryTransactionOutcome>,
    /// Match a saved connection by identity, even after renaming or reconnecting.
    pub profile_id: Option<Uuid>,
    pub database: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryPage {
    pub items: Vec<ExecutionHistory>,
    pub next_cursor: Option<HistoryCursor>,
}

pub(crate) struct HistoryCompletion {
    pub execution_id: Uuid,
    pub status: HistoryExecutionStatus,
    pub certainty: HistoryResultCertainty,
    pub affected_rows: Option<u64>,
    pub returned_rows: Option<usize>,
    pub elapsed_millis: Option<u128>,
    pub error_category: Option<ErrorCategory>,
}

#[derive(Clone)]
pub struct HistoryStore {
    pool: SqlitePool,
}

impl HistoryStore {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, HistoryStoreError> {
        if let Some(parent) = path.as_ref().parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(sqlx::Error::Io)?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path.as_ref())
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        enable_wal(&pool).await?;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await?;
        initialize_schema(&pool).await?;
        Ok(Self { pool })
    }

    pub async fn insert(&self, mut history: ExecutionHistory) -> Result<(), HistoryStoreError> {
        if history.metadata_only {
            history.redact();
        }
        sqlx::query(
            "INSERT INTO history_executions
             (execution_id, operation_id, transaction_id, requested_at, sql, source_sql, status,
              certainty, transaction_outcome, affected_rows, returned_rows, elapsed_millis,
               profile_id, database_name, schema_name, language, mongo_command, error_category, record_kind)
              VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?)",
        )
        .bind(history.execution_id.to_string())
        .bind(history.operation_id.to_string())
        .bind(history.transaction_id.map(|id| id.to_string()))
        .bind(history.requested_at)
        .bind(history.sql)
        .bind(history.source_sql)
        .bind(status_name(history.status))
        .bind(certainty_name(history.certainty))
        .bind(transaction_outcome_name(history.transaction_outcome))
        .bind(history.affected_rows.map(|value| value as i64))
        .bind(history.returned_rows.map(|value| value as i64))
        .bind(history.elapsed_millis.map(|value| value as i64))
        .bind(history.profile_id.map(|value| value.to_string()))
        .bind(history.database)
        .bind(history.schema)
        .bind(language_name(history.language))
        .bind(
            history
                .error_category
                .filter(|_| history.language == HistoryLanguage::Sql)
                .map(error_category_name),
        )
        .bind(if history.metadata_only { "metadata" } else { "full" })
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn insert_mongo_summary(
        &self,
        history: &crate::model::sql_history::MongoCommandHistory,
    ) -> Result<(), HistoryStoreError> {
        let summary = format!(
            "{}{}",
            history.command_name,
            if history.redacted { " [redacted]" } else { "" }
        );
        sqlx::query("INSERT INTO history_executions (execution_id, operation_id, transaction_id, requested_at, sql, status, certainty, transaction_outcome, affected_rows, returned_rows, elapsed_millis, profile_id, database_name, schema_name, language, mongo_command) VALUES (?, ?, NULL, ?, ?, ?, ?, 'not_applicable', NULL, ?, ?, ?, ?, NULL, 'mongo', ?)")
            .bind(history.execution_id.to_string()).bind(history.execution_id.to_string())
            .bind(chrono::Utc::now().timestamp_millis()).bind(&summary)
            .bind(status_name(history.status)).bind(certainty_name(history.certainty))
            .bind(history.returned_documents.map(|n| n as i64)).bind(history.elapsed_millis.map(|n| n as i64))
            .bind(history.profile_id.to_string()).bind(&history.database).bind(summary)
            .execute(&self.pool).await?;
        Ok(())
    }

    pub async fn finish(
        &self,
        execution_id: Uuid,
        status: HistoryExecutionStatus,
        certainty: HistoryResultCertainty,
        affected_rows: Option<u64>,
        returned_rows: Option<usize>,
        elapsed_millis: Option<u128>,
    ) -> Result<(), HistoryStoreError> {
        self.finish_execution(HistoryCompletion {
            execution_id,
            status,
            certainty,
            affected_rows,
            returned_rows,
            elapsed_millis,
            error_category: None,
        })
        .await
    }

    pub(crate) async fn finish_execution(
        &self,
        completion: HistoryCompletion,
    ) -> Result<(), HistoryStoreError> {
        // Make the certainty check part of the same write so a late, uncertain
        // failure cannot replace a confirmed completion or add a stale error.
        sqlx::query(
            "UPDATE history_executions
             SET status = ?, certainty = ?, affected_rows = ?, returned_rows = ?, elapsed_millis = ?,
                 error_category = CASE WHEN language = 'sql' AND record_kind = 'full' THEN ? END
             WHERE execution_id = ?
               AND (? OR certainty <> 'confirmed' OR status IN ('queued', 'running'))",
        )
        .bind(status_name(completion.status))
        .bind(certainty_name(completion.certainty))
        .bind(completion.affected_rows.map(|value| value as i64))
        .bind(completion.returned_rows.map(|value| value as i64))
        .bind(completion.elapsed_millis.map(|value| value as i64))
        .bind(completion.error_category.map(error_category_name))
        .bind(completion.execution_id.to_string())
        .bind(completion.certainty == HistoryResultCertainty::Confirmed)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn finish_mongo_summary(
        &self,
        execution_id: Uuid,
        status: HistoryExecutionStatus,
        certainty: HistoryResultCertainty,
        returned_documents: Option<usize>,
        elapsed_millis: Option<u128>,
    ) -> Result<(), HistoryStoreError> {
        sqlx::query("UPDATE history_executions SET status = ?, certainty = ?, returned_rows = ?, elapsed_millis = ? WHERE execution_id = ? AND language = 'mongo'")
            .bind(status_name(status)).bind(certainty_name(certainty)).bind(returned_documents.map(|n| n as i64)).bind(elapsed_millis.map(|n| n as i64)).bind(execution_id.to_string()).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn resolve_transaction(
        &self,
        transaction_id: Uuid,
        outcome: HistoryTransactionOutcome,
    ) -> Result<(), HistoryStoreError> {
        sqlx::query(
            "UPDATE history_executions SET transaction_outcome = ?
             WHERE transaction_id = ? AND transaction_outcome IN ('pending', 'unknown')",
        )
        .bind(transaction_outcome_name(outcome))
        .bind(transaction_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn detail(
        &self,
        execution_id: Uuid,
    ) -> Result<Option<ExecutionHistory>, HistoryStoreError> {
        let row = sqlx::query(
            "SELECT execution_id, operation_id, transaction_id, sql, source_sql, status, certainty,
                    transaction_outcome, affected_rows, returned_rows, requested_at, elapsed_millis,
                    profile_id, database_name, schema_name, language, mongo_command, error_category, record_kind
             FROM history_executions WHERE execution_id = ?",
        )
        .bind(execution_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(row_to_history).transpose()
    }

    pub async fn page(
        &self,
        request: HistoryPageRequest,
    ) -> Result<HistoryPage, HistoryStoreError> {
        let limit = request.limit.clamp(1, 500) as usize;
        let cursor = request.cursor;
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT execution_id, operation_id, transaction_id, sql, source_sql, status, certainty,
             transaction_outcome, affected_rows, returned_rows, requested_at, elapsed_millis,
             profile_id, database_name, schema_name, language, mongo_command, error_category, record_kind FROM history_executions WHERE 1 = 1",
        );
        if let Some(search) = request.search {
            let literal = search
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            query
                .push(" AND record_kind = 'full' AND COALESCE(source_sql, sql) LIKE ")
                .push_bind(format!("%{literal}%"))
                .push(r" ESCAPE '\'");
        }
        if let Some(status) = request.status {
            query.push(" AND status = ").push_bind(status_name(status));
        }
        if let Some(outcome) = request.transaction_outcome {
            query
                .push(" AND transaction_outcome = ")
                .push_bind(transaction_outcome_name(outcome));
        }
        if let Some(profile_id) = request.profile_id {
            query
                .push(" AND profile_id = ")
                .push_bind(profile_id.to_string());
        }
        if let Some(database) = request.database {
            query.push(" AND database_name = ").push_bind(database);
        }
        if let Some(cursor) = cursor {
            query
                .push(" AND (requested_at < ")
                .push_bind(cursor.requested_at)
                .push(" OR (requested_at = ")
                .push_bind(cursor.requested_at)
                .push(" AND execution_id < ")
                .push_bind(cursor.execution_id.to_string())
                .push(")")
                .push(")");
        }
        // One lookahead row keeps the "more" hint accurate for full last pages.
        let mut rows = query
            .push(" ORDER BY requested_at DESC, execution_id DESC LIMIT ")
            .push_bind((limit + 1) as i64)
            .build()
            .fetch_all(&self.pool)
            .await?;
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        let items = rows
            .into_iter()
            .map(row_to_history)
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = items.last().filter(|_| has_more).map(|row| HistoryCursor {
            requested_at: row.requested_at,
            execution_id: row.execution_id,
        });
        Ok(HistoryPage { items, next_cursor })
    }
}

async fn enable_wal(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    // Simultaneous opens of a pre-WAL file can return SQLITE_BUSY immediately
    // when SQLite upgrades its lock, bypassing the configured busy timeout.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        match sqlx::query("PRAGMA journal_mode = WAL").execute(pool).await {
            Ok(_) => return Ok(()),
            Err(sqlx::Error::Database(error))
                if error.code().as_deref() == Some("5")
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn initialize_schema(pool: &SqlitePool) -> Result<(), HistoryStoreError> {
    // Reserve the writer before inspecting columns so concurrent startups
    // cannot both decide to add the same column.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(SCHEMA).execute(&mut *tx).await?;
    let columns = sqlx::query("PRAGMA table_info(history_executions)")
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|row| row.get::<String, _>("name"))
        .collect::<std::collections::HashSet<_>>();
    for (column, query) in [
        (
            "elapsed_millis",
            "ALTER TABLE history_executions ADD COLUMN elapsed_millis INTEGER",
        ),
        (
            "profile_id",
            "ALTER TABLE history_executions ADD COLUMN profile_id TEXT",
        ),
        (
            "database_name",
            "ALTER TABLE history_executions ADD COLUMN database_name TEXT",
        ),
        (
            "schema_name",
            "ALTER TABLE history_executions ADD COLUMN schema_name TEXT",
        ),
        (
            "language",
            "ALTER TABLE history_executions ADD COLUMN language TEXT NOT NULL DEFAULT 'sql'",
        ),
        (
            "mongo_command",
            "ALTER TABLE history_executions ADD COLUMN mongo_command TEXT",
        ),
        (
            "record_kind",
            "ALTER TABLE history_executions ADD COLUMN record_kind TEXT NOT NULL DEFAULT 'full'",
        ),
        (
            "source_sql",
            "ALTER TABLE history_executions ADD COLUMN source_sql TEXT",
        ),
        (
            "error_category",
            "ALTER TABLE history_executions ADD COLUMN error_category TEXT",
        ),
    ] {
        if !columns.contains(column) {
            sqlx::query(query).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

fn row_to_history(row: sqlx::sqlite::SqliteRow) -> Result<ExecutionHistory, HistoryStoreError> {
    let mut history = ExecutionHistory {
        metadata_only: row.try_get::<&str, _>("record_kind")? != "full",
        execution_id: parse_id(row.try_get("execution_id")?)?,
        operation_id: parse_id(row.try_get("operation_id")?)?,
        transaction_id: row
            .try_get::<Option<String>, _>("transaction_id")?
            .map(parse_id)
            .transpose()?,
        sql: row.try_get("sql")?,
        source_sql: row.try_get("source_sql")?,
        error_category: row
            .try_get::<Option<&str>, _>("error_category")?
            .and_then(parse_error_category),
        status: parse_status(row.try_get("status")?)?,
        certainty: parse_certainty(row.try_get("certainty")?)?,
        transaction_outcome: parse_transaction_outcome(row.try_get("transaction_outcome")?)?,
        affected_rows: row
            .try_get::<Option<i64>, _>("affected_rows")?
            .map(|value| value as u64),
        returned_rows: row
            .try_get::<Option<i64>, _>("returned_rows")?
            .map(|value| value as usize),
        requested_at: row.try_get("requested_at")?,
        elapsed_millis: row
            .try_get::<Option<i64>, _>("elapsed_millis")?
            .map(|value| value as u128),
        profile_id: row
            .try_get::<Option<String>, _>("profile_id")?
            .map(parse_id)
            .transpose()?,
        database: row.try_get("database_name")?,
        schema: row.try_get("schema_name")?,
        language: parse_language(row.try_get("language")?)?,
        mongo_command: row.try_get("mongo_command")?,
    };
    if history.metadata_only {
        history.redact();
    }
    Ok(history)
}

fn language_name(language: crate::model::sql_history::HistoryLanguage) -> &'static str {
    match language {
        crate::model::sql_history::HistoryLanguage::Sql => "sql",
        crate::model::sql_history::HistoryLanguage::Mongo => "mongo",
        crate::model::sql_history::HistoryLanguage::Rest => "rest",
    }
}

fn parse_language(
    value: String,
) -> Result<crate::model::sql_history::HistoryLanguage, HistoryStoreError> {
    match value.as_str() {
        "sql" => Ok(crate::model::sql_history::HistoryLanguage::Sql),
        "mongo" => Ok(crate::model::sql_history::HistoryLanguage::Mongo),
        "rest" => Ok(crate::model::sql_history::HistoryLanguage::Rest),
        _ => Err(HistoryStoreError::InvalidEnum(value)),
    }
}

fn parse_id(value: String) -> Result<Uuid, HistoryStoreError> {
    Uuid::parse_str(&value).map_err(|_| HistoryStoreError::InvalidId(value))
}

fn status_name(value: HistoryExecutionStatus) -> &'static str {
    match value {
        HistoryExecutionStatus::Queued => "queued",
        HistoryExecutionStatus::Running => "running",
        HistoryExecutionStatus::Succeeded => "succeeded",
        HistoryExecutionStatus::Failed => "failed",
        HistoryExecutionStatus::TimedOut => "timed_out",
        HistoryExecutionStatus::Cancelled => "cancelled",
        HistoryExecutionStatus::Interrupted => "interrupted",
        HistoryExecutionStatus::NotExecuted => "not_executed",
    }
}

fn certainty_name(value: HistoryResultCertainty) -> &'static str {
    match value {
        HistoryResultCertainty::Confirmed => "confirmed",
        HistoryResultCertainty::Unknown => "unknown",
    }
}

fn transaction_outcome_name(value: HistoryTransactionOutcome) -> &'static str {
    match value {
        HistoryTransactionOutcome::NotApplicable => "not_applicable",
        HistoryTransactionOutcome::Pending => "pending",
        HistoryTransactionOutcome::AutoCommitted => "auto_committed",
        HistoryTransactionOutcome::Committed => "committed",
        HistoryTransactionOutcome::RolledBack => "rolled_back",
        HistoryTransactionOutcome::RolledBackToSavepoint => "rolled_back_to_savepoint",
        HistoryTransactionOutcome::Unknown => "unknown",
    }
}

fn parse_status(value: String) -> Result<HistoryExecutionStatus, HistoryStoreError> {
    match value.as_str() {
        "queued" => Ok(HistoryExecutionStatus::Queued),
        "running" => Ok(HistoryExecutionStatus::Running),
        "succeeded" => Ok(HistoryExecutionStatus::Succeeded),
        "failed" => Ok(HistoryExecutionStatus::Failed),
        "timed_out" => Ok(HistoryExecutionStatus::TimedOut),
        "cancelled" => Ok(HistoryExecutionStatus::Cancelled),
        "interrupted" => Ok(HistoryExecutionStatus::Interrupted),
        "not_executed" => Ok(HistoryExecutionStatus::NotExecuted),
        _ => Err(HistoryStoreError::InvalidEnum(value)),
    }
}

fn parse_certainty(value: String) -> Result<HistoryResultCertainty, HistoryStoreError> {
    match value.as_str() {
        "confirmed" => Ok(HistoryResultCertainty::Confirmed),
        "unknown" => Ok(HistoryResultCertainty::Unknown),
        _ => Err(HistoryStoreError::InvalidEnum(value)),
    }
}

fn parse_transaction_outcome(
    value: String,
) -> Result<HistoryTransactionOutcome, HistoryStoreError> {
    match value.as_str() {
        "not_applicable" => Ok(HistoryTransactionOutcome::NotApplicable),
        "pending" => Ok(HistoryTransactionOutcome::Pending),
        "auto_committed" => Ok(HistoryTransactionOutcome::AutoCommitted),
        "committed" => Ok(HistoryTransactionOutcome::Committed),
        "rolled_back" => Ok(HistoryTransactionOutcome::RolledBack),
        "rolled_back_to_savepoint" => Ok(HistoryTransactionOutcome::RolledBackToSavepoint),
        "unknown" => Ok(HistoryTransactionOutcome::Unknown),
        _ => Err(HistoryStoreError::InvalidEnum(value)),
    }
}

fn parse_error_category(value: &str) -> Option<ErrorCategory> {
    Some(match value {
        "configuration" => ErrorCategory::Configuration,
        "authentication" => ErrorCategory::Authentication,
        "network" => ErrorCategory::Network,
        "permission" => ErrorCategory::Permission,
        "sql" => ErrorCategory::Sql,
        "constraint" => ErrorCategory::Constraint,
        "unsupported" => ErrorCategory::Unsupported,
        "cancelled" => ErrorCategory::Cancelled,
        "internal" => ErrorCategory::Internal,
        // Unknown or malformed categories must never become display text.
        _ => return None,
    })
}
