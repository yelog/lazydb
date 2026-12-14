use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use crate::{
    agent::policy::WritePolicy,
    data_ops::{DataJobPlan, DataJobRecord, DataJobService, DataJobStatus, DataOperation},
};

const MAX_REVIEWED_PLANS: usize = 32;
const PLAN_UNAVAILABLE: &str =
    "This plan is unavailable or already used. Review a new plan in this MCP session.";

#[derive(Default)]
pub(super) struct McpDataTasks {
    plans: Mutex<VecDeque<DataJobPlan>>,
    workers: TaskTracker,
    cancellation: CancellationToken,
}

impl McpDataTasks {
    fn plans(&self) -> MutexGuard<'_, VecDeque<DataJobPlan>> {
        self.plans.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn remember(&self, plan: DataJobPlan) -> Result<(), String> {
        let mut plans = self.plans();
        if self.workers.is_closed() {
            return Err("The MCP session is closing.".into());
        }
        if plans.len() == MAX_REVIEWED_PLANS {
            plans.pop_front();
        }
        plans.push_back(plan);
        Ok(())
    }

    pub(super) async fn start(
        &self,
        id: Uuid,
        operation: DataOperation,
        service: DataJobService,
        policy: WritePolicy,
        validate: impl FnOnce(&DataJobPlan, &DataJobService) -> Result<(), String>,
    ) -> Result<Uuid, String> {
        let (started, mut ready) = mpsc::channel(1);
        let worker = {
            // Registration and shutdown share this lock so closing the tracker can
            // never race a late spawn after its final waiter has returned.
            let mut plans = self.plans();
            if self.workers.is_closed() {
                return Err("The MCP session is closing.".into());
            }
            let index = plans
                .iter()
                .position(|plan| plan.id == id)
                .ok_or(PLAN_UNAVAILABLE)?;
            let plan = &plans[index];
            if plan.spec.operation != operation {
                return Err("The reviewed plan belongs to a different data operation.".into());
            }
            validate(plan, &service)?;
            let plan = plans.remove(index).expect("reviewed plan is locked");
            let cancellation = self.cancellation.child_token();
            self.workers.spawn(async move {
                let on_update = Arc::new(move |record: DataJobRecord| {
                    // run publishes Queued only after it holds the job lock and
                    // the initial record is durable and visible to get_data_task.
                    if record.status == DataJobStatus::Queued {
                        let _ = started.try_send(record.id);
                    }
                });
                Box::pin(service.run(plan, policy, cancellation, on_update)).await
            })
        };

        match ready.recv().await {
            Some(id) => Ok(id),
            None => worker
                .await
                .map_err(|_| "The data-task worker stopped before confirming startup.".to_owned())?
                .map(|record| record.id)
                .map_err(|error| error.to_string()),
        }
    }

    pub(super) async fn shutdown(&self) {
        {
            let mut plans = self.plans();
            self.workers.close();
            self.cancellation.cancel();
            plans.clear();
        }
        self.workers.wait().await;
    }
}

impl Drop for McpDataTasks {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        connections::DatabaseConnector,
        data_ops::{DataEndpoint, DataJobSpec, DataJobStore, NativePlan, NativeToolPaths},
        persistence::{
            credentials::CredentialResolver, local_credentials::LocalCredentialStore,
            secrets::NativeSecretStore,
        },
        profile::DatabaseKind,
    };

    fn service(root: &std::path::Path) -> DataJobService {
        DataJobService::new(
            Vec::new(),
            Arc::new(CredentialResolver::new(
                Arc::new(NativeSecretStore),
                LocalCredentialStore::new(root.join("key"), "mcp-data-task-test"),
            )),
            DatabaseConnector::new(),
            DataJobStore::new(root.join("jobs")),
        )
    }

    fn reviewed_plan() -> DataJobPlan {
        DataJobPlan {
            id: Uuid::new_v4(),
            spec: DataJobSpec {
                scope: Default::default(),
                operation: DataOperation::Backup,
                source: Some(DataEndpoint {
                    profile_id: Uuid::new_v4(),
                    database: "source.sqlite".into(),
                }),
                destination: None,
                artifact: "backup.sqlite".into(),
                tools: NativeToolPaths::default(),
            },
            native: NativePlan {
                selection: None,
                archive_scope: None,
                engine: DatabaseKind::Sqlite,
                steps: Vec::new(),
                warnings: Vec::new(),
                tools: Vec::new(),
            },
            created_at: chrono::Utc::now(),
            profile_fingerprint: "fixture".into(),
        }
    }

    #[test]
    fn reviewed_plans_are_bounded_and_evicted_oldest_first() {
        let tasks = McpDataTasks::default();
        let mut ids = Vec::new();
        for _ in 0..MAX_REVIEWED_PLANS + 2 {
            let plan = reviewed_plan();
            ids.push(plan.id);
            tasks.remember(plan).unwrap();
        }
        let available = tasks.plans().iter().map(|plan| plan.id).collect::<Vec<_>>();
        assert_eq!(available, ids[2..]);
    }

    #[tokio::test]
    async fn concurrent_shutdowns_cancel_and_wait_for_the_same_workers() {
        let tasks = McpDataTasks::default();
        tasks.remember(reviewed_plan()).unwrap();
        let worker = tasks.workers.token();
        let cancellation = tasks.cancellation.child_token();
        let mut first = Box::pin(tasks.shutdown());
        let mut second = Box::pin(tasks.shutdown());
        assert!(futures_util::poll!(first.as_mut()).is_pending());
        assert!(futures_util::poll!(second.as_mut()).is_pending());
        assert!(cancellation.is_cancelled());
        assert!(tasks.plans().is_empty());
        assert!(tasks.remember(reviewed_plan()).is_err());
        drop(worker);
        tokio::join!(first, second);
    }

    #[tokio::test]
    async fn concurrent_starts_return_one_persisted_job() {
        let root = tempfile::tempdir().unwrap();
        let service = service(root.path());
        let tasks = McpDataTasks::default();
        let plan = reviewed_plan();
        let id = plan.id;
        tasks.remember(plan).unwrap();
        let start = || {
            tasks.start(
                id,
                DataOperation::Backup,
                service.clone(),
                WritePolicy::Deny,
                |_, _| Ok(()),
            )
        };
        let (first, second) = tokio::join!(start(), start());
        let results = [first, second];
        assert!(results.contains(&Ok(id)));
        assert!(results.contains(&Err(PLAN_UNAVAILABLE.to_owned())));
        assert_eq!(service.store().load(id).unwrap().id, id);
        tasks.shutdown().await;
    }

    #[tokio::test]
    async fn job_lock_failure_is_returned_before_any_task_is_announced() {
        let root = tempfile::tempdir().unwrap();
        let service = service(root.path());
        let tasks = McpDataTasks::default();
        let plan = reviewed_plan();
        let id = plan.id;
        tasks.remember(plan).unwrap();
        let _lock = service.store().lock_job(id).unwrap();
        let error = tasks
            .start(
                id,
                DataOperation::Backup,
                service.clone(),
                WritePolicy::Deny,
                |_, _| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(error.contains("already running"), "{error}");
        assert!(service.store().load(id).is_err());
        tasks.shutdown().await;
    }
}
