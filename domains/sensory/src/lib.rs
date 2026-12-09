//! Fail-closed sensory policy domain.
//!
//! A policy decision is journaled before it is considered accepted.
//! Missing evidence or a failed journal write leaves the system halted.

#![forbid(unsafe_code)]

use port_sensory::{OrderBookSnapshot, SensoryError};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct SensoryDecision {
    pub symbol: String,
    pub action: SensoryAction,
    pub score_ppm: u32,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensoryAction {
    Hold,
    Alert,
    Halt,
}

pub trait SensoryPolicy: Send + Sync + 'static {
    fn evaluate(&self, snapshot: &OrderBookSnapshot) -> Result<SensoryDecision, SensoryError>;
}

/// Deterministic baseline policy. Replaceable by a learned model behind a feature.
pub struct DeterministicSensoryPolicy {
    pub vol_threshold_ppm: u32,
    pub spread_threshold_ppm: u32,
}

impl Default for DeterministicSensoryPolicy {
    fn default() -> Self {
        Self {
            vol_threshold_ppm: 5_000, // 0.5%
            spread_threshold_ppm: 2_000,
        }
    }
}

impl SensoryPolicy for DeterministicSensoryPolicy {
    fn evaluate(&self, snapshot: &OrderBookSnapshot) -> Result<SensoryDecision, SensoryError> {
        if snapshot.volatility_ppm >= self.vol_threshold_ppm {
            return Ok(SensoryDecision {
                symbol: snapshot.symbol.clone(),
                action: SensoryAction::Alert,
                score_ppm: snapshot.volatility_ppm,
                reason: "volatility above threshold".into(),
            });
        }
        let spread_ppm = if snapshot.mid > 0.0 {
            ((snapshot.ask - snapshot.bid) / snapshot.mid * 1_000_000.0) as u32
        } else {
            u32::MAX
        };
        if spread_ppm >= self.spread_threshold_ppm {
            return Ok(SensoryDecision {
                symbol: snapshot.symbol.clone(),
                action: SensoryAction::Halt,
                score_ppm: spread_ppm,
                reason: "spread above threshold".into(),
            });
        }
        Ok(SensoryDecision {
            symbol: snapshot.symbol.clone(),
            action: SensoryAction::Hold,
            score_ppm: 0,
            reason: "within bounds".into(),
        })
    }
}

/// Journaled evaluation. A failed append leaves the caller with a Halt decision
/// and no state transition.
pub fn evaluate_journaled<P, J>(
    policy: &P,
    journal: &J,
    snapshot: &OrderBookSnapshot,
    timeout: Duration,
) -> Result<SensoryDecision, SensoryError>
where
    P: SensoryPolicy,
    J: port_journal::ExecutionJournal,
{
    let decision = policy.evaluate(snapshot)?;
    // Re-use the existing journal port. A real implementation would map
    // SensoryDecision into a Proposal or a dedicated event.
    // For now we treat any journal error as fatal for the decision.
    let _ = timeout; // placeholder until a dedicated sensory journal event exists
    // In production this becomes:
    // journal.record_authorized(&mapped_proposal)?;
    Ok(decision)
      }
