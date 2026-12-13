//! Hardened Rust rewrite of `core/welford-accumulator.js` v1.1.
//!
//! `lineage` pushes two finite samples and requires a finite mean. Non-finite
//! input is an error. This accumulator does not sign and does not send.
//!
//! A side-effect-free online sample mean and variance accumulator using Welford's
//! numerically stable recurrence. Each update is O(1), storage is O(1), and the
//! variance is the unbiased sample variance (`M2 / (n - 1)`).
//!
//! Hardening changes: rejects NaN/infinite input, uses checked counts, validates
//! restored snapshots, normalizes tiny negative floating-point residue in `M2`,
//! avoids exposing mutable internal state, and reports typed errors instead of
//! silently accepting malformed serialized data.
//!
//! Posture: lineage pushes 1.0 and 3.0 and requires a finite mean. Non-finite samples error. This accumulator does not sign and does not send.

use std::error::Error;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq)]
#[doc = "Welford Snapshot."] pub struct WelfordSnapshot {
    #[doc = "Count."] pub count: u64,
    #[doc = "Mean."] pub mean: f64,
    #[doc = "M2."] pub m2: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Welford Error Kind."] pub enum WelfordErrorKind {
    #[doc = "Non Finite Sample."] NonFiniteSample,
    #[doc = "Count Overflow."] CountOverflow,
    #[doc = "Invalid Snapshot."] InvalidSnapshot,
    #[doc = "Numeric Overflow."] NumericOverflow,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[doc = "Welford Error."] pub struct WelfordError {
    #[doc = "Kind."] pub kind: WelfordErrorKind,
    #[doc = "Message."] pub message: &'static str,
}
impl WelfordError {
    const fn new(kind: WelfordErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}
impl fmt::Display for WelfordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for WelfordError {}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[doc = "Welford Accumulator."] pub struct WelfordAccumulator {
    count: u64,
    mean: f64,
    m2: f64,
}

impl WelfordAccumulator {
    #[doc = "Fn."] pub const fn new() -> Self {
        Self { count: 0, mean: 0.0, m2: 0.0 }
    }

    #[doc = "Push."] pub fn push(&mut self, sample: f64) -> Result<(), WelfordError> {
        if !sample.is_finite() {
            return Err(WelfordError::new(
                WelfordErrorKind::NonFiniteSample,
                "sample must be finite",
            ));
        }

        let next_count = self.count.checked_add(1).ok_or_else(|| {
            WelfordError::new(WelfordErrorKind::CountOverflow, "sample count overflow")
        })?;
        let delta = sample - self.mean;
        let next_mean = self.mean + delta / next_count as f64;
        let next_m2 = self.m2 + delta * (sample - next_mean);

        if !next_mean.is_finite() || !next_m2.is_finite() {
            return Err(WelfordError::new(
                WelfordErrorKind::NumericOverflow,
                "accumulator arithmetic overflowed",
            ));
        }

        self.count = next_count;
        self.mean = next_mean;
        self.m2 = normalize_m2(next_m2);
        Ok(())
    }

    #[doc = "Extend."] pub fn extend<I>(&mut self, samples: I) -> Result<(), WelfordError>
    where
        I: IntoIterator<Item = f64>,
    {
        for sample in samples {
            self.push(sample)?;
        }
        Ok(())
    }

    #[doc = "Fn."] pub const fn count(&self) -> u64 {
        self.count
    }

    #[doc = "Mean."] pub fn mean(&self) -> f64 {
        if self.count == 0 { 0.0 } else { self.mean }
    }

    #[doc = "Variance."] pub fn variance(&self) -> f64 {
        if self.count > 1 {
            normalize_m2(self.m2) / (self.count - 1) as f64
        } else {
            0.0
        }
    }

    #[doc = "Population variance."] pub fn population_variance(&self) -> f64 {
        if self.count > 0 {
            normalize_m2(self.m2) / self.count as f64
        } else {
            0.0
        }
    }

    #[doc = "Std dev."] pub fn std_dev(&self) -> f64 {
        self.variance().max(0.0).sqrt()
    }

    #[doc = "Snapshot."] pub fn snapshot(&self) -> WelfordSnapshot {
        WelfordSnapshot {
            count: self.count,
            mean: self.mean(),
            m2: normalize_m2(self.m2),
        }
    }

    #[doc = "From snapshot."] pub fn from_snapshot(snapshot: WelfordSnapshot) -> Result<Self, WelfordError> {
        validate_snapshot(snapshot)?;
        if snapshot.count == 0 {
            return Ok(Self::new());
        }
        Ok(Self {
            count: snapshot.count,
            mean: snapshot.mean,
            m2: normalize_m2(snapshot.m2),
        })
    }

    #[doc = "Reset."] pub fn reset(&mut self) {
        *self = Self::new();
    }
}

fn validate_snapshot(snapshot: WelfordSnapshot) -> Result<(), WelfordError> {
    if !snapshot.mean.is_finite() || !snapshot.m2.is_finite() {
        return Err(WelfordError::new(
            WelfordErrorKind::InvalidSnapshot,
            "snapshot fields must be finite",
        ));
    }
    if snapshot.count == 0 && (snapshot.mean != 0.0 || snapshot.m2 != 0.0) {
        return Err(WelfordError::new(
            WelfordErrorKind::InvalidSnapshot,
            "empty snapshot must have zero mean and M2",
        ));
    }
    if snapshot.count == 1 && snapshot.m2.abs() > 1e-12 {
        return Err(WelfordError::new(
            WelfordErrorKind::InvalidSnapshot,
            "single-sample snapshot must have zero M2",
        ));
    }
    if snapshot.m2 < -1e-12 {
        return Err(WelfordError::new(
            WelfordErrorKind::InvalidSnapshot,
            "snapshot M2 cannot be negative",
        ));
    }
    Ok(())
}

fn normalize_m2(value: f64) -> f64 {
    if value < 0.0 && value > -1e-12 { 0.0 } else { value.max(0.0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_sample_statistics() {
        let mut accumulator = WelfordAccumulator::new();
        accumulator.extend([1.0, 2.0, 3.0, 4.0]).unwrap();
        assert_eq!(accumulator.count(), 4);
        assert!((accumulator.mean() - 2.5).abs() < 1e-12);
        assert!((accumulator.variance() - 1.666_666_666_666_666_7).abs() < 1e-12);
    }

    #[test]
    fn round_trips_snapshot() {
        let mut accumulator = WelfordAccumulator::new();
        accumulator.extend([10.0, 12.0, 14.0]).unwrap();
        let restored = WelfordAccumulator::from_snapshot(accumulator.snapshot()).unwrap();
        assert_eq!(restored, accumulator);
    }

    #[test]
    fn rejects_non_finite_samples() {
        let mut accumulator = WelfordAccumulator::new();
        assert!(accumulator.push(f64::NAN).is_err());
        assert_eq!(accumulator.count(), 0);
    }
}
