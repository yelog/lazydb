//! SQL-only history cleanup. A preview captures IDs, never statement text.
//! Each batch is checked under the writer lock before it is committed.
use super::*;
use std::{num::NonZeroU32, sync::Arc};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CleanupPreview {
    pub cutoff: i64,
    pub days: Option<NonZeroU32>,
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
    pub count: i64,
    groups: Arc<[Group]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Group {
    id: Uuid,
    transaction: bool,
    rows: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CleanupRequest {
    Startup(Option<NonZeroU32>),
    Preview(Option<NonZeroU32>),
    Confirm(CleanupPreview),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CleanupResult {
    Disabled,
    Review(CleanupPreview),
    Removed(i64),
}

// Include every member of a transaction in the eligibility check, including
// newer, pending or uncertain members. Unknown future states fail closed.
const ELIGIBLE: &str = "language = 'sql' AND requested_at < ?
    AND status IN ('succeeded','failed','timed_out','cancelled','interrupted','not_executed')
    AND certainty = 'confirmed'
    AND transaction_outcome IN ('not_applicable','auto_committed','committed','rolled_back','rolled_back_to_savepoint')";

impl HistoryStore {
    pub async fn preview_cleanup(
        &self,
        now: i64,
        days: Option<NonZeroU32>,
    ) -> Result<CleanupPreview, HistoryStoreError> {
        let cutoff = now.saturating_sub(days.map_or(0, |n| i64::from(n.get()) * 86_400_000));
        let mut oldest = None;
        let mut newest = None;
        let mut count = 0;
        let mut groups = Vec::new();
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT transaction_id IS NOT NULL AS in_tx, COALESCE(transaction_id,execution_id) AS id,
                MIN(requested_at) AS first, MAX(requested_at) AS last, COUNT(*) AS n
             FROM history_executions GROUP BY in_tx, id
             HAVING MIN(CASE WHEN "
        );
        use futures_util::TryStreamExt;
        let (before, after) = ELIGIBLE.split_once('?').unwrap();
        let mut rows = query
            .push(before)
            .push_bind(cutoff)
            .push(after)
            .push(" THEN 1 ELSE 0 END) = 1")
            .build()
            .fetch(&self.pool);
        while let Some(row) = rows.try_next().await? {
            let first: i64 = row.try_get("first")?;
            let last: i64 = row.try_get("last")?;
            let n: i64 = row.try_get("n")?;
            oldest = Some(oldest.map_or(first, |v: i64| v.min(first)));
            newest = Some(newest.map_or(last, |v: i64| v.max(last)));
            count += n;
            groups.push(Group {
                id: parse_id(row.try_get("id")?)?,
                transaction: row.try_get("in_tx")?,
                rows: n,
            });
        }
        Ok(CleanupPreview {
            cutoff,
            days,
            oldest,
            newest,
            count,
            groups: groups.into(),
        })
    }

    pub async fn cleanup(
        &self,
        request: CleanupRequest,
    ) -> Result<CleanupResult, HistoryStoreError> {
        let now = chrono::Utc::now().timestamp_millis();
        let plan = match request {
            CleanupRequest::Startup(None) => {
                sqlx::query("DELETE FROM sql_retention WHERE id = 1")
                    .execute(&self.pool)
                    .await?;
                return Ok(CleanupResult::Disabled);
            }
            CleanupRequest::Startup(Some(days)) => {
                let approved: Option<i64> =
                    sqlx::query_scalar("SELECT days FROM sql_retention WHERE id = 1")
                        .fetch_optional(&self.pool)
                        .await?;
                let preview = self.preview_cleanup(now, Some(days)).await?;
                if approved.is_none_or(|d| d > i64::from(days.get())) {
                    return Ok(CleanupResult::Review(preview));
                }
                preview
            }
            CleanupRequest::Preview(days) => {
                return Ok(CleanupResult::Review(
                    self.preview_cleanup(now, days).await?,
                ));
            }
            CleanupRequest::Confirm(plan) => plan,
        };
        for batch in plan.groups.chunks(128) {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for transactional in [false, true] {
                let matching = batch
                    .iter()
                    .filter(|group| group.transaction == transactional);
                let expected: i64 = matching.clone().map(|group| group.rows).sum();
                if expected == 0 {
                    continue;
                }
                let mut delete = QueryBuilder::<Sqlite>::new(if transactional {
                    "DELETE FROM history_executions WHERE transaction_id IN (SELECT transaction_id FROM history_executions WHERE transaction_id IN ("
                } else {
                    "DELETE FROM history_executions WHERE transaction_id IS NULL AND execution_id IN ("
                });
                let mut ids = delete.separated(", ");
                for group in matching {
                    ids.push_bind(group.id.to_string());
                }
                // A transaction must still have the same membership and be
                // entirely terminal. A stale batch is rolled back as a unit.
                delete.push(if transactional {
                    ") GROUP BY transaction_id HAVING MIN(CASE WHEN "
                } else {
                    ") AND "
                });
                let (before, after) = ELIGIBLE.split_once('?').unwrap();
                delete.push(before).push_bind(plan.cutoff).push(after);
                if transactional {
                    delete.push(" THEN 1 ELSE 0 END) = 1)");
                }
                if delete.build().execute(&mut *tx).await?.rows_affected() != expected as u64 {
                    return Err(HistoryStoreError::StaleCleanup);
                }
            }
            tx.commit().await?;
        }
        if let Some(days) = plan.days {
            sqlx::query("INSERT OR REPLACE INTO sql_retention(id, days) VALUES (1, ?)")
                .bind(i64::from(days.get()))
                .execute(&self.pool)
                .await?;
        }
        Ok(CleanupResult::Removed(plan.count))
    }
}
