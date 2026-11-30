//! Clock abstraction separating wall-clock time from monotonic time.

#![forbid(unsafe_code)]

use core_types::WallTimeMs;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Boxed future alias used by object-safe [`Clock`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Monotonic timestamp relative to a clock's origin.
///
/// Never compare persisted monotonic timestamps across process restarts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct MonotonicInstant(u128);

impl MonotonicInstant {
    /// Creates a `MonotonicInstant` from nanoseconds since the clock origin.
    pub const fn from_nanos(nanos: u128) -> Self {
        Self(nanos)
    }

    /// Returns nanoseconds since the clock origin.
    pub const fn as_nanos(self) -> u128 {
        self.0
    }

    /// Advances the instant by `duration`, saturating at `u128::MAX`.
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration.as_nanos()).map(Self)
    }

    /// Returns the elapsed duration since `earlier`, saturating at zero.
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        let diff = self.0.saturating_sub(earlier.0);
        let secs = u64::try_from(diff / 1_000_000_000).unwrap_or(u64::MAX);
        let nanos = (diff % 1_000_000_000) as u32;
        Duration::new(secs, nanos)
    }
}

/// Paired wall-clock and monotonic timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimePoint {
    /// Wall-clock time for audit logs, day boundaries, and external events.
    pub wall: WallTimeMs,
    /// Monotonic time for timeouts, cooldowns, and latency measurement.
    pub mono: MonotonicInstant,
}

/// Cooperative cancellation handle backed by [`CancellationToken`].
#[derive(Clone, Debug, Default)]
pub struct Cancellation {
    token: CancellationToken,
}

impl Cancellation {
    /// Creates a new uncancelled handle.
    pub fn new() -> Self {
        Self {
            token: CancellationToken::new(),
        }
    }

    /// Triggers cancellation for this handle and all child handles.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Creates a child handle that is cancelled when this parent is cancelled.
    pub fn child(&self) -> Self {
        Self {
            token: self.token.child_token(),
        }
    }

    /// Waits asynchronously until cancellation is requested.
    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }
}

/// Errors returned by clock sleep operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum TimeError {
    /// The sleep was interrupted because the cancellation handle fired.
    #[error("sleep cancelled")]
    Cancelled,
}

/// Abstract clock providing both wall time and monotonic time.
pub trait Clock: Send + Sync + 'static {
    /// Samples the current [`TimePoint`].
    fn now(&self) -> TimePoint;

    /// Returns the monotonic duration elapsed since `since`.
    fn elapsed(&self, since: MonotonicInstant) -> Duration {
        self.now().mono.saturating_duration_since(since)
    }

    /// Sleeps until `deadline` or until `cancellation` is triggered.
    fn sleep_until<'a>(
        &'a self,
        deadline: MonotonicInstant,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<(), TimeError>>;
}

/// Production clock backed by `SystemTime`, `Instant`, and `tokio::time::sleep`.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    /// Creates a new `SystemClock` anchored at the current `Instant`.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> TimePoint {
        let wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let mono_nanos = self.origin.elapsed().as_nanos();
        TimePoint {
            wall: WallTimeMs::new(wall_ms),
            mono: MonotonicInstant::from_nanos(mono_nanos),
        }
    }

    fn sleep_until<'a>(
        &'a self,
        deadline: MonotonicInstant,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<(), TimeError>> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(TimeError::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(self.now().mono);
            if remaining.is_zero() {
                return Ok(());
            }
            tokio::select! {
                _ = cancellation.cancelled() => Err(TimeError::Cancelled),
                _ = tokio::time::sleep(remaining) => Ok(()),
            }
        })
    }
}

/// Deterministic clock controlled manually in tests.
#[derive(Clone, Debug)]
pub struct ManualClock {
    state: Arc<Mutex<TimePoint>>,
}

impl ManualClock {
    /// Creates a `ManualClock` initialized at `initial`.
    pub fn new(initial: TimePoint) -> Self {
        Self {
            state: Arc::new(Mutex::new(initial)),
        }
    }

    /// Advances both wall and monotonic clocks by `duration`.
    pub fn advance(&self, duration: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let delta_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        guard.wall = guard
            .wall
            .checked_add_ms(delta_ms)
            .unwrap_or(WallTimeMs::new(u64::MAX));
        guard.mono = guard
            .mono
            .checked_add(duration)
            .unwrap_or(MonotonicInstant::from_nanos(u128::MAX));
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TimePoint {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sleep_until<'a>(
        &'a self,
        deadline: MonotonicInstant,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<(), TimeError>> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(TimeError::Cancelled);
            }
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if deadline > guard.mono {
                let delta = deadline.saturating_duration_since(guard.mono);
                let delta_ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
                guard.wall = guard
                    .wall
                    .checked_add_ms(delta_ms)
                    .unwrap_or(WallTimeMs::new(u64::MAX));
                guard.mono = deadline;
            }
            Ok(())
        })
    }
}

/// Test clock that automatically advances by a fixed step on every `now()` call.
#[derive(Clone, Debug)]
pub struct AdvancingTestClock {
    state: Arc<Mutex<TimePoint>>,
    step: Duration,
}

impl AdvancingTestClock {
    /// Creates an `AdvancingTestClock` starting at `initial` and advancing by `step` per read.
    pub fn new(initial: TimePoint, step: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(initial)),
            step,
        }
    }
}

impl Clock for AdvancingTestClock {
    fn now(&self) -> TimePoint {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let current = *guard;
        let delta_ms = u64::try_from(self.step.as_millis()).unwrap_or(u64::MAX);
        guard.wall = guard
            .wall
            .checked_add_ms(delta_ms)
            .unwrap_or(WallTimeMs::new(u64::MAX));
        guard.mono = guard
            .mono
            .checked_add(self.step)
            .unwrap_or(MonotonicInstant::from_nanos(u128::MAX));
        current
    }

    fn sleep_until<'a>(
        &'a self,
        deadline: MonotonicInstant,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<(), TimeError>> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(TimeError::Cancelled);
            }
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if deadline > guard.mono {
                let delta = deadline.saturating_duration_since(guard.mono);
                let delta_ms = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
                guard.wall = guard
                    .wall
                    .checked_add_ms(delta_ms)
                    .unwrap_or(WallTimeMs::new(u64::MAX));
                guard.mono = deadline;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_advances_deterministically() {
        let initial = TimePoint {
            wall: WallTimeMs::new(1_000),
            mono: MonotonicInstant::from_nanos(0),
        };
        let clock = ManualClock::new(initial);
        clock.advance(Duration::from_millis(250));
        let now = clock.now();
        assert_eq!(now.wall, WallTimeMs::new(1_250));
        assert_eq!(clock.elapsed(initial.mono), Duration::from_millis(250));
    }

    #[test]
    fn advancing_test_clock_steps_on_each_read() {
        let initial = TimePoint {
            wall: WallTimeMs::new(0),
            mono: MonotonicInstant::from_nanos(0),
        };
        let clock = AdvancingTestClock::new(initial, Duration::from_millis(10));
        assert_eq!(clock.now().wall, WallTimeMs::new(0));
        assert_eq!(clock.now().wall, WallTimeMs::new(10));
    }
}
