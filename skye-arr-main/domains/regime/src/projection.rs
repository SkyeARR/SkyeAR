//! Pure regime state projection and bounded transition history.

use core_bounded::BoundedDeque;
use core_fixed::Ppm;
use core_types::WallTimeMs;
use serde::{Deserialize, Serialize};

/// Maximum number of regime transitions retained in bounded memory.
pub const MAX_TRANSITION_HISTORY: usize = 64;

/// Operational regime classification.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum RegimeKind {
    /// Normal operating conditions.
    #[default]
    Calm,
    /// Elevated pressure requiring heightened caution.
    Elevated,
    /// Severe pressure requiring defensive posture.
    Crisis,
}

/// Recorded regime transition entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RegimeTransition {
    /// Prior regime.
    pub from: RegimeKind,
    /// New regime.
    pub to: RegimeKind,
    /// Pressure reading that triggered the transition.
    pub pressure_ppm: Ppm,
    /// Wall-clock time of the transition.
    pub at: WallTimeMs,
}

/// Read-only query projection of current regime state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegimeContext {
    /// Current active regime.
    pub current: RegimeKind,
    /// Pending candidate regime, if hysteresis is accumulating.
    pub pending: Option<RegimeKind>,
    /// Number of consecutive confirmations for `pending`.
    pub pending_confirmations: u32,
    /// Most recent pressure reading.
    pub last_pressure_ppm: Option<Ppm>,
}

/// Internal mutable state for the regime state machine.
#[derive(Debug)]
pub(crate) struct RegimeState {
    pub current: RegimeKind,
    pub pending: Option<RegimeKind>,
    pub pending_confirmations: u32,
    pub last_pressure_ppm: Option<Ppm>,
    pub last_success: Option<WallTimeMs>,
    pub last_failure: Option<WallTimeMs>,
    pub history: BoundedDeque<RegimeTransition, MAX_TRANSITION_HISTORY>,
}

impl Default for RegimeState {
    fn default() -> Self {
        Self {
            current: RegimeKind::Calm,
            pending: None,
            pending_confirmations: 0,
            last_pressure_ppm: None,
            last_success: None,
            last_failure: None,
            history: BoundedDeque::new(),
        }
    }
}

impl RegimeState {
    pub(crate) fn context(&self) -> RegimeContext {
    pub fn context(&self) -> RegimeContext {
        RegimeContext {
            current: self.current,
            pending: self.pending,
            pending_confirmations: self.pending_confirmations,
            last_pressure_ppm: self.last_pressure_ppm,
        }
    }
}
