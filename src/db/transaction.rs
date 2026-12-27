use async_trait::async_trait;
use futures_util::future::BoxFuture;

use crate::profile::DatabaseKind;

use super::{
    DatabaseError, ErrorCategory,
    mutation::{MutationResult, RelationMutationRequest},
    query::QueryOutcome,
};

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum TransactionRequest {
    Execute {
        query_generation: u64,
        sql: String,
        cancel: tokio::sync::oneshot::Receiver<()>,
        reply: tokio::sync::oneshot::Sender<Result<QueryOutcome, TransactionError>>,
    },
    Page {
        history: Option<Box<crate::history::ManualPageHistory>>,
        source_sql: String,
        dialect: crate::sql::SqlDialect,
        filter: Option<crate::model::data_query::DataQueryOptions>,
        count_sql: String,
        page: crate::model::pagination::PageRequest,
        cancel: tokio::sync::oneshot::Receiver<()>,
        reply: tokio::sync::oneshot::Sender<
            Result<(QueryOutcome, crate::model::pagination::ResultPagination), TransactionError>,
        >,
    },
    RelationMutation {
        request: RelationMutationRequest,
        cancel: tokio::sync::oneshot::Receiver<()>,
        reply: tokio::sync::oneshot::Sender<Result<MutationResult, TransactionError>>,
    },
    Commit {
        reply: tokio::sync::oneshot::Sender<Result<(), TransactionError>>,
    },
    Rollback {
        reply: tokio::sync::oneshot::Sender<Result<(), TransactionError>>,
    },
    Shutdown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerDisposition {
    Committed,
    RolledBack,
    CancelledAndRolledBack,
    ImplicitlyEnded,
    Quarantine,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransactionError(pub String);

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationMutationCategory {
    Conflict,
    UnsupportedComparison,
    TypeMismatch,
    Constraint,
    ConnectionUnknown,
    InvalidRequest,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct RelationMutationDiagnostic {
    pub category: RelationMutationCategory,
    pub sqlstate: Option<String>,
    pub operation: String,
    pub relation: String,
    pub context: Option<String>,
    pub message: String,
}

impl RelationMutationDiagnostic {
    pub fn safe_message(&self) -> String {
        let mut message = format!("{} on {}: {}", self.operation, self.relation, self.message);
        if let Some(context) = &self.context {
            message.push_str(&format!(" ({context})"));
        }
        if let Some(sqlstate) = &self.sqlstate {
            message.push_str(&format!(" (SQLSTATE {sqlstate})"));
        }
        message
    }
}

const RELATION_DIAGNOSTIC_PREFIX: &str = "[lazydb-relation-diagnostic]";

impl TransactionError {
    pub(crate) fn sqlx_commit(kind: DatabaseKind, error: sqlx::Error) -> Self {
        let message = error.to_string();
        let error = DatabaseError::from_sqlx(error, ErrorCategory::Sql);
        Self::connection_failure(kind, "commit", &error).unwrap_or(Self(message))
    }

    pub(crate) fn sqlx_execute(kind: DatabaseKind, error: DatabaseError) -> Self {
        Self::connection_failure(kind, "execute", &error).unwrap_or_else(|| error.into())
    }

    // The worker needs a typed indication that the server reply was lost.
    // Keep raw transport messages and server DETAIL out of the diagnostic.
    fn connection_failure(
        kind: DatabaseKind,
        operation: &str,
        error: &DatabaseError,
    ) -> Option<Self> {
        let sqlstate = error.code.as_deref().filter(|code| {
            code.len() == 5
                && code
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
                && (code.starts_with("08") || *code == "40003")
        });
        if error.category != ErrorCategory::Network && sqlstate.is_none() {
            return None;
        }
        let driver = super::descriptor::descriptor(kind).display_name;
        Some(Self::relation(RelationMutationDiagnostic {
            category: RelationMutationCategory::ConnectionUnknown,
            sqlstate: sqlstate.map(str::to_owned),
            operation: operation.into(),
            relation: format!("{driver} transaction"),
            context: None,
            message: format!("{operation} outcome is unknown. Verify the result before retrying"),
        }))
    }

    pub fn history_snapshot(&self) -> super::HistoryErrorSnapshot {
        if let Some(diagnostic) = self.relation_diagnostic() {
            return super::HistoryErrorSnapshot {
                category: match diagnostic.category {
                    RelationMutationCategory::Constraint => super::ErrorCategory::Constraint,
                    RelationMutationCategory::ConnectionUnknown => super::ErrorCategory::Network,
                    RelationMutationCategory::UnsupportedComparison => {
                        super::ErrorCategory::Unsupported
                    }
                    RelationMutationCategory::Conflict
                    | RelationMutationCategory::TypeMismatch
                    | RelationMutationCategory::InvalidRequest => super::ErrorCategory::Sql,
                },
                code: diagnostic.sqlstate,
                message: diagnostic.message,
            };
        }
        super::HistoryErrorSnapshot {
            category: super::ErrorCategory::Internal,
            code: None,
            message: self.0.clone(),
        }
    }

    pub fn relation(diagnostic: RelationMutationDiagnostic) -> Self {
        // This is an internal bridge format. It deliberately contains only the
        // already-redacted, actionable fields and never server DETAIL/values.
        let payload =
            serde_json::to_string(&diagnostic).expect("relation diagnostic is serializable");
        Self(format!("{RELATION_DIAGNOSTIC_PREFIX}{payload}"))
    }

    pub fn relation_diagnostic(&self) -> Option<RelationMutationDiagnostic> {
        serde_json::from_str(self.0.strip_prefix(RELATION_DIAGNOSTIC_PREFIX)?).ok()
    }
}

impl std::fmt::Display for TransactionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<DatabaseError> for TransactionError {
    fn from(error: DatabaseError) -> Self {
        Self(error.output_message())
    }
}

#[async_trait]
pub trait TransactionBackend: Send + 'static {
    async fn begin(&mut self) -> Result<(), TransactionError>;
    async fn execute(&mut self, sql: &str) -> Result<QueryOutcome, TransactionError>;
    async fn relation_mutation(
        &mut self,
        _request: RelationMutationRequest,
    ) -> Result<MutationResult, TransactionError> {
        Err(TransactionError(
            "relation mutations are not supported by this backend yet".into(),
        ))
    }
    async fn commit(&mut self) -> Result<(), TransactionError>;
    /// Whether a rejected commit retains a session that can only be rolled back.
    fn commit_failure_requires_rollback(&self, _error: &TransactionError) -> bool {
        false
    }
    async fn rollback(&mut self) -> Result<(), TransactionError>;
    async fn cancel(&mut self) -> Result<(), TransactionError>;
    fn depth(&self) -> usize;
    fn force_close(self) -> BoxFuture<'static, Result<(), TransactionError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlx_transaction_transport_failures_keep_category_without_driver_text() {
        for kind in [
            DatabaseKind::Postgres,
            DatabaseKind::MySql,
            DatabaseKind::MariaDb,
        ] {
            for error in [
                sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into()),
                sqlx::Error::Tls(Box::new(std::io::Error::other("private transport detail"))),
                sqlx::Error::Protocol("private transport detail".into()),
            ] {
                let error = TransactionError::sqlx_commit(kind, error);
                assert_eq!(error.history_snapshot().category, ErrorCategory::Network);
                let diagnostic = error.relation_diagnostic().unwrap();
                assert!(
                    diagnostic
                        .safe_message()
                        .contains("commit outcome is unknown")
                );
                assert!(!error.0.contains("private transport detail"));
            }
            let error = DatabaseError::from_sqlx(
                sqlx::Error::Protocol("private transport detail".into()),
                ErrorCategory::Sql,
            );
            let error = TransactionError::sqlx_execute(kind, error);
            assert_eq!(error.history_snapshot().category, ErrorCategory::Network);
            assert!(!error.0.contains("private transport detail"));
        }
    }

    #[test]
    fn sqlx_transaction_uses_sqlstate_and_keeps_ordinary_error_formatting() {
        let kind = DatabaseKind::Postgres;
        let mut error = DatabaseError {
            category: ErrorCategory::Sql,
            code: Some("42P01".into()),
            message: "relation \"connection lost\" does not exist".into(),
            diagnostic: Some(Box::new(super::super::DatabaseDiagnostic {
                detail: Some("private detail".into()),
                ..Default::default()
            })),
        };
        let formatted = error.output_message();
        let ordinary = TransactionError::sqlx_execute(kind, error.clone());
        assert_eq!(ordinary.0, formatted);
        assert!(ordinary.relation_diagnostic().is_none());
        let failure = sqlx::Error::RowNotFound;
        let formatted = failure.to_string();
        assert_eq!(TransactionError::sqlx_commit(kind, failure).0, formatted);

        for code in ["08006", "08S01", "40003"] {
            error.code = Some(code.into());
            let failure = TransactionError::sqlx_execute(kind, error.clone());
            let snapshot = failure.history_snapshot();
            assert_eq!(snapshot.category, ErrorCategory::Network);
            assert_eq!(snapshot.code.as_deref(), Some(code));
            assert!(!failure.0.contains("private detail"));
        }
    }

    #[test]
    fn relation_diagnostic_round_trips_sqlstate_and_safe_context() {
        let error = TransactionError::relation(RelationMutationDiagnostic {
            category: RelationMutationCategory::Constraint,
            sqlstate: Some("23505".into()),
            operation: "insert".into(),
            relation: "public.items".into(),
            context: Some("row mutation".into()),
            message: "insert failed".into(),
        });
        let diagnostic = error.relation_diagnostic().unwrap();
        assert_eq!(diagnostic.sqlstate.as_deref(), Some("23505"));
        assert_eq!(
            diagnostic.safe_message(),
            "insert on public.items: insert failed (row mutation) (SQLSTATE 23505)"
        );
        assert!(!error.0.contains("DETAIL"));
    }
}
