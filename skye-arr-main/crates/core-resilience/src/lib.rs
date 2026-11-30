    /// Underlying monotonic instant.
    pub const fn as_instant(self) -> MonotonicInstant {
        self.0
    }

    /// Returns `true` if `now` is at or past the deadline.
    pub fn is_expired(self, now: MonotonicInstant) -> bool {
        now >= self.0
    }

    /// Returns the remaining duration until the deadline, or zero if expired.
    pub fn remaining(self, now: MonotonicInstant) -> Duration {
        self.0.saturating_duration_since(now)
    }
}

/// Shared execution context passed to mutating domain commands.
#[derive(Clone, Debug)]
pub struct CommandContext {
    /// Unique operation identifier for tracing, journaling, and idempotency.
    pub operation_id: core_types::OperationId,
    /// Optional correlation identifier linking related operations.
    pub correlation_id: Option<core_types::CorrelationId>,
    /// Monotonic deadline bounding the command.
    pub deadline: Deadline,
    /// Cooperative cancellation handle.
    pub cancellation: Cancellation,
}