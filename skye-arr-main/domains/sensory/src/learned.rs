//! Frozen learned policy, behind the `learned-policy` feature (off by
//! default). The model loads only from a dual-signed artifact verified with
//! the existing integrity keys, and is evaluated — never trained — inside
//! the desk. Journaling, dual-signing, operator grant, and degraded-mode
//! behavior are identical to the deterministic policy because both are
//! driven through the same [`crate::SensoryDesk`].
//!
//! Posture: Feature learned-policy is off by default. A model loads only from a dual-signed artifact and is evaluated, not trained. skye does not load it.

#![forbid(unsafe_code)]

use crate::{conditioned_thresholds, spread_ppm, Conditioning, SensoryAction, SensoryDecision, SensoryPolicy};
use port_sensory::{ArtifactVerifier, HybridSignatureHex, OrderBookSnapshot, SensoryError, SENSORY_MODEL_DOMAIN};
use subtle::ConstantTimeLess;

/// Frozen linear model over `[volatility_ppm, spread_ppm]`. All fields are
/// fixed-point parts-per-million; there are no floats and no mutators.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenLinearModel {
    pub version: u32,
    pub weights_ppm: [i64; 2],
    pub bias_ppm: i64,
    pub vol_threshold_ppm: u32,
    pub spread_threshold_ppm: u32,
}

/// A dual-signed, frozen learned policy. Constructed only by
/// [`LearnedSensoryPolicy::load`], which verifies the artifact signature
/// before parsing it.
pub struct LearnedSensoryPolicy {
    model: FrozenLinearModel,
}

impl LearnedSensoryPolicy {
    /// Verify-then-load. `artifact` must be
    /// `SENSORY_MODEL_DOMAIN || json`. An artifact that does not verify
    /// against the existing integrity keys never reaches the parser.
    pub fn load(
        verifier: &dyn ArtifactVerifier,
        artifact: &[u8],
        signature: &HybridSignatureHex,
    ) -> Result<Self, SensoryError> {
        verifier.verify(artifact, signature)?;
        let body = artifact
            .strip_prefix(SENSORY_MODEL_DOMAIN)
            .ok_or_else(|| SensoryError::Config("model artifact missing domain prefix".into()))?;
        let model: FrozenLinearModel = serde_json::from_slice(body)
            .map_err(|e| SensoryError::Config(format!("model artifact: {e}")))?;
        if model.version != 1 {
            return Err(SensoryError::Config("unsupported model version".into()));
        }
        if model.vol_threshold_ppm > 1_000_000 || model.spread_threshold_ppm > 1_000_000 {
            return Err(SensoryError::Config("model thresholds out of range".into()));
        }
        Ok(Self { model })
    }
}

impl SensoryPolicy for LearnedSensoryPolicy {
    fn evaluate(
        &self,
        snapshot: &OrderBookSnapshot,
        conditioning: &Conditioning,
    ) -> Result<SensoryDecision, SensoryError> {
        let spread = spread_ppm(snapshot);
        let score = self
            .model
            .weights_ppm
            .iter()
            .zip([i64::from(snapshot.volatility_ppm), i64::from(spread.min(i64::MAX as u32))])
            .fold(self.model.bias_ppm, |acc, (w, x)| {
                acc.saturating_add(w.saturating_mul(x) / 1_000_000)
            });
        let score_ppm = u32::try_from(score.clamp(0, i64::from(u32::MAX))).unwrap_or(u32::MAX);
        let (vol_threshold, spread_threshold) = conditioned_thresholds(
            self.model.vol_threshold_ppm,
            self.model.spread_threshold_ppm,
            conditioning.regime,
        );
        let spread_above: bool = (!spread.ct_lt(&spread_threshold)).into();
        if spread_above {
            return Ok(SensoryDecision {
                symbol: snapshot.symbol.clone(),
                action: SensoryAction::Halt,
                score_ppm: spread,
                reason: "spread above regime-conditioned threshold".into(),
            });
        }

        // Constant-time threshold comparisons, as in the deterministic policy.
        let vol_above: bool = (!score_ppm.ct_lt(&vol_threshold)).into();
        if vol_above {
            return Ok(SensoryDecision {
                symbol: snapshot.symbol.clone(),
                action: SensoryAction::Alert,
                score_ppm,
                reason: "learned score above regime-conditioned threshold".into(),
            });
        }
        Ok(SensoryDecision {
            symbol: snapshot.symbol.clone(),
            action: SensoryAction::Hold,
            score_ppm,
            reason: "within bounds".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain_market::regime_detector::Regime;

    #[test]
    fn spread_halt_precedes_learned_alert() {
        let policy = LearnedSensoryPolicy {
            model: FrozenLinearModel {
                version: 1,
                weights_ppm: [1_000_000, 0],
                bias_ppm: 0,
                vol_threshold_ppm: 5_000,
                spread_threshold_ppm: 2_000,
            },
        };
        let decision = policy
            .evaluate(
                &OrderBookSnapshot {
                    symbol: "BTC".into(),
                    bid: 100.0,
                    ask: 100.5,
                    mid: 100.25,
                    volatility_ppm: 10_000,
                    timestamp_ms: 0,
                },
                &Conditioning {
                    regime: Regime::Neutral,
                    regime_unstable: false,
                    risk_halted: false,
                },
            )
            .unwrap();
        assert_eq!(decision.action, SensoryAction::Halt);
        assert!(decision.reason.contains("spread"));
    }
}
