//! Snapshot serialization and validation for the regime domain.

use crate::projection::{MAX_TRANSITION_HISTORY, RegimeKind, RegimeState, RegimeTransition};
use core_bounded::BoundedDeque;
use core_fixed::Ppm;
use core_store::{Snapshot, SnapshotError};
use core_types::WallTimeMs;
use serde::{Deserialize, Serialize};

/// Durable snapshot of regime state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RegimeSnapshot {
    /// Active regime.
    pub current: RegimeKind,
    /// Pending candidate regime.
    pub pending: Option<RegimeKind>,
    /// Consecutive confirmations accumulated.
    pub pending_confirmations: u32,
    /// Most recent pressure reading.
    pub last_pressure_ppm: Option<Ppm>,
    /// Bounded transition history.
    pub history: Vec<RegimeTransition>,
    /// Last successful update timestamp.
    pub last_success: Option<WallTimeMs>,
}

impl Snapshot for RegimeSnapshot {
    const SCHEMA: &'static str = "regime";
    const VERSION: u32 = 1;

    fn validate(&self) -> Result<(), SnapshotError> {
        if self.history.len() > MAX_TRANSITION_HISTORY {
            return Err(SnapshotError {
                reason: format!(
                    "regime history length {} exceeds max {}",
                    self.history.len(),
                    MAX_TRANSITION_HISTORY
                ),
            });
        }
        Ok(())
    }
}

impl RegimeSnapshot {
    pub(crate) fn from_state(state: &RegimeState) -> Self {
        Self {
            current: state.current,
            pending: state.pending,
            pending_confirmations: state.pending_confirmations,
            last_pressure_ppm: state.last_pressure_ppm,
            history: state.history.iter().copied().collect(),
            last_success: state.last_success,
        }
    }

    pub(crate) fn into_state(self) -> Result<RegimeState, SnapshotError> {
        self.validate()?;
        let history = BoundedDeque::restore(self.history).map_err(|e| SnapshotError {
            reason: e.to_string(),
        })?;
        Ok(RegimeState {
            current: self.current,
            pending: self.pending,
            pending_confirmations: self.pending_confirmations,
            last_pressure_ppm: self.last_pressure_ppm,
            last_success: self.last_success,
            last_failure: None,
            history,
        })
    }
}
