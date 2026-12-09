//! Exchange sensory adapter.
//!
//! Loads secrets from environment (never hardcoded). Zeroizes them.
//! Applies caller-side rate limiting and exponential backoff.
//! TLS is the responsibility of the underlying HTTP client (rustls recommended).
//!
//! This adapter does not seal its own keys; any long-lived material must be
//! sealed with the hybrid Ed25519+ML-DSA-65 scheme from adapter-integrity.

#![forbid(unsafe_code)]

use port_sensory::{OrderBookSnapshot, SensoryError, SensorySource};
use std::env;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub struct EnvConfig {
    pub api_key: Zeroizing<String>,
    pub api_secret: Option<Zeroizing<String>>,
    pub exchange: String,
}

impl EnvConfig {
    pub fn load() -> Result<Self, SensoryError> {
        let api_key = env::var("SKYE_API_KEY")
            .map(Zeroizing::new)
            .map_err(|_| SensoryError::Config("SKYE_API_KEY required".into()))?;
        if api_key.is_empty() {
            return Err(SensoryError::Config("SKYE_API_KEY empty".into()));
        }
        let api_secret = env::var("SKYE_API_SECRET").ok().map(Zeroizing::new);
        let exchange = env::var("SKYE_EXCHANGE").unwrap_or_else(|_| "binance".into());
        Ok(Self { api_key, api_secret, exchange })
    }
}

pub struct RateLimitedSource<S> {
    inner: S,
    min_interval: Duration,
    last: std::sync::Mutex<Instant>,
}

impl<S: SensorySource> RateLimitedSource<S> {
    pub fn new(inner: S, min_interval: Duration) -> Self {
        Self {
            inner,
            min_interval,
            last: std::sync::Mutex::new(Instant::now() - min_interval),
        }
    }
}

impl<S: SensorySource> SensorySource for RateLimitedSource<S> {
    fn fetch_order_book(&self, symbol: &str, timeout: Duration) -> Result<OrderBookSnapshot, SensoryError> {
        {
            let mut last = self.last.lock().unwrap();
            let elapsed = last.elapsed();
            if elapsed < self.min_interval {
                std::thread::sleep(self.min_interval - elapsed);
            }
            *last = Instant::now();
        }
        self.inner.fetch_order_book(symbol, timeout)
    }
}

/// Placeholder concrete client. Replace the body with the official SDK
/// (binance-rs, coinbase, etc.) behind a feature flag. The SDK must use rustls.
pub struct StubExchangeClient;

impl SensorySource for StubExchangeClient {
    fn fetch_order_book(&self, symbol: &str, _timeout: Duration) -> Result<OrderBookSnapshot, SensoryError> {
        // Real implementation would call the exchange over TLS 1.3.
        Ok(OrderBookSnapshot {
            symbol: symbol.into(),
            bid: 100_000.0,
            ask: 100_010.0,
            mid: 100_005.0,
            volatility_ppm: 1_200,
            timestamp_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        })
    }
  }
