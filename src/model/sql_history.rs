use crate::db::ErrorCategory;
use uuid::Uuid;

/// The state of one SQL execution as observed by LazyDB.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryExecutionStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    Interrupted,
    NotExecuted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryResultCertainty {
    Confirmed,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryTransactionOutcome {
    NotApplicable,
    Pending,
    AutoCommitted,
    Committed,
    RolledBack,
    RolledBackToSavepoint,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionHistory {
    pub metadata_only: bool,
    pub execution_id: Uuid,
    pub operation_id: Uuid,
    pub transaction_id: Option<Uuid>,
    /// Statement sent to the driver, or the safe MongoDB summary.
    pub sql: String,
    /// Original SQL when LazyDB generated the page or count statement.
    pub source_sql: Option<String>,
    /// Store only a fixed category. Driver messages can contain values or credentials.
    pub error_category: Option<ErrorCategory>,
    pub status: HistoryExecutionStatus,
    pub certainty: HistoryResultCertainty,
    pub transaction_outcome: HistoryTransactionOutcome,
    pub affected_rows: Option<u64>,
    pub returned_rows: Option<usize>,
    pub requested_at: i64,
    pub elapsed_millis: Option<u128>,
    pub profile_id: Option<Uuid>,
    pub database: Option<String>,
    pub schema: Option<String>,
    #[doc(hidden)]
    pub language: HistoryLanguage,
    pub mongo_command: Option<String>,
}

impl ExecutionHistory {
    pub(crate) fn running(
        operation_id: Uuid,
        transaction_id: Option<Uuid>,
        target: &crate::model::execution_target::ExecutionTarget,
        sql: String,
        source_sql: Option<String>,
        language: HistoryLanguage,
    ) -> Self {
        Self {
            metadata_only: false,
            execution_id: Uuid::new_v4(),
            operation_id,
            transaction_id,
            sql,
            source_sql,
            status: HistoryExecutionStatus::Running,
            certainty: HistoryResultCertainty::Confirmed,
            transaction_outcome: if transaction_id.is_some() {
                HistoryTransactionOutcome::Pending
            } else {
                HistoryTransactionOutcome::NotApplicable
            },
            affected_rows: None,
            returned_rows: None,
            requested_at: chrono::Utc::now().timestamp_millis(),
            elapsed_millis: None,
            error_category: None,
            profile_id: Some(target.profile_id),
            database: Some(target.database.clone()),
            schema: target.schema.clone(),
            language,
            mongo_command: None,
        }
    }

    pub(crate) fn redact(&mut self) {
        self.metadata_only = true;
        self.sql = String::new();
        self.source_sql = None;
        self.database = None;
        self.schema = None;
        self.error_category = None;
        self.mongo_command = None;
    }

    pub fn display_sql(&self) -> &str {
        if self.metadata_only {
            return "";
        }
        self.source_sql.as_deref().unwrap_or(&self.sql)
    }

    pub(crate) fn row_sql(&self, detail: bool) -> &str {
        if detail && !self.metadata_only {
            &self.sql
        } else {
            self.display_sql()
        }
    }

    pub(crate) fn is_count_step(&self) -> bool {
        self.sql
            .split_ascii_whitespace()
            .nth(1)
            .is_some_and(|projection| projection.eq_ignore_ascii_case("COUNT(*)"))
    }

    pub(crate) fn is_page_step(&self) -> bool {
        self.sql.split_ascii_whitespace().nth(1) == Some("*")
    }

    pub(crate) fn source_label(&self, detail: bool) -> &'static str {
        if self.metadata_only {
            return "Metadata only";
        }
        match self.language {
            HistoryLanguage::Sql if detail && self.is_count_step() => "Count SQL",
            HistoryLanguage::Sql if detail && self.is_page_step() => "Page SQL",
            HistoryLanguage::Sql if detail => "Executed SQL",
            HistoryLanguage::Sql if self.source_sql.is_some() => "Original SQL",
            HistoryLanguage::Sql => "Archived SQL",
            HistoryLanguage::Rest => "REST request",
            HistoryLanguage::Mongo => "MongoDB summary",
        }
    }

    pub(crate) fn draft_sql(&self, detail: bool) -> Option<&str> {
        let sql = self.row_sql(detail);
        (self.language == HistoryLanguage::Sql && !sql.trim().is_empty()).then_some(sql)
    }
}

pub(crate) fn error_category_name(category: ErrorCategory) -> &'static str {
    match category {
        ErrorCategory::Configuration => "configuration",
        ErrorCategory::Authentication => "authentication",
        ErrorCategory::Network => "network",
        ErrorCategory::Permission => "permission",
        ErrorCategory::Sql => "sql",
        ErrorCategory::Constraint => "constraint",
        ErrorCategory::Unsupported => "unsupported",
        ErrorCategory::Cancelled => "cancelled",
        ErrorCategory::Internal => "internal",
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryLanguage {
    #[default]
    Sql,
    Mongo,
    Rest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MongoCommandHistory {
    pub execution_id: Uuid,
    pub profile_id: Uuid,
    pub database: String,
    pub command_name: String,
    pub status: HistoryExecutionStatus,
    pub certainty: HistoryResultCertainty,
    pub returned_documents: Option<usize>,
    pub elapsed_millis: Option<u128>,
    /// Sensitive principal and credential management payloads are never stored.
    pub redacted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HistoryEvent {
    Finished {
        status: HistoryExecutionStatus,
        certainty: HistoryResultCertainty,
        affected_rows: Option<u64>,
        returned_rows: Option<usize>,
    },
    TransactionResolved {
        outcome: HistoryTransactionOutcome,
    },
    ClearOutcome,
}

/// Pure projection of lifecycle facts onto the history row.
///
/// Runtime events can arrive out of order: for example a cancellation request
/// may race with a confirmed database completion. Once a confirmed terminal
/// result exists, a weaker late result must not replace it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryEventReducer {
    execution: ExecutionHistory,
}

impl HistoryEventReducer {
    pub fn new(execution: ExecutionHistory) -> Self {
        Self { execution }
    }

    pub fn execution(&self) -> &ExecutionHistory {
        &self.execution
    }

    pub fn apply(&mut self, event: HistoryEvent) {
        match event {
            HistoryEvent::Finished {
                status,
                certainty,
                affected_rows,
                returned_rows,
            } => {
                if !confirmed_terminal(&self.execution)
                    || certainty == HistoryResultCertainty::Confirmed
                {
                    self.execution.status = status;
                    self.execution.error_category = None;
                    self.execution.certainty = certainty;
                    self.execution.affected_rows = affected_rows;
                    self.execution.returned_rows = returned_rows;
                }
            }
            HistoryEvent::TransactionResolved { outcome } => {
                self.execution.transaction_outcome = outcome;
            }
            // Clearing the in-memory transaction prompt must not rewrite the
            // durable fact that a commit/rollback outcome was unknown.
            HistoryEvent::ClearOutcome => {}
        }
    }
}

fn confirmed_terminal(execution: &ExecutionHistory) -> bool {
    execution.certainty == HistoryResultCertainty::Confirmed
        && matches!(
            execution.status,
            HistoryExecutionStatus::Succeeded
                | HistoryExecutionStatus::Failed
                | HistoryExecutionStatus::TimedOut
                | HistoryExecutionStatus::Cancelled
                | HistoryExecutionStatus::Interrupted
                | HistoryExecutionStatus::NotExecuted
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_terminal_result_is_not_replaced_by_unknown_result() {
        let mut reducer = HistoryEventReducer::new(ExecutionHistory {
            metadata_only: false,
            execution_id: Uuid::nil(),
            operation_id: Uuid::nil(),
            transaction_id: None,
            sql: "select 1".into(),
            source_sql: None,
            error_category: None,
            status: HistoryExecutionStatus::Succeeded,
            certainty: HistoryResultCertainty::Confirmed,
            transaction_outcome: HistoryTransactionOutcome::NotApplicable,
            affected_rows: None,
            returned_rows: Some(1),
            requested_at: 0,
            elapsed_millis: None,
            profile_id: None,
            database: None,
            schema: None,
            language: HistoryLanguage::Sql,
            mongo_command: None,
        });
        reducer.apply(HistoryEvent::Finished {
            status: HistoryExecutionStatus::Cancelled,
            certainty: HistoryResultCertainty::Unknown,
            affected_rows: None,
            returned_rows: None,
        });
        assert_eq!(
            reducer.execution().status,
            HistoryExecutionStatus::Succeeded
        );
    }
}
