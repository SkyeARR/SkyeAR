//! Error types for the regime domain.

use core_error::{ClassifiedError, FailureClass};
use core_journal::JournalError;
use core_lifecycle::LifecycleError;
use core_policy::PolicyError;
use core_store::{SnapshotError, StoreError};
use core_store::StoreError;
use thiserror::Error;

/// Errors returned by [`crate::RegimeService`] operations.
#[derive(Debug, Error)]
pub enum RegimeError {
    /// Policy validation failed.
    #[error(transparent)]
    Policy(#[from] PolicyError),
    /// Regime state persistence failed.
    #[error(transparent)]
    Persistence(#[from] StoreError),
    /// Regime event journaling failed.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// Lifecycle gate rejected the operation.
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
    /// Operation was cancelled.
    #[error("regime operation cancelled")]
    Cancelled,
    /// Operation exceeded its deadline.
    #[error("regime operation timed out")]
    Timeout,
}

impl From<SnapshotError> for RegimeError {
    fn from(error: SnapshotError) -> Self {
        Self::Persistence(StoreError::Validation(error))
    }
}

impl ClassifiedError for RegimeError {
    fn class(&self) -> FailureClass {
        match self {
            Self::Policy(e) => e.class(),
            Self::Persistence(e) => e.class(),
            Self::Journal(e) => e.class(),
            Self::Lifecycle(e) => e.class(),
            Self::Cancelled => FailureClass::Cancelled,
            Self::Timeout => FailureClass::Timeout,
        }
    }

    fn retryable(&self) -> bool {
        match self {
            Self::Policy(e) => e.retryable(),
            Self::Persistence(e) => e.retryable(),
            Self::Journal(e) => e.retryable(),
            Self::Lifecycle(e) => e.retryable(),
            Self::Cancelled => false,
            Self::Timeout => true,
        }
    }
}
