//! Resilience primitives for deadlines, cancellation, and command contexts.

#![forbid(unsafe_code)]

use core_time::{Clock, MonotonicInstant};
use core_types::{CorrelationId, OperationId};
use std::time::Duration;

pub use core_time::Cancellation;

/// Monotonic deadline for a bounded command or port operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Deadline {
    instant: MonotonicInstant,
}

impl Deadline {
    /// Creates a deadline at an exact monotonic instant.
    pub const fn at(instant: MonotonicInstant) -> Self {
        Self { instant }
    }

    /// Creates a deadline relative to a clock's current monotonic time.
    pub fn after(clock: &dyn Clock, duration: Duration) -> Self {
        let now = clock.now().mono;
        let instant = now
            .checked_add(duration)
            .unwrap_or(MonotonicInstant::from_nanos(u128::MAX));
        Self { instant }
    }

    /// Returns the underlying monotonic instant.
    pub const fn as_instant(self) -> MonotonicInstant {
        self.instant
    }

    /// Returns `true` if `now` is at or past the deadline.
    pub fn is_expired(self, now: MonotonicInstant) -> bool {
        now >= self.instant
    }

    /// Returns the remaining duration until the deadline, or zero if expired.
    pub fn remaining(self, now: MonotonicInstant) -> Duration {
        self.instant.saturating_duration_since(now)
    }
}

/// Shared execution context passed to mutating domain commands.
#[derive(Clone, Debug)]
pub struct CommandContext {
    /// Unique operation identifier for tracing, journaling, and idempotency.
    pub operation_id: OperationId,
    /// Optional correlation identifier linking related operations.
    pub correlation_id: Option<CorrelationId>,
    /// Monotonic deadline bounding the command.
    pub deadline: Deadline,
    /// Cooperative cancellation handle.
    pub cancellation: Cancellation,
}
