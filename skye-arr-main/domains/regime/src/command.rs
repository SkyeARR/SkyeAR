//! Commands and outcomes for the regime domain.

use crate::projection::RegimeKind;
use core_fixed::Ppm;

/// Command to evaluate a new pressure reading against the regime state machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UpdateRegime {
    /// Normalized market or system pressure in parts per million (`0..=1_000_000`).
    pub pressure_ppm: Ppm,
}

/// Outcome returned after evaluating [`UpdateRegime`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegimeOutcome {
    /// Regime prior to this update.
    pub previous: RegimeKind,
    /// Active regime after this update.
    pub current: RegimeKind,
    /// Whether a regime transition occurred on this update.
    pub transitioned: bool,
    /// Consecutive confirmations accumulated toward a pending regime change.
    pub pending_confirmations: u32,
}
