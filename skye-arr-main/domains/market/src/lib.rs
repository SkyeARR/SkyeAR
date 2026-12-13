//! Regime and short-trend observations. This crate does not submit an order.
//!
//! Posture: Regime and trend observations. This crate does not submit an order. skye does not call it. It cannot see a future bar unless the caller hands it one.
#![forbid(unsafe_code)]

pub mod regime_detector;
pub mod trend_tracker;

pub use regime_detector::VERSION;
pub use regime_detector::SCALE;
pub use regime_detector::RegimeConfig;
pub use regime_detector::RegimeError;
pub use regime_detector::Regime;
pub use regime_detector::UpdateInput;
pub use regime_detector::Transition;
pub use regime_detector::StoredRegimeState;
pub use regime_detector::StateStore;
pub use regime_detector::JournalEvent;
pub use regime_detector::Journal;
pub use regime_detector::RegimeContext;
pub use regime_detector::RegimeStatus;
pub use regime_detector::RegimeDetector;
pub use trend_tracker::SCHEMA_VERSION;
pub use trend_tracker::DEFAULT_WINDOW_SIZE;
pub use trend_tracker::DEFAULT_SLOPE_THRESHOLD;
pub use trend_tracker::Trend;
pub use trend_tracker::TrendError;
pub use trend_tracker::Regression;
pub use trend_tracker::TrendSnapshot;
pub use trend_tracker::StoredTrendState;
pub use trend_tracker::TrendStatus;
pub use trend_tracker::TrendTracker;
