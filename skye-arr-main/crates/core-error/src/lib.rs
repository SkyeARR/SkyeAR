//! Shared failure classification and classified error trait.

#![forbid(unsafe_code)]

use core_types::OperationId;

/// Canonical failure classification shared across domains and ports.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FailureClass {
    /// Caller supplied invalid or malformed input.
    InvalidInput,
    /// Operation was rejected by policy or guardrails.
    PolicyRejected,
    /// State conflict or optimistic concurrency failure.
    Conflict,
    /// Operation was cancelled via cancellation token.
    Cancelled,
    /// Operation exceeded its deadline.
    Timeout,
    /// Downstream dependency or transport is unavailable.
    DependencyUnavailable,
    /// Bounded queue, buffer, or quota capacity was exceeded.
    CapacityExceeded,
    /// Durable persistence write or read failed.
    PersistenceFailure,
    /// Cryptographic digest or commitment verification failed.
    IntegrityFailure,
    /// Checked arithmetic overflow, underflow, or division by zero.
    ArithmeticFailure,
    /// Component or runtime is shutting down.
    ShuttingDown,
    /// Unexpected internal invariant violation.
    InternalInvariant,
}

impl FailureClass {
    /// Returns whether this failure class is generally safe to retry by default.
    pub const fn is_default_retryable(self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::DependencyUnavailable | Self::Conflict
        )
    }
}

/// Common metadata trait for domain and adapter error enums.
///
/// Fallible public APIs implementing this trait should document:
/// - what inputs are validated,
/// - whether state changed on error,
/// - whether retry is safe, and
/// - whether replay requires the same idempotency key.
pub trait ClassifiedError: std::error::Error + Send + Sync + 'static {
    /// Returns the canonical failure class for this error.
    fn class(&self) -> FailureClass;

    /// Returns whether retrying the failed operation is safe.
    fn retryable(&self) -> bool;

    /// Returns the associated operation identifier, if any.
    fn operation_id(&self) -> Option<&OperationId> {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::fmt;

    #[derive(Debug)]
    struct SampleError(OperationId);

    impl fmt::Display for SampleError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "sample timeout for {}", self.0)
        }
    }

    impl std::error::Error for SampleError {}

    impl ClassifiedError for SampleError {
        fn class(&self) -> FailureClass {
            FailureClass::Timeout
        }

        fn retryable(&self) -> bool {
            self.class().is_default_retryable()
        }

        fn operation_id(&self) -> Option<&OperationId> {
            Some(&self.0)
        }
    }

    #[test]
    fn classified_error_reports_class_and_operation_id() {
        let op = OperationId::new_generated();
        let err = SampleError(op.clone());
        assert_eq!(err.class(), FailureClass::Timeout);
        assert!(err.retryable());
        assert_eq!(err.operation_id(), Some(&op));
    }
}
