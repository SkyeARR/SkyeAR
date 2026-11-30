//! Deterministic fixed-point arithmetic types for ratios, amounts, and prices.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Parts-per-million denominator (`1_000_000`).
pub const PPM_SCALE: i128 = 1_000_000;

/// Micro-unit denominator (`1_000_000`).
pub const MICRO_SCALE: i128 = 1_000_000;

/// Basis-points denominator (`10_000`).
pub const BPS_SCALE: i128 = 10_000;

/// Errors returned by fixed-point construction or arithmetic.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum FixedError {
    /// Input value fell outside the type's valid domain.
    #[error("fixed-point value is out of range")]
    OutOfRange,
    /// Arithmetic operation overflowed.
    #[error("fixed-point arithmetic overflowed")]
    Overflow,
    /// Division by zero was attempted.
    #[error("fixed-point division by zero")]
    DivisionByZero,
}

/// Bounded ratio in parts per million (`0..=1_000_000`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Ppm(i64);

impl Ppm {
    /// Zero ratio (`0.0`).
    pub const ZERO: Self = Self(0);
    /// Unit ratio (`1.0`).
    pub const ONE: Self = Self(1_000_000);

    /// Constructs a bounded `Ppm` within `0..=1_000_000`.
    pub fn new(value: i64) -> Result<Self, FixedError> {
        if (0..=1_000_000).contains(&value) {
            Ok(Self(value))
        } else {
            Err(FixedError::OutOfRange)
        }
    }

    /// Returns the raw parts-per-million value.
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    /// Applies this ratio to an integer value using checked arithmetic.
    pub fn apply_to(self, value: i128) -> Result<i128, FixedError> {
        value
            .checked_mul(i128::from(self.0))
            .map(|scaled| scaled / PPM_SCALE)
            .ok_or(FixedError::Overflow)
    }
}

/// Non-negative multiplier in parts per million (may exceed `1_000_000`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MultiplierPpm(i64);

impl MultiplierPpm {
    /// Zero multiplier (`0.0x`).
    pub const ZERO: Self = Self(0);
    /// Identity multiplier (`1.0x`).
    pub const ONE: Self = Self(1_000_000);

    /// Constructs a non-negative multiplier.
    pub fn new(value: i64) -> Result<Self, FixedError> {
        if value >= 0 {
            Ok(Self(value))
        } else {
            Err(FixedError::OutOfRange)
        }
    }

    /// Returns the raw parts-per-million value.
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    /// Applies this multiplier to an integer value using checked arithmetic.
    pub fn apply_to(self, value: i128) -> Result<i128, FixedError> {
        value
            .checked_mul(i128::from(self.0))
            .map(|scaled| scaled / PPM_SCALE)
            .ok_or(FixedError::Overflow)
    }
}

/// Bounded basis points (`0..=10_000`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BasisPoints(u16);

impl BasisPoints {
    /// Zero basis points (`0%`).
    pub const ZERO: Self = Self(0);
    /// Full scale (`100%` = `10_000` bps).
    pub const FULL: Self = Self(10_000);

    /// Constructs `BasisPoints` within `0..=10_000`.
    pub fn new(value: u16) -> Result<Self, FixedError> {
        if value <= 10_000 {
            Ok(Self(value))
        } else {
            Err(FixedError::OutOfRange)
        }
    }

    /// Returns the raw basis-points value.
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    /// Applies basis points to an integer value using checked arithmetic.
    pub fn apply_to(self, value: i128) -> Result<i128, FixedError> {
        value
            .checked_mul(i128::from(self.0))
            .map(|scaled| scaled / BPS_SCALE)
            .ok_or(FixedError::Overflow)
    }
}

/// Signed confidence delta in points.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfidencePoints(i32);

impl ConfidencePoints {
    /// Zero confidence delta.
    pub const ZERO: Self = Self(0);

    /// Creates a signed confidence delta.
    pub const fn new(value: i32) -> Self {
        Self(value)
    }

    /// Returns the raw signed points.
    pub const fn as_i32(self) -> i32 {
        self.0
    }

    /// Adds two confidence deltas with overflow checking.
    pub fn checked_add(self, rhs: Self) -> Result<Self, FixedError> {
        self.0
            .checked_add(rhs.0)
            .map(Self)
            .ok_or(FixedError::Overflow)
    }
}

/// Native asset amount in smallest integer units.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NativeAmount(i128);

impl NativeAmount {
    /// Zero native amount.
    pub const ZERO: Self = Self(0);

    /// Creates a `NativeAmount` from raw smallest units.
    pub const fn new(value: i128) -> Self {
        Self(value)
    }

    /// Returns the raw smallest-unit value.
    pub const fn as_i128(self) -> i128 {
        self.0
    }

    /// Checked addition.
    pub fn checked_add(self, rhs: Self) -> Result<Self, FixedError> {
        self.0
            .checked_add(rhs.0)
            .map(Self)
            .ok_or(FixedError::Overflow)
    }

    /// Checked subtraction.
    pub fn checked_sub(self, rhs: Self) -> Result<Self, FixedError> {
        self.0
            .checked_sub(rhs.0)
            .map(Self)
            .ok_or(FixedError::Overflow)
    }
}

/// USD-denominated value in micro-USD (`10^-6` USD).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MicroUsd(i128);

impl MicroUsd {
    /// Zero micro-USD.
    pub const ZERO: Self = Self(0);

    /// Creates a `MicroUsd` value.
    pub const fn new(value: i128) -> Self {
        Self(value)
    }

    /// Returns the raw micro-USD value.
    pub const fn as_i128(self) -> i128 {
        self.0
    }

    /// Checked addition.
    pub fn checked_add(self, rhs: Self) -> Result<Self, FixedError> {
        self.0
            .checked_add(rhs.0)
            .map(Self)
            .ok_or(FixedError::Overflow)
    }

    /// Checked subtraction.
    pub fn checked_sub(self, rhs: Self) -> Result<Self, FixedError> {
        self.0
            .checked_sub(rhs.0)
            .map(Self)
            .ok_or(FixedError::Overflow)
    }
}

/// Price of one native unit expressed in micro-USD.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct NativePrice {
    /// Quote price per native unit in micro-USD.
    pub quote_per_native_microusd: i128,
}

impl NativePrice {
    /// Converts a `NativeAmount` scaled by `native_scale` (e.g. `1_000_000` or `1_000_000_000`)
    /// into `MicroUsd` using checked arithmetic.
    pub fn to_micro_usd(self, amount: NativeAmount, native_scale: i128) -> Result<MicroUsd, FixedError> {
        if native_scale == 0 {
            return Err(FixedError::DivisionByZero);
        }
        amount
            .as_i128()
            .checked_mul(self.quote_per_native_microusd)
            .map(|scaled| MicroUsd::new(scaled / native_scale))
            .ok_or(FixedError::Overflow)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn ppm_bounds_and_apply() {
        assert_eq!(Ppm::new(-1), Err(FixedError::OutOfRange));
        assert_eq!(Ppm::new(1_000_001), Err(FixedError::OutOfRange));
        let half = Ppm::new(500_000).unwrap();
        assert_eq!(half.apply_to(200).unwrap(), 100);
    }

    #[test]
    fn native_price_conversion_checks_zero_scale() {
        let price = NativePrice {
            quote_per_native_microusd: 2_500_000,
        };
        assert_eq!(
            price.to_micro_usd(NativeAmount::new(10), 0),
            Err(FixedError::DivisionByZero)
        );
        assert_eq!(
            price.to_micro_usd(NativeAmount::new(2_000_000), MICRO_SCALE).unwrap(),
            MicroUsd::new(5_000_000)
        );
    }
}
