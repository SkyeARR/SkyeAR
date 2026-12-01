//! Notification sink port decoupling domain alerts from concrete engines.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_resilience::{Cancellation, Deadline};
use core_time::BoxFuture;
use core_types::{ComponentId, CorrelationId, OperationId, WallTimeMs};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Severity level for a [`Notification`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum NotificationLevel {
    /// Informational event.
    Info,
    /// Degraded condition or warning.
    Warning,
    /// Critical alert requiring attention.
    Critical,
}

/// Structured notification event emitted through [`NotificationSink`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    /// Operation identifier that emitted the notification.
    pub operation_id: OperationId,
    /// Optional correlation identifier.
    pub correlation_id: Option<CorrelationId>,
    /// Emitting component.
    pub source: ComponentId,
    /// Severity level.
    pub level: NotificationLevel,
    /// Short summary title.
    pub title: String,
    /// Detailed message body.
    pub message: String,
    /// Timestamp when the notification was created.
    pub wall_time: WallTimeMs,
}

/// Errors returned by [`NotificationSink::notify`].
#[derive(Debug, Error)]
pub enum NotificationError {
    /// Operation was cancelled.
    #[error("notification cancelled")]
    Cancelled,
    /// Operation exceeded its deadline.
    #[error("notification timed out")]
    Timeout,
    /// Downstream notification sink is unavailable.
    #[error("notification sink unavailable: {message}")]
    Unavailable {
        /// Failure summary.
        message: String,
    },
}

impl ClassifiedError for NotificationError {
    fn class(&self) -> FailureClass {
        match self {
            Self::Cancelled => FailureClass::Cancelled,
            Self::Timeout => FailureClass::Timeout,
            Self::Unavailable { .. } => FailureClass::DependencyUnavailable,
        }
    }

    fn retryable(&self) -> bool {
        self.class().is_default_retryable()
    }
}

/// Port for emitting domain/system notifications without coupling to concrete engines.
pub trait NotificationSink: Send + Sync + 'static {
    /// Dispatches `notification` before `deadline` unless `cancellation` fires.
    fn notify<'a>(
        &'a self,
        notification: &'a Notification,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<(), NotificationError>>;
}
