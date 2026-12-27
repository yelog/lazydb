#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use tokio::{sync::mpsc, task::JoinHandle};

use crate::db::query::QueryOutcome;
use crate::db::transaction::{
    TransactionBackend, TransactionError, TransactionRequest, WorkerDisposition,
};

pub(super) fn connection_lost(error: &TransactionError) -> bool {
    error.history_snapshot().category == crate::db::ErrorCategory::Network
}

pub(super) fn failure_message(error: TransactionError) -> String {
    error
        .relation_diagnostic()
        .map_or(error.0, |diagnostic| diagnostic.safe_message())
}

#[derive(Clone)]
pub struct ForcedCloseHandle {
    state: Arc<Mutex<ForcedCloseState>>,
}

#[derive(Default)]
struct ForcedCloseState {
    // One handle belongs to one worker, which exits after cancellation.
    // A backend error string is never evidence of a successful rollback.
    cancelled_and_rolled_back: bool,
    requested: bool,
    completed: bool,
}

impl ForcedCloseHandle {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ForcedCloseState::default())),
        }
    }

    pub(crate) fn cancelled_and_rolled_back(&self) -> bool {
        self.state
            .lock()
            .expect("forced-close mutex poisoned")
            .cancelled_and_rolled_back
    }

    pub fn requested(&self) -> bool {
        self.state
            .lock()
            .expect("forced-close mutex poisoned")
            .requested
    }

    pub fn completed(&self) -> bool {
        self.state
            .lock()
            .expect("forced-close mutex poisoned")
            .completed
    }

    fn request(&self) {
        self.state
            .lock()
            .expect("forced-close mutex poisoned")
            .requested = true;
    }

    fn complete(&self) {
        self.state
            .lock()
            .expect("forced-close mutex poisoned")
            .completed = true;
    }
}

pub struct TransactionWorkerHandle {
    pub(crate) requests: mpsc::UnboundedSender<TransactionRequest>,
    pub(crate) worker: JoinHandle<WorkerDisposition>,
    pub(crate) cancellation: Option<tokio::sync::oneshot::Sender<()>>,
    pub(crate) forced_close: ForcedCloseHandle,
    pub(crate) readiness: tokio::sync::oneshot::Receiver<Result<(), TransactionError>>,
}

struct ArmedGuard<B: TransactionBackend> {
    backend: Option<B>,
    armed: bool,
    forced_close: ForcedCloseHandle,
}

impl<B> ArmedGuard<B>
where
    B: TransactionBackend,
{
    fn new(backend: B, forced_close: ForcedCloseHandle) -> Self {
        Self {
            backend: Some(backend),
            armed: false,
            forced_close,
        }
    }

    fn backend_mut(&mut self) -> &mut B {
        self.backend.as_mut().expect("transaction backend missing")
    }

    fn arm(&mut self) {
        self.armed = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<B: TransactionBackend> Drop for ArmedGuard<B> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(backend) = self.backend.take() else {
            return;
        };
        let forced_close = self.forced_close.clone();
        forced_close.request();
        tokio::spawn(async move {
            let _ = backend.force_close().await;
            forced_close.complete();
        });
    }
}

pub fn spawn_transaction_worker<B>(backend: B) -> TransactionWorkerHandle
where
    B: TransactionBackend,
{
    spawn_transaction_worker_with_forced_close(backend, ForcedCloseHandle::new())
}

pub(crate) fn spawn_transaction_worker_with_forced_close<B>(
    backend: B,
    forced_close: ForcedCloseHandle,
) -> TransactionWorkerHandle
where
    B: TransactionBackend,
{
    let (requests, mut receiver) = mpsc::unbounded_channel();
    let (readiness_sender, readiness) = tokio::sync::oneshot::channel();
    let worker_for_task = forced_close.clone();
    let worker = tokio::spawn(async move {
        let mut guard = ArmedGuard::new(backend, worker_for_task);
        guard.arm();
        let begin = guard.backend_mut().begin().await;
        let begin_failed = begin.is_err();
        let _ = readiness_sender.send(begin.map_err(|error| error.clone()));
        if begin_failed {
            return WorkerDisposition::Quarantine;
        }

        let mut rollback_required = false;
        while let Some(request) = receiver.recv().await {
            if rollback_required {
                let error = || {
                    TransactionError(
                        "Commit failed; ROLLBACK is required before restarting the transaction"
                            .into(),
                    )
                };
                match request {
                    TransactionRequest::Execute { reply, .. } => {
                        let _ = reply.send(Err(error()));
                        continue;
                    }
                    TransactionRequest::Page { reply, .. } => {
                        let _ = reply.send(Err(error()));
                        continue;
                    }
                    TransactionRequest::RelationMutation { reply, .. } => {
                        let _ = reply.send(Err(error()));
                        continue;
                    }
                    TransactionRequest::Commit { reply } => {
                        let _ = reply.send(Err(error()));
                        continue;
                    }
                    TransactionRequest::Rollback { .. } | TransactionRequest::Shutdown => {}
                }
            }
            match request {
                TransactionRequest::Execute {
                    sql, cancel, reply, ..
                } => {
                    let mut cancel = Some(cancel);
                    let outcome = execute_or_cancel(guard.backend_mut(), &sql, &mut cancel).await;
                    if let Some(result) = outcome {
                        let lost = result.as_ref().is_err_and(connection_lost);
                        let _ = reply.send(result);
                        if lost {
                            return WorkerDisposition::Quarantine;
                        }
                        if guard.backend_mut().depth() == 0 {
                            guard.disarm();
                            return WorkerDisposition::ImplicitlyEnded;
                        }
                    } else {
                        let disposition = cancel_and_rollback(&mut guard).await;
                        if disposition == WorkerDisposition::CancelledAndRolledBack {
                            let _ = reply.send(Err(TransactionError("cancelled".to_owned())));
                        }
                        return disposition;
                    }
                }
                TransactionRequest::Page {
                    history,
                    source_sql,
                    dialect,
                    filter,
                    count_sql,
                    mut page,
                    cancel,
                    reply,
                } => {
                    let mut cancel = Some(cancel);
                    let total = if page.resolve_total {
                        match page_step(
                            &mut guard,
                            &count_sql,
                            &mut cancel,
                            history.as_deref(),
                            &source_sql,
                            |outcome| count_from_outcome(&outcome),
                        )
                        .await
                        {
                            Ok(count) => Some(count),
                            Err(PageError::Statement(error)) => {
                                let lost = connection_lost(&error);
                                let _ = reply.send(Err(error));
                                if lost {
                                    return WorkerDisposition::Quarantine;
                                }
                                // A rejected COUNT still needs its pinned worker for ROLLBACK.
                                continue;
                            }
                            Err(PageError::Cancelled(disposition)) => {
                                if disposition == WorkerDisposition::CancelledAndRolledBack {
                                    let _ = reply.send(Err(TransactionError("cancelled".into())));
                                }
                                return disposition;
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(total) = total {
                        page.offset = crate::model::pagination::ResultPagination::last_offset(
                            page.size, total,
                        );
                    }
                    // Rebuild with the resolved offset, preserving the same
                    // WHERE and outer ORDER BY used by the automatic path.
                    let query = match filter {
                        Some(options) => crate::sql::build_derived_paginated_query(
                            &source_sql,
                            options.where_clause.as_deref().unwrap_or_default(),
                            options.order_by_clause.as_deref().unwrap_or_default(),
                            dialect,
                            page,
                        ),
                        None => crate::sql::build_paginated_query(&source_sql, dialect, page),
                    };
                    let page_sql = match query {
                        Ok(query) => query.page_sql,
                        Err(error) => {
                            let _ = reply.send(Err(TransactionError(error.to_string())));
                            continue;
                        }
                    };
                    match page_step(
                        &mut guard,
                        &page_sql,
                        &mut cancel,
                        history.as_deref(),
                        &source_sql,
                        Ok,
                    )
                    .await
                    {
                        Err(PageError::Cancelled(disposition)) => {
                            if disposition == WorkerDisposition::CancelledAndRolledBack {
                                let _ = reply.send(Err(TransactionError("cancelled".into())));
                            }
                            return disposition;
                        }
                        Ok(mut outcome) => {
                            let pagination = crate::model::pagination::ResultPagination::from_query(
                                page,
                                &mut outcome,
                                total,
                            );
                            let _ = reply.send(Ok((outcome, pagination)));
                        }
                        Err(PageError::Statement(error)) => {
                            let lost = connection_lost(&error);
                            let _ = reply.send(Err(error));
                            if lost {
                                return WorkerDisposition::Quarantine;
                            }
                        }
                    }
                }
                TransactionRequest::RelationMutation {
                    request,
                    cancel,
                    reply,
                } => {
                    let outcome =
                        relation_mutation_or_cancel(guard.backend_mut(), request, cancel).await;
                    let Some(result) = outcome else {
                        let _ = reply.send(Err(TransactionError("cancelled".into())));
                        let cancelled = guard.backend_mut().cancel().await;
                        if cancelled.is_err() || guard.backend_mut().depth() == 0 {
                            return WorkerDisposition::Quarantine;
                        }
                        if guard.backend_mut().rollback().await.is_err()
                            || guard.backend_mut().depth() != 0
                        {
                            return WorkerDisposition::Quarantine;
                        }
                        guard.disarm();
                        return WorkerDisposition::CancelledAndRolledBack;
                    };
                    let lost = result.as_ref().is_err_and(connection_lost);
                    let _ = reply.send(result);
                    if lost {
                        return WorkerDisposition::Quarantine;
                    }
                }
                TransactionRequest::Commit { reply } => {
                    let result = guard.backend_mut().commit().await;
                    let safe = result.is_ok() && guard.backend_mut().depth() == 0;
                    rollback_required = result.as_ref().is_err_and(|error| {
                        guard.backend_mut().commit_failure_requires_rollback(error)
                    });
                    if safe {
                        guard.disarm();
                    }
                    let _ = reply.send(result);
                    if safe {
                        return WorkerDisposition::Committed;
                    }
                    if !rollback_required {
                        return WorkerDisposition::Quarantine;
                    }
                }
                TransactionRequest::Rollback { reply } => {
                    let result = guard.backend_mut().rollback().await;
                    let safe = result.is_ok() && guard.backend_mut().depth() == 0;
                    if safe {
                        guard.disarm();
                    }
                    let _ = reply.send(result);
                    if safe {
                        return WorkerDisposition::RolledBack;
                    }
                    return WorkerDisposition::Quarantine;
                }
                TransactionRequest::Shutdown => {
                    let result = guard.backend_mut().rollback().await;
                    if result.is_ok() && guard.backend_mut().depth() == 0 {
                        guard.disarm();
                        return WorkerDisposition::RolledBack;
                    }
                    return WorkerDisposition::Quarantine;
                }
            }
        }
        WorkerDisposition::Quarantine
    });
    TransactionWorkerHandle {
        requests,
        worker,
        cancellation: None,
        forced_close,
        readiness,
    }
}

async fn cancel_and_rollback<B: TransactionBackend>(
    guard: &mut ArmedGuard<B>,
) -> WorkerDisposition {
    if guard.backend_mut().cancel().await.is_err() {
        return WorkerDisposition::Quarantine;
    }
    // Closing a session is not an acknowledgement of ROLLBACK.
    if guard.backend_mut().depth() == 0
        || guard.backend_mut().rollback().await.is_err()
        || guard.backend_mut().depth() != 0
    {
        return WorkerDisposition::Quarantine;
    }
    guard
        .forced_close
        .state
        .lock()
        .expect("forced-close mutex poisoned")
        .cancelled_and_rolled_back = true;
    guard.disarm();
    WorkerDisposition::CancelledAndRolledBack
}

enum PageError {
    Cancelled(WorkerDisposition),
    Statement(TransactionError),
}

async fn page_step<B: TransactionBackend, T>(
    guard: &mut ArmedGuard<B>,
    sql: &str,
    cancel: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    history: Option<&crate::history::ManualPageHistory>,
    source: &str,
    decode: impl FnOnce(QueryOutcome) -> Result<T, TransactionError>,
) -> Result<T, PageError> {
    use crate::model::sql_history::{
        ExecutionHistory, HistoryExecutionStatus as Status, HistoryLanguage,
        HistoryResultCertainty as Certainty,
    };
    let recording = if let Some(history) = history {
        let row = ExecutionHistory::running(
            history.operation_id,
            Some(history.transaction_id),
            &history.target,
            sql.to_owned(),
            Some(source.to_owned()),
            HistoryLanguage::Sql,
        );
        let id = row.execution_id;
        let _ = history.recorder.start(row).await;
        Some((&history.recorder, id))
    } else {
        None
    };
    let started = std::time::Instant::now();
    let response = execute_or_cancel(guard.backend_mut(), sql, cancel).await;
    let elapsed = Some(started.elapsed().as_millis());
    let rows = response
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .map(|outcome| outcome.stats.fetched_row_count);
    let result = match response {
        Some(result) => result.and_then(decode).map_err(PageError::Statement),
        None => Err(PageError::Cancelled(cancel_and_rollback(guard).await)),
    };
    if let Some((recorder, id)) = recording {
        let _ = match &result {
            Ok(_) => {
                recorder
                    .finish_with_certainty(
                        id,
                        Status::Succeeded,
                        Certainty::Confirmed,
                        None,
                        rows,
                        elapsed,
                    )
                    .await
            }
            Err(PageError::Statement(error)) => {
                let category = error.history_snapshot().category;
                let certainty = if category == crate::db::ErrorCategory::Network {
                    Certainty::Unknown
                } else {
                    Certainty::Confirmed
                };
                recorder
                    .finish_error(id, Status::Failed, certainty, elapsed, category)
                    .await
            }
            Err(PageError::Cancelled(disposition)) => {
                let certainty = if *disposition == WorkerDisposition::CancelledAndRolledBack {
                    Certainty::Confirmed
                } else {
                    Certainty::Unknown
                };
                recorder
                    .finish_with_certainty(id, Status::Cancelled, certainty, None, None, elapsed)
                    .await
            }
        };
    }
    result
}

async fn execute_or_cancel<B: TransactionBackend>(
    backend: &mut B,
    sql: &str,
    cancel: &mut Option<tokio::sync::oneshot::Receiver<()>>,
) -> Option<Result<QueryOutcome, TransactionError>> {
    let Some(cancellation) = cancel.as_mut() else {
        return Some(backend.execute(sql).await);
    };
    // The user may have cancelled while BEGIN or the previous COUNT ran.
    match cancellation.try_recv() {
        Ok(()) => return None,
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            *cancel = None;
            return Some(backend.execute(sql).await);
        }
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
    }
    let execute = backend.execute(sql);
    tokio::pin!(execute);
    tokio::select! {
        biased;
        result = &mut execute => Some(result),
        result = cancellation => match result {
            Ok(()) => None,
            Err(_) => {
                // A page can execute both COUNT and SELECT. Do not poll a
                // completed receiver again if its sender was dropped.
                *cancel = None;
                Some((&mut execute).await)
            },
        },
    }
}

async fn relation_mutation_or_cancel<B: TransactionBackend>(
    backend: &mut B,
    request: crate::db::mutation::RelationMutationRequest,
    cancel: tokio::sync::oneshot::Receiver<()>,
) -> Option<Result<crate::db::mutation::MutationResult, TransactionError>> {
    let mutation = backend.relation_mutation(request);
    tokio::pin!(mutation);
    tokio::select! {
        biased;
        result = &mut mutation => Some(result),
        cancellation = cancel => if cancellation.is_ok() {
            None
        } else {
            Some(mutation.await)
        },
    }
}

fn count_from_outcome(outcome: &QueryOutcome) -> Result<u64, TransactionError> {
    let value = outcome
        .result_sets
        .first()
        .and_then(|set| set.rows.first())
        .and_then(|row| row.first())
        .ok_or_else(|| TransactionError("count query returned no count value".into()))?;
    let count = match value {
        crate::db::value::CellValue::Integer(value) => (*value)
            .try_into()
            .map_err(|_| TransactionError("count query returned a negative value".into()))?,
        crate::db::value::CellValue::Unsigned(value) => *value,
        _ => {
            return Err(TransactionError(
                "count query returned a non-integer value".into(),
            ));
        }
    };
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::catalog::{CatalogId, CatalogKind};
    use crate::db::mutation::{
        InputValue, MetadataFingerprint, MutationResult, RelationMutation, RelationMutationRequest,
        RowLocator, UpdateCellMutation,
    };
    use crate::db::query::{QueryBudget, QueryOutcomeAccumulator};
    use crate::db::value::CellValue;
    use crate::{
        identity::ConnectionIdentity,
        model::{execution_target::ExecutionTarget, relation::RelationKey},
        profile::{CatalogScope, DatabaseKind},
    };
    use async_trait::async_trait;
    use futures_util::future::BoxFuture;
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::sync::oneshot;

    #[derive(Clone, Default)]
    struct Fake {
        log: Arc<Mutex<Vec<String>>>,
        depth: usize,
        begin_fails: bool,
        execute_error: Option<TransactionError>,
        cancel_fails: bool,
        cancel_closes: bool,
        commit_fails: bool,
        commit_requires_rollback: bool,
        rollback_fails: bool,
        mutation_fails: bool,
    }

    #[async_trait]
    impl TransactionBackend for Fake {
        async fn begin(&mut self) -> Result<(), TransactionError> {
            self.log.lock().unwrap().push("begin".into());
            if self.begin_fails {
                Err(TransactionError("begin".into()))
            } else {
                self.depth = 1;
                Ok(())
            }
        }
        async fn execute(&mut self, sql: &str) -> Result<QueryOutcome, TransactionError> {
            self.log.lock().unwrap().push(sql.to_owned());
            if let Some(error) = self.execute_error.take() {
                return Err(error);
            }
            if sql.contains("slow") {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            if sql == "count" {
                let mut outcome = QueryOutcomeAccumulator::with_budget(QueryBudget::UNBOUNDED);
                outcome.row(Vec::new(), vec![CellValue::Integer(1234)]);
                return Ok(outcome.finish());
            }
            Ok(QueryOutcomeAccumulator::with_budget(QueryBudget::UNBOUNDED).finish())
        }
        async fn commit(&mut self) -> Result<(), TransactionError> {
            self.log.lock().unwrap().push("commit".into());
            if self.commit_fails {
                Err(TransactionError("commit".into()))
            } else {
                self.depth = 0;
                Ok(())
            }
        }
        fn commit_failure_requires_rollback(&self, _error: &TransactionError) -> bool {
            self.commit_requires_rollback
        }
        async fn relation_mutation(
            &mut self,
            _request: RelationMutationRequest,
        ) -> Result<MutationResult, TransactionError> {
            self.log.lock().unwrap().push("relation_mutation".into());
            if self.mutation_fails {
                return Err(TransactionError("mutation".into()));
            }
            Ok(MutationResult::Updated {
                row: vec![CellValue::Integer(1), CellValue::Text("new".into())],
                version: None,
            })
        }
        async fn rollback(&mut self) -> Result<(), TransactionError> {
            self.log.lock().unwrap().push("rollback".into());
            if self.rollback_fails {
                Err(TransactionError("rollback".into()))
            } else {
                self.depth = 0;
                Ok(())
            }
        }
        async fn cancel(&mut self) -> Result<(), TransactionError> {
            self.log.lock().unwrap().push("cancel".into());
            if self.cancel_closes {
                self.depth = 0;
            }
            if self.cancel_fails {
                Err(TransactionError("cancel".into()))
            } else {
                Ok(())
            }
        }
        fn depth(&self) -> usize {
            self.depth
        }
        fn force_close(self) -> BoxFuture<'static, Result<(), TransactionError>> {
            let log = self.log;
            Box::pin(async move {
                log.lock().unwrap().push("force_close".into());
                Ok(())
            })
        }
    }

    async fn execute(
        worker: &TransactionWorkerHandle,
        sql: &str,
    ) -> Result<QueryOutcome, TransactionError> {
        let (reply, result) = oneshot::channel();
        let (_, cancel) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Execute {
                query_generation: 1,
                sql: sql.into(),
                cancel,
                reply,
            })
            .unwrap();
        result.await.unwrap()
    }

    #[tokio::test]
    async fn serial_execute_commit_and_rollback() {
        let fake = Fake::default();
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        execute(&worker, "one").await.unwrap();
        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Rollback { reply })
            .unwrap();
        assert!(result.await.unwrap().is_ok());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                String::from("begin"),
                String::from("one"),
                String::from("rollback")
            ]
        );
    }

    #[tokio::test]
    async fn relation_mutation_is_executed_before_commit_on_the_same_worker() {
        let fake = Fake::default();
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let id = uuid::Uuid::nil();
        let request = RelationMutationRequest {
            tab_id: id,
            tab_generation: 1,
            edit_generation: 1,
            row_id: crate::model::relation_edit::EditableRowId(1),
            connection: ConnectionIdentity {
                profile_id: id,
                generation: 1,
            },
            target: ExecutionTarget {
                profile_id: id,
                database: "db".into(),
                schema: Some("main".into()),
            },
            relation: CatalogId::new(id, CatalogKind::Table, ["db", "main", "items"]),
            relation_key: RelationKey {
                profile_id: id,
                object_id: CatalogId::new(id, CatalogKind::Table, ["db", "main", "items"]),
            },
            scope: CatalogScope::for_profile(DatabaseKind::Sqlite, "db", Some("main")),
            metadata: MetadataFingerprint {
                relation: "items".into(),
                columns: vec![
                    ("id".into(), "INTEGER".into(), false),
                    ("value".into(), "TEXT".into(), true),
                ],
                primary_key: vec!["id".into()],
            },
            operation: RelationMutation::UpdateCell(UpdateCellMutation {
                row: RowLocator {
                    columns: vec![0],
                    values: vec![CellValue::Integer(1)],
                },
                column: 1,
                original: CellValue::Text("old".into()),
                value: InputValue::Value(CellValue::Text("new".into())),
            }),
        };
        let (reply, result) = oneshot::channel();
        let (_, cancel) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::RelationMutation {
                request,
                cancel,
                reply,
            })
            .unwrap();
        assert!(matches!(
            result.await.unwrap(),
            Ok(MutationResult::Updated { .. })
        ));
        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Commit { reply })
            .unwrap();
        assert!(result.await.unwrap().is_ok());
        assert_eq!(
            *log.lock().unwrap(),
            vec!["begin", "relation_mutation", "commit"]
        );
    }

    #[tokio::test]
    async fn relation_mutation_failure_stops_before_later_commit() {
        let fake = Fake {
            mutation_fails: true,
            ..Fake::default()
        };
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let id = uuid::Uuid::nil();
        let request = RelationMutationRequest {
            tab_id: id,
            tab_generation: 1,
            edit_generation: 1,
            row_id: crate::model::relation_edit::EditableRowId(1),
            connection: ConnectionIdentity {
                profile_id: id,
                generation: 1,
            },
            target: ExecutionTarget {
                profile_id: id,
                database: "db".into(),
                schema: None,
            },
            relation: CatalogId::new(id, CatalogKind::Table, ["db", "items"]),
            relation_key: RelationKey {
                profile_id: id,
                object_id: CatalogId::new(id, CatalogKind::Table, ["db", "items"]),
            },
            scope: CatalogScope::for_profile(DatabaseKind::Sqlite, "db", None),
            metadata: MetadataFingerprint {
                relation: "items".into(),
                columns: vec![("id".into(), "INTEGER".into(), false)],
                primary_key: vec!["id".into()],
            },
            operation: RelationMutation::DeleteRows(Vec::new()),
        };
        let (reply, result) = oneshot::channel();
        let (_, cancel) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::RelationMutation {
                request,
                cancel,
                reply,
            })
            .unwrap();
        assert!(result.await.unwrap().is_err());

        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Rollback { reply })
            .unwrap();
        assert!(result.await.unwrap().is_ok());
        assert_eq!(
            *log.lock().unwrap(),
            vec!["begin", "relation_mutation", "rollback"]
        );
    }

    #[tokio::test]
    async fn cancellation_rolls_back_and_does_not_only_drop_future() {
        let fake = Fake::default();
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let (reply, result) = oneshot::channel();
        let (cancel, cancellation) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Execute {
                query_generation: 1,
                sql: "slow".into(),
                cancel: cancellation,
                reply,
            })
            .unwrap();
        cancel.send(()).unwrap();
        assert!(result.await.unwrap().is_err());
        let log = log.lock().unwrap().clone();
        assert!(log.ends_with(&["cancel".into(), "rollback".into()]));
        assert!(
            log.iter().any(|entry| entry == "slow")
                || log
                    == vec![
                        String::from("begin"),
                        String::from("cancel"),
                        String::from("rollback"),
                    ]
        );
    }

    #[tokio::test]
    async fn begin_failure_quarantines() {
        let fake = Fake {
            begin_fails: true,
            ..Fake::default()
        };
        let worker = spawn_transaction_worker(fake);
        assert_eq!(worker.worker.await.unwrap(), WorkerDisposition::Quarantine);
        assert!(worker.forced_close.completed());
    }

    #[tokio::test]
    async fn failed_cancel_forces_close() {
        let fake = Fake {
            cancel_fails: true,
            ..Fake::default()
        };
        let worker = spawn_transaction_worker(fake);
        let (reply, result) = oneshot::channel();
        let (cancel, cancellation) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Execute {
                query_generation: 1,
                sql: "slow".into(),
                cancel: cancellation,
                reply,
            })
            .unwrap();
        cancel.send(()).unwrap();
        drop(result);
        assert_eq!(worker.worker.await.unwrap(), WorkerDisposition::Quarantine);
        tokio::task::yield_now().await;
        assert!(worker.forced_close.requested());
    }

    #[tokio::test]
    async fn cancellation_of_a_closed_session_does_not_attempt_rollback() {
        let fake = Fake {
            cancel_closes: true,
            ..Fake::default()
        };
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let (reply, result) = oneshot::channel();
        let (cancel, cancellation) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Execute {
                query_generation: 1,
                sql: "slow".into(),
                cancel: cancellation,
                reply,
            })
            .unwrap();
        cancel.send(()).unwrap();
        assert!(result.await.is_err());
        assert_eq!(worker.worker.await.unwrap(), WorkerDisposition::Quarantine);
        assert!(!worker.forced_close.cancelled_and_rolled_back());
        assert!(!log.lock().unwrap().iter().any(|entry| entry == "rollback"));
    }

    #[tokio::test]
    async fn commit_rejection_keeps_guard_armed_until_shutdown_cleanup() {
        let fake = Fake {
            commit_fails: true,
            ..Fake::default()
        };
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Commit { reply })
            .unwrap();
        assert!(result.await.unwrap().is_err());
        drop(worker.requests.clone());
        worker.worker.abort();
        let _ = worker.worker.await;
        tokio::task::yield_now().await;
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry == "force_close")
        );
    }

    #[tokio::test]
    async fn rejected_commit_retains_session_only_for_rollback() {
        let fake = Fake {
            commit_fails: true,
            commit_requires_rollback: true,
            ..Fake::default()
        };
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Commit { reply })
            .unwrap();
        assert!(result.await.unwrap().is_err());
        assert!(execute(&worker, "must not execute").await.is_err());
        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Commit { reply })
            .unwrap();
        assert!(result.await.unwrap().is_err());
        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Rollback { reply })
            .unwrap();
        result.await.unwrap().unwrap();
        assert_eq!(worker.worker.await.unwrap(), WorkerDisposition::RolledBack);
        assert_eq!(*log.lock().unwrap(), vec!["begin", "commit", "rollback"]);
    }

    #[tokio::test]
    async fn shutdown_rolls_back_and_ack_loss_does_not_change_worker_safety() {
        let fake = Fake::default();
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let (reply, result) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Commit { reply })
            .unwrap();
        drop(result);
        let _ = worker.worker.await;
        assert_eq!(*log.lock().unwrap(), vec!["begin", "commit"]);

        let fake = Fake::default();
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        worker.requests.send(TransactionRequest::Shutdown).unwrap();
        assert_eq!(worker.worker.await.unwrap(), WorkerDisposition::RolledBack);
        assert_eq!(*log.lock().unwrap(), vec!["begin", "rollback"]);
    }

    #[tokio::test]
    async fn page_cancellation_cleans_up_count_and_select_on_open_or_closed_sessions() {
        use crate::model::pagination::{PageRequest, PageSize};

        for during_count in [false, true] {
            for cancel_closes in [false, true] {
                let fake = Fake {
                    cancel_closes,
                    ..Fake::default()
                };
                let log = fake.log.clone();
                let worker = spawn_transaction_worker(fake);
                let (reply, result) = oneshot::channel();
                let (cancel, cancellation) = oneshot::channel();
                worker
                    .requests
                    .send(TransactionRequest::Page {
                        history: None,
                        source_sql: "SELECT * FROM slow_items".into(),
                        dialect: crate::sql::SqlDialect::Sqlite,
                        filter: None,
                        count_sql: if during_count { "slow" } else { "count" }.into(),
                        page: PageRequest::last(PageSize::FiveHundred, 0),
                        cancel: cancellation,
                        reply,
                    })
                    .unwrap();
                // Wait until the requested phase really started before cancelling it.
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if log.lock().unwrap().iter().any(|sql| {
                            if during_count {
                                sql == "slow"
                            } else {
                                sql.contains("slow_items")
                            }
                        }) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                cancel.send(()).unwrap();
                if cancel_closes {
                    assert!(result.await.is_err());
                    assert_eq!(worker.worker.await.unwrap(), WorkerDisposition::Quarantine);
                } else {
                    assert_eq!(result.await.unwrap().unwrap_err().0, "cancelled");
                    assert_eq!(
                        worker.worker.await.unwrap(),
                        WorkerDisposition::CancelledAndRolledBack
                    );
                }
                assert_eq!(
                    worker.forced_close.cancelled_and_rolled_back(),
                    !cancel_closes
                );
                let log = log.lock().unwrap();
                assert!(log.iter().any(|entry| entry == "cancel"));
                assert_eq!(log.iter().any(|entry| entry == "rollback"), !cancel_closes);
                if during_count {
                    assert!(!log.iter().any(|entry| entry.contains("slow_items")));
                }
            }
        }
    }

    #[tokio::test]
    async fn postgres_manual_page_cancellation_rolls_back_pending_writes() {
        use crate::{
            db::postgres::PostgresAdapter,
            model::pagination::{PageRequest, PageSize},
        };

        let Ok(url) = std::env::var("LAZYDB_TEST_POSTGRES_URL") else {
            return;
        };
        let imported = crate::profile::import_connection_url(&url, None).unwrap();
        let adapter =
            PostgresAdapter::connect(&imported.profile, imported.transient_password.as_ref())
                .await
                .unwrap();
        let table = format!(
            "public.lazydb_page_cancel_{}",
            uuid::Uuid::new_v4().simple()
        );
        adapter
            .execute(&format!("CREATE TABLE {table} (id INT PRIMARY KEY)"))
            .await
            .unwrap();
        for during_count in [false, true] {
            let worker = spawn_transaction_worker(adapter.transaction_backend().await.unwrap());
            worker.readiness.await.unwrap().unwrap();
            let (reply, result) = oneshot::channel();
            let (_, cancel) = oneshot::channel();
            worker
                .requests
                .send(TransactionRequest::Execute {
                    query_generation: 1,
                    sql: format!("INSERT INTO {table} VALUES (1)"),
                    cancel,
                    reply,
                })
                .unwrap();
            result.await.unwrap().unwrap();
            let (reply, result) = oneshot::channel();
            let (cancel, cancellation) = oneshot::channel();
            worker
                .requests
                .send(TransactionRequest::Page {
                    history: None,
                    source_sql: format!("SELECT pg_sleep(30) FROM {table}"),
                    dialect: crate::sql::SqlDialect::Postgres,
                    filter: None,
                    count_sql: format!("SELECT count(*) FROM {table} WHERE pg_sleep(30) IS NULL"),
                    page: if during_count {
                        PageRequest::last(PageSize::Ten, 0)
                    } else {
                        PageRequest::first(PageSize::Ten)
                    },
                    cancel: cancellation,
                    reply,
                })
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let active = adapter.execute(&format!(
                        "SELECT count(*) FROM pg_stat_activity WHERE wait_event = 'PgSleep' AND query LIKE '%{table}%'"
                    )).await.unwrap();
                    if count_from_outcome(&active).unwrap() > 0 { break; }
                    tokio::task::yield_now().await;
                }
            }).await.expect("manual page must start before cancellation");
            cancel.send(()).unwrap();
            let acknowledgement = tokio::time::timeout(Duration::from_secs(5), result)
                .await
                .expect("page cancellation must stop promptly");
            let disposition = worker.worker.await.unwrap();
            match disposition {
                WorkerDisposition::CancelledAndRolledBack => {
                    assert_eq!(acknowledgement.unwrap().unwrap_err().0, "cancelled");
                }
                WorkerDisposition::Quarantine => {
                    // SQLx may surface the cancelled SELECT while draining it for
                    // ROLLBACK. The armed guard must destroy that pinned session.
                    assert!(acknowledgement.is_err());
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !worker.forced_close.completed() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("quarantined session must close promptly");
                }
                other => panic!("unsafe page cancellation disposition: {other:?}"),
            }
            let rows = adapter
                .execute(&format!("SELECT count(*) FROM {table}"))
                .await
                .unwrap();
            assert_eq!(count_from_outcome(&rows).unwrap(), 0);
        }
        adapter
            .execute(&format!("DROP TABLE {table}"))
            .await
            .unwrap();
        adapter.close().await;
    }

    #[tokio::test]
    async fn manual_execution_and_page_history_distinguish_disconnects_from_sql_errors() {
        use crate::{
            action::Action,
            db::{
                ErrorCategory,
                transaction::{RelationMutationCategory, RelationMutationDiagnostic},
            },
            model::{
                pagination::{PageRequest, PageSize},
                sql_history::{
                    HistoryExecutionStatus, HistoryResultCertainty, HistoryTransactionOutcome,
                },
                transaction::ManualInterruption,
            },
            persistence::{
                profiles::ProfileStore,
                secrets::NativeSecretStore,
                sql_history::{HistoryPageRequest, HistoryStore},
            },
            runtime::{ManualTransactionEntry, Runtime},
        };
        use uuid::Uuid;

        let first = PageRequest::first(PageSize::Ten);
        let last = PageRequest::last(PageSize::Ten, 0);
        use crate::config::SqlHistoryMode;
        for (page, lost, history_mode) in [
            (None, true, SqlHistoryMode::Full),
            (Some(first), true, SqlHistoryMode::Full),
            (Some(last), true, SqlHistoryMode::Full),
            (None, false, SqlHistoryMode::Full),
            (Some(first), false, SqlHistoryMode::Full),
            (Some(last), false, SqlHistoryMode::Full),
            (None, true, SqlHistoryMode::Off),
            (Some(first), false, SqlHistoryMode::Off),
            (Some(last), true, SqlHistoryMode::Off),
            (None, false, SqlHistoryMode::Metadata),
            (Some(last), false, SqlHistoryMode::Metadata),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = HistoryStore::open(dir.path().join("history.sqlite3"))
                .await
                .unwrap();
            let recorder = crate::history::HistoryRecorder::default_capacity(store.clone());
            let (sender, mut events) = mpsc::unbounded_channel();
            let profile = crate::profile::import_connection_url("postgres://localhost/test", None)
                .unwrap()
                .profile;
            let target = ExecutionTarget::from_profile(&profile);
            let connection = ConnectionIdentity {
                profile_id: profile.id,
                generation: 1,
            };
            let mut runtime = Runtime::new(
                vec![profile],
                Default::default(),
                Default::default(),
                None,
                ProfileStore::new(dir.path().join("connections.toml")),
                Arc::new(NativeSecretStore),
                sender,
            );
            runtime.set_history_recorder(recorder.clone());
            let error = TransactionError::relation(RelationMutationDiagnostic {
                category: if lost {
                    RelationMutationCategory::ConnectionUnknown
                } else {
                    RelationMutationCategory::Constraint
                },
                sqlstate: None,
                operation: "execute".into(),
                relation: "test".into(),
                context: None,
                message: "statement failed".into(),
            });
            let worker = spawn_transaction_worker(Fake {
                execute_error: Some(error),
                ..Fake::default()
            });
            let tab_id = Uuid::new_v4();
            let transaction_id = Uuid::new_v4();
            runtime.manual_transactions.insert(
                tab_id,
                ManualTransactionEntry {
                    connection,
                    target: target.clone(),
                    console_id: tab_id,
                    transaction_id,
                    transaction_generation: 4,
                    request_sender: worker.requests,
                    worker_handle: worker.worker,
                    cancellation_sender: None,
                    forced_close_handle: worker.forced_close.clone(),
                },
            );
            if let Some(page) = page {
                runtime.manual_execute_page(
                    history_mode,
                    connection,
                    target,
                    tab_id,
                    tab_id,
                    2,
                    4,
                    "SELECT * FROM items".into(),
                    crate::sql::SqlDialect::Postgres,
                    None,
                    "count".into(),
                    page,
                );
            } else {
                runtime.manual_execute(
                    history_mode,
                    connection,
                    target,
                    tab_id,
                    tab_id,
                    2,
                    4,
                    "UPDATE items SET price = 1".into(),
                    None,
                );
            }
            let action = tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap()
                .unwrap();
            let (interruption, message) = match (page, action) {
                (
                    None,
                    Action::ManualQueryFailed {
                        interruption,
                        message,
                        ..
                    },
                )
                | (
                    Some(_),
                    Action::ManualQueryPageFailed {
                        interruption,
                        message,
                        ..
                    },
                ) => (interruption, message),
                (_, action) => panic!("unexpected event: {action:?}"),
            };
            assert_eq!(
                interruption,
                lost.then_some(ManualInterruption::OutcomeUnknown)
            );
            assert_eq!(message, "execute on test: statement failed");
            assert_eq!(worker.forced_close.requested(), lost);
            recorder.flush().await.unwrap();
            let rows = store
                .page(HistoryPageRequest {
                    limit: 10,
                    search: None,
                    cursor: None,
                    status: None,
                    transaction_outcome: None,
                    profile_id: None,
                    database: None,
                })
                .await
                .unwrap()
                .items;
            if history_mode == SqlHistoryMode::Off {
                assert!(rows.is_empty());
                runtime.shutdown().await;
                continue;
            }
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(row.status, HistoryExecutionStatus::Failed);
            assert_eq!(row.transaction_id, Some(transaction_id));
            if history_mode == SqlHistoryMode::Metadata {
                assert!(row.metadata_only && row.sql.is_empty() && row.source_sql.is_none());
                assert!(
                    row.database.is_none() && row.schema.is_none() && row.error_category.is_none()
                );
                runtime.shutdown().await;
                continue;
            }
            if lost {
                assert_eq!(row.error_category, Some(ErrorCategory::Network));
                assert_eq!(row.certainty, HistoryResultCertainty::Unknown);
                assert_eq!(row.transaction_outcome, HistoryTransactionOutcome::Unknown);
            } else {
                assert_eq!(row.error_category, Some(ErrorCategory::Constraint));
                assert_eq!(row.certainty, HistoryResultCertainty::Confirmed);
                assert_eq!(row.transaction_outcome, HistoryTransactionOutcome::Pending);
                runtime.manual_rollback(connection, tab_id, 3, 4);
                let completion = tokio::time::timeout(Duration::from_secs(2), events.recv())
                    .await
                    .unwrap();
                assert!(matches!(completion, Some(Action::ManualRolledBack { .. })));
                recorder.flush().await.unwrap();
                assert_eq!(
                    store
                        .detail(row.execution_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .transaction_outcome,
                    HistoryTransactionOutcome::RolledBack
                );
            }
            runtime.shutdown().await;
        }
    }

    #[tokio::test]
    async fn resolved_last_page_rebuilds_page_sql_after_count() {
        use crate::model::sql_history::HistoryExecutionStatus;
        use crate::persistence::sql_history::{HistoryPageRequest, HistoryStore};
        use uuid::Uuid;
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path().join("history.sqlite3"))
            .await
            .unwrap();
        let recorder = crate::history::HistoryRecorder::default_capacity(store.clone());
        let operation_id = Uuid::new_v4();
        let transaction_id = Uuid::new_v4();
        let profile = crate::profile::import_connection_url("sqlite::memory:", None)
            .unwrap()
            .profile;
        let fake = Fake::default();
        let log = fake.log.clone();
        let worker = spawn_transaction_worker(fake);
        let (reply, result) = oneshot::channel();
        let (_, cancel) = oneshot::channel();
        worker
            .requests
            .send(TransactionRequest::Page {
                history: Some(Box::new(crate::history::ManualPageHistory {
                    recorder: recorder.clone(),
                    operation_id,
                    transaction_id,
                    target: crate::model::execution_target::ExecutionTarget::from_profile(&profile),
                })),
                source_sql: "SELECT * FROM items".into(),
                dialect: crate::sql::SqlDialect::Sqlite,
                filter: None,
                count_sql: "count".into(),
                page: crate::model::pagination::PageRequest::last(
                    crate::model::pagination::PageSize::FiveHundred,
                    1,
                ),
                cancel,
                reply,
            })
            .unwrap();
        result.await.unwrap().unwrap();
        recorder.flush().await.unwrap();
        let rows = store
            .page(HistoryPageRequest {
                limit: 10,
                search: None,
                cursor: None,
                status: None,
                transaction_outcome: None,
                profile_id: None,
                database: None,
            })
            .await
            .unwrap()
            .items;
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].execution_id, rows[1].execution_id);
        for row in &rows {
            assert_eq!(row.status, HistoryExecutionStatus::Succeeded);
            assert_eq!(row.operation_id, operation_id);
            assert_eq!(row.transaction_id, Some(transaction_id));
            assert_eq!(row.display_sql(), "SELECT * FROM items");
            assert!(row.elapsed_millis.is_some());
        }
        let log = log.lock().unwrap();
        assert!(rows.iter().any(|row| row.sql == log[2]));
        assert!(rows.iter().any(|row| row.sql == "count"));
        assert_eq!(log.len(), 3);
        assert_eq!(log[1], "count");
        assert!(log[2].ends_with("LIMIT 501 OFFSET 1000"));
    }
}
