use uuid::Uuid;

use crate::sql::SqlDialect;

use super::transaction::{DeferredTransactionPrompt, TransactionExitChoice};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TransactionReviewFocus {
    SqlPreview,
    Commit,
    Rollback,
    #[default]
    Cancel,
}

impl TransactionReviewFocus {
    pub fn next(self) -> Self {
        match self {
            Self::SqlPreview => Self::Commit,
            Self::Commit => Self::Rollback,
            Self::Rollback => Self::Cancel,
            Self::Cancel => Self::SqlPreview,
        }
    }

    pub fn previous(self) -> Self {
        match self {
            Self::SqlPreview => Self::Cancel,
            Self::Commit => Self::SqlPreview,
            Self::Rollback => Self::Commit,
            Self::Cancel => Self::Rollback,
        }
    }

    pub fn choice(self) -> Option<TransactionExitChoice> {
        match self {
            Self::SqlPreview => None,
            Self::Commit => Some(TransactionExitChoice::Commit),
            Self::Rollback => Some(TransactionExitChoice::Rollback),
            Self::Cancel => Some(TransactionExitChoice::Cancel),
        }
    }
}

/// The write context that produced a review, rechecked just before commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReviewTarget {
    pub target: crate::model::execution_target::ExecutionTarget,
    pub connection: Option<crate::identity::ConnectionIdentity>,
    pub environment: crate::profile::Environment,
    pub read_only: bool,
    pub kind: crate::profile::DatabaseKind,
    pub relation: Option<crate::model::relation::RelationKey>,
    pub metadata: Option<(
        crate::db::mutation::MetadataFingerprint,
        std::collections::BTreeSet<usize>,
    )>,
    pub generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransactionReviewState {
    pub(crate) target: Option<Box<ReviewTarget>>,
    pub(crate) summary: Vec<String>,
    pub tab_id: Uuid,
    pub prompt: Option<DeferredTransactionPrompt>,
    pub focus: TransactionReviewFocus,
    pub editor_session_id: Uuid,
    pub sql: String,
    pub dialect: SqlDialect,
    pub edit_snapshot: Option<String>,
    pub transaction_generation: u64,
}
