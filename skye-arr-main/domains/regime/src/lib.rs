//! Market and system regime detection domain with hysteresis confirmation.
//!
//! Exercises numerical policy ([`core_policy::RegimePolicy`]), deterministic state transitions,
//! monotonic/wall-clock separation, atomic snapshot persistence, event journaling, bounded history,
//! and coordinated lifecycle management.

#![forbid(unsafe_code)]

pub mod command;
pub mod config;
pub mod error;
pub mod event;
pub mod policy;
pub mod projection;
pub mod service;
pub mod snapshot;
pub mod status;

pub use command::{RegimeOutcome, UpdateRegime};
pub use config::RegimeConfig;
pub use error::RegimeError;
pub use event::RegimeEvent;
pub use policy::RegimeRules;
pub use projection::{RegimeContext, RegimeKind, RegimeTransition};
pub use service::RegimeService;
pub use snapshot::RegimeSnapshot;
