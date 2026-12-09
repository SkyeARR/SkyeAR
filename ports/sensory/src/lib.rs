//! Sensory market-data port.
//!
//! Domains depend only on this trait. Concrete exchange clients live in adapters.

#![forbid(unsafe_code)]

use std::time::Duration;

#[derive(Debug, Clone)]
pub struct OrderBookSnapshot {
    pub symbol: String,
    pub bid: f64,
    pub ask: f64,
    pub mid: f64,
    pub volatility_ppm: u32,
    pub timestamp_ms: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum SensoryError {
    #[error("rate limited")]
    RateLimited,
    #[error("exchange error: {0}")]
    Exchange(String),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("timeout")]
    Timeout,
}

pub trait SensorySource: Send + Sync + 'static {
    fn fetch_order_book(&self, symbol: &str, timeout: Duration) -> Result<OrderBookSnapshot, SensoryError>;
}
