//! Market data port for quotes, liquidity, volatility, and pressure readings.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_fixed::{MicroUsd, NativePrice, Ppm};
use core_resilience::{Cancellation, Deadline};
use core_time::BoxFuture;
use core_types::WallTimeMs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Market quote for an asset pair.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MarketQuote {
    /// Asset symbol or pair identifier.
    pub symbol: String,
    /// Spot price in micro-USD per native unit.
    pub price: NativePrice,
    /// Observation timestamp.
    pub observed_at: WallTimeMs,
}

/// Available market liquidity snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LiquiditySnapshot {
    /// Asset symbol or pair identifier.
    pub symbol: String,
    /// Depth in micro-USD.
    pub depth_usd: MicroUsd,
    /// Observation timestamp.
    pub observed_at: WallTimeMs,
}

/// Realized or implied volatility snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VolatilitySnapshot {
    /// Asset symbol or pair identifier.
    pub symbol: String,
    /// Volatility ratio in parts per million.
    pub volatility_ppm: Ppm,
    /// Observation timestamp.
    pub observed_at: WallTimeMs,
}

/// Normalized market pressure reading.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PressureReading {
    /// Asset symbol or pair identifier.
    pub symbol: String,
    /// Pressure ratio in parts per million (`0..=1_000_000`).
    pub pressure_ppm: Ppm,
    /// Observation timestamp.
    pub observed_at: WallTimeMs,
}

/// Errors returned by [`MarketData`] queries.
#[derive(Debug, Error)]
pub enum MarketError {
    /// Requested symbol is unknown or invalid.
    #[error("invalid market symbol: {symbol}")]
    InvalidSymbol {
        /// Requested symbol.
        symbol: String,
    },
    /// Operation was cancelled.
    #[error("market query cancelled")]
    Cancelled,
    /// Operation exceeded its deadline.
    #[error("market query timed out")]
    Timeout,
    /// Upstream market data feed is unavailable.
    #[error("market data unavailable: {message}")]
    Unavailable {
        /// Failure summary.
        message: String,
    },
}

impl ClassifiedError for MarketError {
    fn class(&self) -> FailureClass {
        match self {
            Self::InvalidSymbol { .. } => FailureClass::InvalidInput,
            Self::Cancelled => FailureClass::Cancelled,
            Self::Timeout => FailureClass::Timeout,
            Self::Unavailable { .. } => FailureClass::DependencyUnavailable,
        }
    }

    fn retryable(&self) -> bool {
        self.class().is_default_retryable()
    }
}

/// Market data query port.
pub trait MarketData: Send + Sync + 'static {
    /// Fetches the latest quote for `symbol`.
    fn latest_quote<'a>(
        &'a self,
        symbol: &'a str,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<MarketQuote, MarketError>>;

    /// Fetches the current liquidity snapshot for `symbol`.
    fn liquidity<'a>(
        &'a self,
        symbol: &'a str,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<LiquiditySnapshot, MarketError>>;

    /// Fetches the current volatility snapshot for `symbol`.
    fn volatility<'a>(
        &'a self,
        symbol: &'a str,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<VolatilitySnapshot, MarketError>>;

    /// Fetches the current pressure reading for `symbol`.
    fn pressure<'a>(
        &'a self,
        symbol: &'a str,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<PressureReading, MarketError>>;
}
