//! Shared health projections, component status, and lock-free/lightweight statistics.

#![forbid(unsafe_code)]

use core_lifecycle::LifecycleState;
use core_types::{ComponentId, WallTimeMs};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

/// Aggregate health classification for a component.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum Health {
    /// Component is operating normally.
    Healthy,
    /// Component is operating with reduced capacity or elevated errors.
    Degraded,
    /// Component cannot serve its primary purpose.
    Unhealthy,
    /// Component is draining or flushing for shutdown.
    Stopping,
    /// Component has stopped.
    Stopped,
}

/// Typed detail value in [`ComponentStatus`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum StatusValue {
    /// Textual detail.
    Text(String),
    /// Signed integer metric.
    Int(i64),
    /// Unsigned integer metric.
    Uint(u64),
    /// Boolean flag.
    Bool(bool),
}

/// Read-only status projection for a component.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComponentStatus {
    /// Component identifier.
    pub component: ComponentId,
    /// Component version string.
    pub version: String,
    /// Current health classification.
    pub health: Health,
    /// Current lifecycle state.
    pub lifecycle: LifecycleState,
    /// Component uptime.
    pub uptime: Duration,
    /// Number of currently active operations.
    pub active_operations: u64,
    /// Optional bounded queue depth.
    pub queue_depth: Option<u64>,
    /// Timestamp of the last successful operation.
    pub last_success: Option<WallTimeMs>,
    /// Timestamp of the last failed operation.
    pub last_failure: Option<WallTimeMs>,
    /// Structured key-value details.
    pub details: BTreeMap<String, StatusValue>,
}

/// Running mean and variance accumulator using Welford's online algorithm.
#[derive(Clone, Copy, Debug, Default)]
pub struct Welford {
    count: u64,
    mean: f64,
    m2: f64,
}

impl Welford {
    /// Creates an empty accumulator.
    pub const fn new() -> Self {
        Self {
            count: 0,
            mean: 0.0,
            m2: 0.0,
        }
    }

    /// Records a new sample.
    pub fn record(&mut self, value: f64) {
        self.count = self.count.saturating_add(1);
        let delta = value - self.mean;
        self.mean += delta / (self.count as f64);
        let delta2 = value - self.mean;
        self.m2 += delta * delta2;
    }

    /// Returns the number of recorded samples.
    pub const fn count(&self) -> u64 {
        self.count
    }

    /// Returns the sample mean, or `0.0` if empty.
    pub const fn mean(&self) -> f64 {
        self.mean
    }

    /// Returns the sample variance, or `None` if fewer than 2 samples were recorded.
    pub fn variance(&self) -> Option<f64> {
        if self.count < 2 {
            None
        } else {
            Some(self.m2 / ((self.count - 1) as f64))
        }
    }
}

/// Monotonically increasing atomic counter.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    /// Creates a counter initialized to zero.
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Increments the counter by `delta`.
    pub fn inc_by(&self, delta: u64) {
        self.0.fetch_add(delta, Ordering::Relaxed);
    }

    /// Returns the current counter value.
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Atomic signed gauge.
#[derive(Debug, Default)]
pub struct Gauge(AtomicI64);

impl Gauge {
    /// Creates a gauge initialized to zero.
    pub const fn new() -> Self {
        Self(AtomicI64::new(0))
    }

    /// Sets the gauge to `value`.
    pub fn set(&self, value: i64) {
        self.0.store(value, Ordering::Relaxed);
    }

    /// Returns the current gauge value.
    pub fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Summary of observed operation latencies.
#[derive(Debug, Default)]
pub struct LatencySummary {
    inner: Mutex<Welford>,
}

impl LatencySummary {
    /// Records a latency observation in milliseconds.
    pub fn record_ms(&self, millis: f64) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(millis);
    }

    /// Returns `(count, mean_ms)`.
    pub fn snapshot(&self) -> (u64, f64) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (guard.count(), guard.mean())
    }
}

/// Summary of success vs. failure counts.
#[derive(Debug, Default)]
pub struct OutcomeSummary {
    /// Count of successful outcomes.
    pub successes: Counter,
    /// Count of failed outcomes.
    pub failures: Counter,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn welford_computes_count_and_variance() {
        let mut w = Welford::new();
        assert_eq!(w.variance(), None);
        w.record(2.0);
        w.record(4.0);
        w.record(6.0);
        assert_eq!(w.count(), 3);
        assert!((w.mean() - 4.0).abs() < 1e-9);
        assert!((w.variance().unwrap() - 4.0).abs() < 1e-9);
    }
}
