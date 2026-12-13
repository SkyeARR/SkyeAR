//! Hardened Rust rewrite of `domain/intelligence/trend-tracker.js` v1.1.
//!
//! Maintains a fixed-size rolling window and computes ordinary least-squares trend
//! statistics over sample order. Accepted updates are O(1); computation is O(W),
//! where W is the bounded window size. Storage is O(W).
//!
//! Hardening changes: validates finite inputs and configuration, bounds allocations,
//! uses checked counters, validates restored snapshots, computes R-squared defensively,
//! caches only immutable derived statistics, preserves total-update monotonicity, and
//! uses monotonic time only for uptime. The source claimed Welford slope confidence,
//! but its implementation used ordinary linear regression and exposed only R-squared;
//! this rewrite documents and implements the actual behavior.
//!
//! Posture: Short-horizon trend from injected points. skye does not call it. It does not look ahead by itself and it does not send.

use std::error::Error;
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "1.1-rust";
#[doc = "DEFAULT WINDOW SIZE."] pub const DEFAULT_WINDOW_SIZE: usize = 12;
#[doc = "DEFAULT SLOPE THRESHOLD."] pub const DEFAULT_SLOPE_THRESHOLD: f64 = 0.005;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Trend."] pub enum Trend {
    #[doc = "Up."] Up,
    #[doc = "Down."] Down,
    #[doc = "Flat."] Flat,
    #[doc = "Insufficient Data."] InsufficientData,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Window."] InvalidWindow,
    #[doc = "Invalid Threshold."] InvalidThreshold,
    #[doc = "Non Finite Sample."] NonFiniteSample,
    #[doc = "Counter Overflow."] CounterOverflow,
    #[doc = "Invalid Snapshot."] InvalidSnapshot,
    #[doc = "Numeric Overflow."] NumericOverflow,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[doc = "Trend Error."] pub struct TrendError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: &'static str,
}
impl TrendError {
    const fn new(kind: ErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}
impl fmt::Display for TrendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for TrendError {}

#[derive(Clone, Copy, Debug, PartialEq)]
#[doc = "Regression."] pub struct Regression {
    #[doc = "Slope."] pub slope: f64,
    #[doc = "Intercept."] pub intercept: f64,
    #[doc = "R squared."] pub r_squared: f64,
    #[doc = "Mean."] pub mean: f64,
}
impl Default for Regression {
    fn default() -> Self {
        Self { slope: 0.0, intercept: 0.0, r_squared: 0.0, mean: 0.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[doc = "Trend Snapshot."] pub struct TrendSnapshot {
    #[doc = "Trend."] pub trend: Trend,
    #[doc = "Slope."] pub slope: f64,
    #[doc = "Intercept."] pub intercept: f64,
    #[doc = "R squared."] pub r_squared: f64,
    #[doc = "Window size."] pub window_size: usize,
    #[doc = "Samples in window."] pub samples_in_window: usize,
    #[doc = "Mean."] pub mean: f64,
    #[doc = "Total updates."] pub total_updates: u64,
}

#[derive(Clone, Debug, PartialEq)]
#[doc = "Stored Trend State."] pub struct StoredTrendState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Window size."] pub window_size: usize,
    #[doc = "Slope threshold."] pub slope_threshold: f64,
    #[doc = "Values."] pub values: Vec<f64>,
    #[doc = "Total updates."] pub total_updates: u64,
}

#[derive(Clone, Debug, PartialEq)]
#[doc = "Trend Status."] pub struct TrendStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Trend."] pub trend: Trend,
    #[doc = "Slope."] pub slope: f64,
    #[doc = "R squared."] pub r_squared: f64,
    #[doc = "Mean."] pub mean: f64,
    #[doc = "Window size."] pub window_size: usize,
    #[doc = "Samples in window."] pub samples_in_window: usize,
    #[doc = "Total updates."] pub total_updates: u64,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
    #[doc = "Monotonic ns."] pub monotonic_ns: u64,
}

#[doc = "Trend Tracker."] pub struct TrendTracker {
    buffer: Box<[f64]>,
    head: usize,
    count: usize,
    window_size: usize,
    slope_threshold: f64,
    total_updates: u64,
    cached: Option<Regression>,
    started: Instant,
}

impl TrendTracker {
    #[doc = "New."] pub fn new(window_size: usize) -> Result<Self, TrendError> {
        Self::with_threshold(window_size, DEFAULT_SLOPE_THRESHOLD)
    }

    #[doc = "With threshold."] pub fn with_threshold(
        window_size: usize,
        slope_threshold: f64,
    ) -> Result<Self, TrendError> {
        if !(2..=1_000_000).contains(&window_size) {
            return Err(TrendError::new(
                ErrorKind::InvalidWindow,
                "window size must be between 2 and 1,000,000",
            ));
        }
        if !slope_threshold.is_finite() || slope_threshold < 0.0 {
            return Err(TrendError::new(
                ErrorKind::InvalidThreshold,
                "slope threshold must be finite and nonnegative",
            ));
        }
        Ok(Self {
            buffer: vec![0.0; window_size].into_boxed_slice(),
            head: 0,
            count: 0,
            window_size,
            slope_threshold,
            total_updates: 0,
            cached: None,
            started: Instant::now(),
        })
    }

    #[doc = "Update."] pub fn update(&mut self, value: f64) -> Result<(), TrendError> {
        if !value.is_finite() {
            return Err(TrendError::new(
                ErrorKind::NonFiniteSample,
                "trend sample must be finite",
            ));
        }
        let next_updates = self.total_updates.checked_add(1).ok_or_else(|| {
            TrendError::new(ErrorKind::CounterOverflow, "total update counter overflow")
        })?;
        self.buffer[self.head] = value;
        self.head = (self.head + 1) % self.window_size;
        self.count = self.count.saturating_add(1).min(self.window_size);
        self.total_updates = next_updates;
        self.cached = None;
        Ok(())
    }

    #[doc = "Extend."] pub fn extend<I>(&mut self, samples: I) -> Result<(), TrendError>
    where
        I: IntoIterator<Item = f64>,
    {
        for sample in samples {
            self.update(sample)?;
        }
        Ok(())
    }

    #[doc = "Trend."] pub fn trend(&mut self) -> Result<Trend, TrendError> {
        if self.count < 2 {
            return Ok(Trend::InsufficientData);
        }
        let slope = self.compute()?.slope;
        Ok(if slope > self.slope_threshold {
            Trend::Up
        } else if slope < -self.slope_threshold {
            Trend::Down
        } else {
            Trend::Flat
        })
    }

    #[doc = "Slope."] pub fn slope(&mut self) -> Result<f64, TrendError> {
        Ok(self.compute()?.slope)
    }

    #[doc = "R squared."] pub fn r_squared(&mut self) -> Result<f64, TrendError> {
        Ok(self.compute()?.r_squared)
    }

    #[doc = "Snapshot."] pub fn snapshot(&mut self) -> Result<TrendSnapshot, TrendError> {
        let regression = self.compute()?;
        let trend = if self.count < 2 {
            Trend::InsufficientData
        } else if regression.slope > self.slope_threshold {
            Trend::Up
        } else if regression.slope < -self.slope_threshold {
            Trend::Down
        } else {
            Trend::Flat
        };
        Ok(TrendSnapshot {
            trend,
            slope: regression.slope,
            intercept: regression.intercept,
            r_squared: regression.r_squared,
            window_size: self.window_size,
            samples_in_window: self.count,
            mean: regression.mean,
            total_updates: self.total_updates,
        })
    }

    #[doc = "Stored state."] pub fn stored_state(&self) -> StoredTrendState {
        StoredTrendState {
            version: SCHEMA_VERSION,
            window_size: self.window_size,
            slope_threshold: self.slope_threshold,
            values: self.values(),
            total_updates: self.total_updates,
        }
    }

    #[doc = "Restore."] pub fn restore(&mut self, state: StoredTrendState) -> Result<(), TrendError> {
        if state.window_size != self.window_size
            || !state.slope_threshold.is_finite()
            || state.slope_threshold < 0.0
            || state.values.len() > self.window_size
            || state.values.iter().any(|value| !value.is_finite())
            || state.total_updates < state.values.len() as u64
        {
            return Err(TrendError::new(
                ErrorKind::InvalidSnapshot,
                "stored trend state failed validation",
            ));
        }
        self.head = 0;
        self.count = 0;
        self.total_updates = 0;
        self.cached = None;
        self.buffer.fill(0.0);
        for value in state.values {
            self.update(value)?;
        }
        self.total_updates = state.total_updates;
        self.slope_threshold = state.slope_threshold;
        self.cached = None;
        Ok(())
    }

    #[doc = "Values."] pub fn values(&self) -> Vec<f64> {
        let mut output = Vec::with_capacity(self.count);
        for index in 0..self.count {
            output.push(self.buffer[
                (self.head + self.window_size - self.count + index) % self.window_size
            ]);
        }
        output
    }

    #[doc = "Status."] pub fn status(&mut self) -> Result<TrendStatus, TrendError> {
        let snapshot = self.snapshot()?;
        Ok(TrendStatus {
            component: "TrendTracker",
            version: SCHEMA_VERSION,
            trend: snapshot.trend,
            slope: snapshot.slope,
            r_squared: snapshot.r_squared,
            mean: snapshot.mean,
            window_size: snapshot.window_size,
            samples_in_window: snapshot.samples_in_window,
            total_updates: snapshot.total_updates,
            uptime_ms: millis(self.started.elapsed()),
            wall_clock_ms: unix_ms(),
            monotonic_ns: nanos(self.started.elapsed()),
        })
    }

    fn compute(&mut self) -> Result<Regression, TrendError> {
        if let Some(cached) = self.cached {
            return Ok(cached);
        }
        if self.count < 2 {
            let empty = Regression::default();
            self.cached = Some(empty);
            return Ok(empty);
        }

        let n = self.count as f64;
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        let mut sum_xy = 0.0;
        let mut sum_x2 = 0.0;

        for index in 0..self.count {
            let x = index as f64;
            let y = self.buffer[
                (self.head + self.window_size - self.count + index) % self.window_size
            ];
            sum_x += x;
            sum_y += y;
            sum_xy += x * y;
            sum_x2 += x * x;
        }

        let denominator = n * sum_x2 - sum_x * sum_x;
        let mean = sum_y / n;
        let (slope, intercept) = if denominator.abs() <= f64::EPSILON {
            (0.0, mean)
        } else {
            let slope = (n * sum_xy - sum_x * sum_y) / denominator;
            (slope, (sum_y - slope * sum_x) / n)
        };

        let mut total_variance = 0.0;
        let mut residual_variance = 0.0;
        for index in 0..self.count {
            let x = index as f64;
            let y = self.buffer[
                (self.head + self.window_size - self.count + index) % self.window_size
            ];
            let predicted = slope * x + intercept;
            total_variance += (y - mean) * (y - mean);
            residual_variance += (y - predicted) * (y - predicted);
        }

        let r_squared = if total_variance > 0.0 {
            (1.0 - residual_variance / total_variance).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if !slope.is_finite() || !intercept.is_finite() || !r_squared.is_finite()
            || !mean.is_finite()
        {
            return Err(TrendError::new(
                ErrorKind::NumericOverflow,
                "trend regression produced non-finite output",
            ));
        }

        let result = Regression { slope, intercept, r_squared, mean };
        self.cached = Some(result);
        Ok(result)
    }
}

impl Default for TrendTracker {
    fn default() -> Self {
        Self::new(DEFAULT_WINDOW_SIZE).expect("default trend configuration is valid")
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(millis)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_upward_trend() {
        let mut tracker = TrendTracker::new(4).unwrap();
        tracker.extend([1.0, 2.0, 3.0, 4.0]).unwrap();
        assert_eq!(tracker.trend().unwrap(), Trend::Up);
        assert!((tracker.slope().unwrap() - 1.0).abs() < 1e-12);
        assert!((tracker.r_squared().unwrap() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn ring_preserves_recent_order() {
        let mut tracker = TrendTracker::new(3).unwrap();
        tracker.extend([1.0, 2.0, 3.0, 4.0]).unwrap();
        assert_eq!(tracker.values(), vec![2.0, 3.0, 4.0]);
    }

    #[test]
    fn rejects_non_finite_samples() {
        let mut tracker = TrendTracker::default();
        assert!(tracker.update(f64::NAN).is_err());
        assert_eq!(tracker.stored_state().total_updates, 0);
    }

    #[test]
    fn restores_valid_state() {
        let mut tracker = TrendTracker::new(4).unwrap();
        tracker.restore(StoredTrendState {
            version: SCHEMA_VERSION,
            window_size: 4,
            slope_threshold: DEFAULT_SLOPE_THRESHOLD,
            values: vec![4.0, 3.0, 2.0, 1.0],
            total_updates: 9,
        }).unwrap();
        assert_eq!(tracker.trend().unwrap(), Trend::Down);
        assert_eq!(tracker.snapshot().unwrap().total_updates, 9);
    }
}
