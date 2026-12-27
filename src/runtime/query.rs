//! Automatic console requests. Each task owns its cancellation state, including
//! both statements of a last-page request. Manual transactions use their worker.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak, atomic::AtomicBool},
};

use tokio::sync::Mutex;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    ActiveConnection, ConnectionKey, Runtime, active_database_for_target,
    authorize_profile_execution, count_from_outcome, duckdb::DuckDbSessions, query_error_certainty,
};
use crate::{
    action::Action,
    db::{
        DatabaseConnection, DatabaseError, ErrorCategory,
        duckdb::DuckDbOperationHandle,
        query::{QueryBudget, QueryOptions, QueryOutcome, QueryStream},
    },
    history::HistoryRecorder,
    model::{
        execution_target::ExecutionTarget,
        pagination::{PageRequest, ResultPagination},
        sql_history::{
            ExecutionHistory, HistoryExecutionStatus as Status, HistoryLanguage,
            HistoryResultCertainty as Certainty,
        },
        workspace::{ConnectionIdentity, QueryInterruption},
    },
    sql::{self, DerivedQueryError, PaginatedSql, SqlDialect},
};

impl QueryInterruption {
    fn history(self) -> (Status, Certainty) {
        match self {
            Self::NotSent => (Status::NotExecuted, Certainty::Confirmed),
            Self::Stopped => (Status::Cancelled, Certainty::Confirmed),
            Self::Completed => (Status::Succeeded, Certainty::Confirmed),
            Self::Failed => (Status::Failed, Certainty::Confirmed),
            Self::OutcomeUnknown => (Status::Cancelled, Certainty::Unknown),
        }
    }
}

fn interruption(
    kind: crate::profile::DatabaseKind,
    error: &DatabaseError,
) -> Option<QueryInterruption> {
    if error.category != ErrorCategory::Cancelled {
        return None;
    }
    Some(match (kind, error.code.as_deref()) {
        (_, Some("not_sent")) => QueryInterruption::NotSent,
        (crate::profile::DatabaseKind::BigQuery, Some("job_completed")) => {
            QueryInterruption::Completed
        }
        (crate::profile::DatabaseKind::BigQuery, Some("job_failed")) => QueryInterruption::Failed,
        (crate::profile::DatabaseKind::BigQuery, Some("job_stopped" | "stopped")) => {
            QueryInterruption::Stopped
        }
        // Dropping a client future does not establish what happened on the server.
        _ => QueryInterruption::OutcomeUnknown,
    })
}

enum DriverCancellation {
    Cooperative,
    DropFuture,
    DuckDb(DuckDbOperationHandle),
}

pub(super) struct QueryControl {
    pub(super) connection: ConnectionIdentity,
    pub(super) console_id: Uuid,
    pub(super) token: CancellationToken,
    driver: StdMutex<DriverCancellation>,
    operation_id: Uuid,
    stream: OnceLock<QueryStream>,
}

struct PageFailure {
    message: String,
    category: ErrorCategory,
    resolution: Option<QueryInterruption>,
}

impl From<String> for PageFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            category: ErrorCategory::Internal,
            resolution: None,
        }
    }
}

impl PageFailure {
    fn from_driver(database: &DatabaseConnection, error: &DatabaseError) -> Self {
        Self {
            message: error.output_message(),
            category: error.category,
            resolution: interruption(database.kind(), error),
        }
    }
}

fn page_status<T>(result: &Result<T, PageFailure>) -> (Status, Certainty) {
    match result {
        Ok(_) => (Status::Succeeded, Certainty::Confirmed),
        Err(failure) => failure
            .resolution
            .map(QueryInterruption::history)
            .unwrap_or((Status::Failed, Certainty::Confirmed)),
    }
}

impl QueryControl {
    fn new(connection: ConnectionIdentity, console_id: Uuid) -> Arc<Self> {
        Arc::new(Self {
            connection,
            console_id,
            token: CancellationToken::new(),
            driver: StdMutex::new(DriverCancellation::Cooperative),
            operation_id: Uuid::new_v4(),
            stream: OnceLock::new(),
        })
    }

    pub(super) fn cancel(&self) {
        self.token.cancel();
        if let DriverCancellation::DuckDb(operation) =
            &*self.driver.lock().expect("query driver mutex poisoned")
        {
            operation.cancel();
        }
    }

    pub(super) fn disconnect(&self) {
        // Ordinary drivers finish in-flight work when closing their pool.
        // Preserve active writes while interrupting DuckDB and BigQuery.
        if !matches!(
            *self.driver.lock().expect("query driver mutex poisoned"),
            DriverCancellation::DropFuture
        ) {
            self.cancel();
        }
    }

    pub(super) fn duckdb_operation(&self) -> Option<DuckDbOperationHandle> {
        match &*self.driver.lock().expect("query driver mutex poisoned") {
            DriverCancellation::DuckDb(operation) => Some(operation.clone()),
            _ => None,
        }
    }

    async fn execute(
        self: &Arc<Self>,
        database: &DatabaseConnection,
        sql: &str,
        visible_rows: usize,
    ) -> Result<QueryOutcome, DatabaseError> {
        if self.token.is_cancelled() {
            return Err(DatabaseError {
                code: Some("not_sent".into()),
                message: "Cancelled before dispatch".into(),
                ..cancelled()
            });
        }
        let budget = QueryBudget::INTERACTIVE;
        match database {
            DatabaseConnection::BigQuery(adapter) => {
                adapter
                    .execute_cancellable_with_budget(sql, budget, self.token.clone())
                    .await
            }
            DatabaseConnection::DuckDb(_) => {
                let control = Arc::clone(self);
                let query = database.execute_with_budget_cancellable(
                    sql,
                    budget,
                    self.operation_id,
                    Arc::new(AtomicBool::new(self.token.is_cancelled())),
                    move |operation| {
                        // Cancellation can arrive while waiting for the console
                        // lease or the operation gate, before a handle exists.
                        let mut driver =
                            control.driver.lock().expect("query driver mutex poisoned");
                        if control.token.is_cancelled() {
                            operation.cancel();
                        }
                        *driver = DriverCancellation::DuckDb(operation);
                    },
                );
                tokio::pin!(query);
                let result = tokio::select! {
                    biased;
                    _ = self.token.cancelled() => {
                        // A transaction may still hold the operation gate. Drop
                        // a queued future, but await any running native worker.
                        if self.duckdb_operation().is_some() {
                            query.await
                        } else {
                            Err(cancelled())
                        }
                    },
                    result = &mut query => result,
                };
                *self.driver.lock().expect("query driver mutex poisoned") =
                    DriverCancellation::Cooperative;
                result
            }
            _ => {
                *self.driver.lock().expect("query driver mutex poisoned") =
                    DriverCancellation::DropFuture;
                // COUNT for a last-page jump is a separate statement. Its one
                // row and the page lookahead must never appear in the grid.
                let stream = (visible_rows > 0
                    && matches!(
                        database,
                        DatabaseConnection::Postgres(_)
                            | DatabaseConnection::Sqlite(_)
                            | DatabaseConnection::MySql(_)
                            | DatabaseConnection::MariaDb(_)
                            | DatabaseConnection::TiDb(_)
                    ))
                .then(|| {
                    self.stream
                        .get_or_init(|| QueryStream::new(visible_rows))
                        .clone()
                });
                // Only drop the driver future. Keep the task alive to finalize
                // history, even when the history queue is temporarily full.
                tokio::select! {
                    biased;
                    // A definitive response takes precedence over a concurrent stop request.
                    result = database.execute_with_budget(sql, QueryOptions { budget, stream }) => result,
                    _ = self.token.cancelled() => Err(cancelled()),
                }
            }
        }
    }

    async fn start_history<'a>(
        &self,
        recorder: Option<&'a HistoryRecorder>,
        target: &ExecutionTarget,
        sql: &str,
        source_sql: Option<&str>,
        language: HistoryLanguage,
    ) -> Option<(&'a HistoryRecorder, Uuid)> {
        let recorder = recorder?;
        let history = ExecutionHistory::running(
            self.operation_id,
            None,
            target,
            sql.to_owned(),
            source_sql.map(str::to_owned),
            language,
        );
        let execution_id = history.execution_id;
        let _ = recorder.start(history).await;
        Some((recorder, execution_id))
    }

    async fn finish_history(
        history: Option<(&HistoryRecorder, Uuid)>,
        status: Status,
        certainty: Certainty,
        affected: Option<u64>,
        returned: Option<usize>,
        elapsed: Option<u128>,
        error: Option<ErrorCategory>,
    ) {
        if let Some((recorder, execution_id)) = history {
            if status == Status::Failed
                && let Some(category) = error
            {
                let _ = recorder
                    .finish_error(execution_id, status, certainty, elapsed, category)
                    .await;
                return;
            }
            // A cancellation request may race with an already definitive reply.
            // Use the observed outcome, never overwrite success based on the token.
            let _ = recorder
                .finish_with_certainty(execution_id, status, certainty, affected, returned, elapsed)
                .await;
        }
    }

    async fn page(
        self: &Arc<Self>,
        database: &DatabaseConnection,
        target: &ExecutionTarget,
        history: Option<(&HistoryRecorder, &str)>,
        mut page: PageRequest,
        build: impl Fn(PageRequest) -> Result<PaginatedSql, DerivedQueryError>,
    ) -> Result<(QueryOutcome, ResultPagination), PageFailure> {
        let (recorder, source_sql) = history.unzip();
        let mut query = build(page).map_err(|error| error.0)?;
        let total = if page.resolve_total {
            let history = self
                .start_history(
                    recorder,
                    target,
                    &query.count_sql,
                    source_sql,
                    HistoryLanguage::Sql,
                )
                .await;
            let started = std::time::Instant::now();
            let result = self.execute(database, &query.count_sql, 0).await;
            let count = match &result {
                Ok(outcome) => {
                    count_from_outcome(outcome).map_err(|error| PageFailure::from(error.0))
                }
                Err(error) => Err(PageFailure::from_driver(database, error)),
            };
            let (status, certainty) = page_status(&count);
            Self::finish_history(
                history,
                status,
                certainty,
                None,
                result
                    .as_ref()
                    .ok()
                    .filter(|_| count.is_ok())
                    .map(|outcome| outcome.stats.row_count),
                result
                    .as_ref()
                    .ok()
                    .map(|outcome| outcome.stats.total().as_millis())
                    .or_else(|| Some(started.elapsed().as_millis())),
                count.as_ref().err().map(|e| e.category),
            )
            .await;
            let total = count?;
            if self.token.is_cancelled() {
                return Err(PageFailure {
                    message: "Page request cancelled before dispatch".into(),
                    category: ErrorCategory::Cancelled,
                    resolution: Some(QueryInterruption::NotSent),
                });
            }
            page.offset = ResultPagination::last_offset(page.size, total);
            query = build(page).map_err(|error| error.0)?;
            Some(total)
        } else {
            None
        };
        let history = self
            .start_history(
                recorder,
                target,
                &query.page_sql,
                source_sql,
                HistoryLanguage::Sql,
            )
            .await;
        let started = std::time::Instant::now();
        let result = self
            .execute(database, &query.page_sql, page.size.get())
            .await;
        let result = result.map_err(|error| PageFailure::from_driver(database, &error));
        let (status, certainty) = page_status(&result);
        Self::finish_history(
            history,
            status,
            certainty,
            None,
            result.as_ref().ok().map(|outcome| outcome.stats.row_count),
            result
                .as_ref()
                .ok()
                .map(|outcome| outcome.stats.total().as_millis())
                .or_else(|| Some(started.elapsed().as_millis())),
            result.as_ref().err().map(|e| e.category),
        )
        .await;
        let mut outcome = result?;
        let pagination = ResultPagination::from_query(page, &mut outcome, total);
        Ok((outcome, pagination))
    }
}

impl Runtime {
    pub(super) fn register_query(
        &mut self,
        key: (Uuid, u64),
        connection: ConnectionIdentity,
        console_id: Uuid,
    ) -> Arc<QueryControl> {
        let control = QueryControl::new(connection, console_id);
        self.query_controls.insert(key, Arc::downgrade(&control));
        control
    }

    pub(super) fn query_control(&self, key: (Uuid, u64)) -> Option<Arc<QueryControl>> {
        self.query_controls.get(&key).and_then(Weak::upgrade)
    }

    pub(super) fn poll_query_preview(&self, app: &mut crate::app::App) -> bool {
        let Some(key @ (tab_id, generation, connection)) = app.preview_query_key() else {
            return false;
        };
        let Some(control) = self.query_control((tab_id, generation)) else {
            return false;
        };
        control.connection == connection
            && !control.token.is_cancelled()
            && control
                .stream
                .get()
                .is_some_and(|stream| app.update_query_preview(key, stream))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_query(
        &mut self,
        history_mode: crate::config::SqlHistoryMode,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        generation: u64,
        console_id: Uuid,
        sql: String,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let recorder = self
            .history_recorder
            .as_ref()
            .and_then(|r| r.for_sql(history_mode));
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let profiles = Arc::clone(&self.registry);
        let control = self.register_query((tab_id, generation), expected, console_id);
        let task = tokio::spawn(async move {
            let native_rest = profiles
                .lock()
                .await
                .profiles
                .get(&target.profile_id)
                .is_some_and(|profile| profile.kind.is_search_rest());
            let language = if native_rest {
                HistoryLanguage::Rest
            } else {
                HistoryLanguage::Sql
            };
            let history = control
                .start_history(recorder.as_ref(), &target, &sql, None, language)
                .await;
            let started = std::time::Instant::now();
            let database =
                match console_database(connection, duckdb_sessions, &control, &target).await {
                    Ok(database) => database,
                    Err(message) => {
                        QueryControl::finish_history(
                            history,
                            Status::Failed,
                            Certainty::Confirmed,
                            None,
                            None,
                            Some(started.elapsed().as_millis()),
                            (!native_rest).then_some(ErrorCategory::Configuration),
                        )
                        .await;
                        drop(control);
                        let _ = sender.send(Action::QueryFailed {
                            tab_id,
                            generation,
                            connection: expected,
                            message,
                        });
                        return;
                    }
                };
            let is_bigquery = matches!(database, DatabaseConnection::BigQuery(_));
            let authorization = if database.kind().is_search_rest() || is_bigquery {
                let current = profiles.lock().await;
                authorize_profile_execution(
                    current.profiles.get(&target.profile_id),
                    database.kind(),
                    &sql,
                )
            } else {
                Ok(())
            };
            let result = match authorization {
                Err(error) => Err(error),
                Ok(()) => {
                    control
                        .execute(&database, &sql, QueryBudget::INTERACTIVE.max_rows)
                        .await
                }
            };
            let action = match result {
                Ok(outcome) => {
                    let status = if outcome.stats.response_error.is_some() {
                        Status::Failed
                    } else {
                        Status::Succeeded
                    };
                    QueryControl::finish_history(
                        history,
                        status,
                        Certainty::Confirmed,
                        Some(
                            outcome
                                .result_sets
                                .iter()
                                .map(|set| set.affected_rows)
                                .sum(),
                        ),
                        Some(outcome.stats.fetched_row_count),
                        Some(outcome.stats.total().as_millis()),
                        None,
                    )
                    .await;
                    Action::QueryFinished {
                        tab_id,
                        generation,
                        connection: expected,
                        outcome,
                    }
                }
                Err(error) => {
                    let resolution = interruption(database.kind(), &error);
                    let (status, certainty) = resolution
                        .map(QueryInterruption::history)
                        .unwrap_or_else(|| {
                            (
                                Status::Failed,
                                query_error_certainty(database.kind(), &sql, &error),
                            )
                        });
                    QueryControl::finish_history(
                        history,
                        status,
                        certainty,
                        None,
                        None,
                        Some(started.elapsed().as_millis()),
                        (!native_rest).then_some(error.category),
                    )
                    .await;
                    let message = error.output_message();
                    if let Some(resolution) = resolution.or_else(|| {
                        (certainty == Certainty::Unknown)
                            .then_some(QueryInterruption::OutcomeUnknown)
                    }) {
                        Action::QueryCancellationCompleted {
                            tab_id,
                            generation,
                            connection: expected,
                            message,
                            resolution,
                        }
                    } else {
                        Action::QueryFailed {
                            tab_id,
                            generation,
                            connection: expected,
                            message,
                        }
                    }
                }
            };
            drop(control);
            let _ = sender.send(action);
        });
        self.query_tasks.insert((tab_id, generation), task);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_query_page(
        &mut self,
        history_mode: crate::config::SqlHistoryMode,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        generation: u64,
        console_id: Uuid,
        source_sql: String,
        dialect: SqlDialect,
        page: PageRequest,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let recorder = self
            .history_recorder
            .as_ref()
            .and_then(|r| r.for_sql(history_mode));
        let control = self.register_query((tab_id, generation), expected, console_id);
        let task = tokio::spawn(async move {
            let result =
                match console_database(connection, duckdb_sessions, &control, &target).await {
                    Err(message) => Err(PageFailure::from(message)),
                    Ok(database) => {
                        let history = recorder.as_ref().map(|r| (r, source_sql.as_str()));
                        control
                            .page(&database, &target, history, page, |page| {
                                sql::build_paginated_query(&source_sql, dialect, page)
                            })
                            .await
                    }
                };
            drop(control);
            let _ = sender.send(match result {
                Ok((outcome, pagination)) => Action::QueryPageFinished {
                    tab_id,
                    generation,
                    connection: expected,
                    outcome,
                    pagination,
                },
                Err(PageFailure {
                    message,
                    resolution: Some(resolution),
                    ..
                }) => Action::QueryCancellationCompleted {
                    tab_id,
                    generation,
                    connection: expected,
                    message,
                    resolution,
                },
                Err(PageFailure { message, .. }) => Action::QueryPageFailed {
                    tab_id,
                    generation,
                    connection: expected,
                    message,
                },
            });
        });
        self.query_tasks.insert((tab_id, generation), task);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_derived_query(
        &mut self,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        source_generation: u64,
        derived_generation: u64,
        sql: String,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let control = self.register_query((tab_id, derived_generation), expected, console_id);
        let task = tokio::spawn(async move {
            let result =
                match console_database(connection, duckdb_sessions, &control, &target).await {
                    Err(message) => Err(message),
                    Ok(database) => control
                        .execute(&database, &sql, QueryBudget::INTERACTIVE.max_rows)
                        .await
                        .map_err(|error| error.to_string()),
                };
            drop(control);
            let _ = sender.send(match result {
                Ok(outcome) => Action::DerivedQueryFinished {
                    tab_id,
                    source_generation,
                    derived_generation,
                    connection: expected,
                    target,
                    outcome,
                },
                Err(message) => Action::DerivedQueryFailed {
                    tab_id,
                    source_generation,
                    derived_generation,
                    connection: expected,
                    target,
                    message,
                },
            });
        });
        self.query_tasks.insert((tab_id, derived_generation), task);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_derived_query_page(
        &mut self,
        expected: ConnectionIdentity,
        target: ExecutionTarget,
        tab_id: Uuid,
        console_id: Uuid,
        source_generation: u64,
        derived_generation: u64,
        source_sql: String,
        where_clause: String,
        order_by_clause: String,
        dialect: SqlDialect,
        page: PageRequest,
    ) {
        let sender = self.event_sender.clone();
        let connection = Arc::clone(&self.connection);
        let duckdb_sessions = Arc::clone(&self.duckdb_sessions);
        let control = self.register_query((tab_id, derived_generation), expected, console_id);
        let task = tokio::spawn(async move {
            let result =
                match console_database(connection, duckdb_sessions, &control, &target).await {
                    Err(message) => Err(message),
                    Ok(database) => control
                        .page(&database, &target, None, page, |page| {
                            sql::build_derived_paginated_query(
                                &source_sql,
                                &where_clause,
                                &order_by_clause,
                                dialect,
                                page,
                            )
                        })
                        .await
                        .map_err(|failure| failure.message),
                };
            drop(control);
            let _ = sender.send(match result {
                Ok((outcome, pagination)) => Action::DerivedQueryPageFinished {
                    tab_id,
                    source_generation,
                    derived_generation,
                    connection: expected,
                    target,
                    outcome,
                    pagination,
                },
                Err(message) => Action::DerivedQueryPageFailed {
                    tab_id,
                    source_generation,
                    derived_generation,
                    connection: expected,
                    target,
                    message,
                },
            });
        });
        self.query_tasks.insert((tab_id, derived_generation), task);
    }
}

fn cancelled() -> DatabaseError {
    DatabaseError {
        category: ErrorCategory::Cancelled,
        code: Some("cancelled".into()),
        message: "Local wait stopped after a cancellation request".into(),
        diagnostic: None,
    }
}

async fn console_database(
    connection: Arc<Mutex<HashMap<ConnectionKey, ActiveConnection>>>,
    sessions: Arc<Mutex<DuckDbSessions>>,
    control: &QueryControl,
    target: &ExecutionTarget,
) -> Result<DatabaseConnection, String> {
    let database = active_database_for_target(connection, control.connection, target)
        .await
        .ok_or("Active connection does not match the execution target")?;
    if !matches!(database, DatabaseConnection::DuckDb(_)) {
        return Ok(database);
    }
    let mut sessions = sessions.lock().await;
    if control.token.is_cancelled() {
        return Err("Query cancelled".into());
    }
    sessions
        .console_session(
            control.connection,
            target.clone(),
            control.console_id,
            database,
        )
        .map_err(|error| error.output_message())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn cancellation_history_matches_final_driver_evidence() {
        use crate::profile::DatabaseKind;
        for (code, resolution, expected) in [
            (
                "job_completed",
                QueryInterruption::Completed,
                (Status::Succeeded, Certainty::Confirmed),
            ),
            (
                "job_stopped",
                QueryInterruption::Stopped,
                (Status::Cancelled, Certainty::Confirmed),
            ),
            (
                "job_failed",
                QueryInterruption::Failed,
                (Status::Failed, Certainty::Confirmed),
            ),
            (
                "cancel_requested",
                QueryInterruption::OutcomeUnknown,
                (Status::Cancelled, Certainty::Unknown),
            ),
            (
                "local_wait_stopped",
                QueryInterruption::OutcomeUnknown,
                (Status::Cancelled, Certainty::Unknown),
            ),
        ] {
            let error = DatabaseError {
                code: Some(code.into()),
                ..cancelled()
            };
            assert_eq!(
                interruption(DatabaseKind::BigQuery, &error),
                Some(resolution)
            );
            assert_eq!(resolution.history(), expected);
        }
        assert_eq!(
            interruption(DatabaseKind::Postgres, &cancelled()),
            Some(QueryInterruption::OutcomeUnknown)
        );
    }

    #[tokio::test]
    async fn cancellation_does_not_wait_for_a_duckdb_transaction_to_release_its_session() {
        let profile = crate::profile::import_connection_url("duckdb::memory:", None)
            .unwrap()
            .profile;
        let database = DatabaseConnection::connect(&profile, None).await.unwrap();
        let DatabaseConnection::DuckDb(adapter) = &database else {
            unreachable!()
        };
        let transaction = adapter.transaction_backend().await.unwrap();
        let control = QueryControl::new(
            ConnectionIdentity {
                profile_id: profile.id,
                generation: 1,
            },
            Uuid::new_v4(),
        );
        let query = control.execute(&database, "SELECT 1", 1);
        tokio::pin!(query);
        tokio::select! {
            biased;
            _ = &mut query => panic!("the transaction must hold the session permit"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(control.duckdb_operation().is_none());
        control.cancel();
        let error = tokio::time::timeout(Duration::from_secs(1), query)
            .await
            .expect("cancellation must not depend on the transaction ending")
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Cancelled);
        drop(transaction);
        database.execute("SELECT 1").await.unwrap();
    }
}
