//! Journaled events emitted by the regime domain.

use crate::projection::RegimeKind;
use core_fixed::Ppm;
use serde::{Deserialize, Serialize};

/// Domain event recorded when regime state changes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RegimeEvent {
    /// Regime transitioned from `from` to `to`.
    RegimeChanged {
        /// Prior regime.
        from: RegimeKind,
        /// New regime.
        to: RegimeKind,
        /// Pressure reading that completed confirmation.
        pressure_ppm: Ppm,
        /// Number of consecutive confirmations required.
        confirmations: u32,
    },
}
