//! Validated, versioned policy documents separated from domain state machines.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_fixed::{BasisPoints, MicroUsd, MultiplierPpm, Ppm};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Monotonic version number for a policy document.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PolicyVersion(pub u32);

/// Error returned when a [`PolicyDocument`] fails validation.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
#[error("invalid policy ({kind}): {reason}")]
pub struct PolicyError {
    /// Policy kind name.
    pub kind: &'static str,
    /// Validation failure reason.
    pub reason: String,
}

impl ClassifiedError for PolicyError {
    fn class(&self) -> FailureClass {
        FailureClass::PolicyRejected
    }

    fn retryable(&self) -> bool {
        false
    }
}

/// Contract implemented by all validated configuration/policy documents.
pub trait PolicyDocument: Send + Sync {
    /// Stable policy kind identifier.
    const POLICY_KIND: &'static str;

    /// Returns the document's version.
    fn version(&self) -> PolicyVersion;

    /// Validates all policy thresholds and invariants.
    fn validate(&self) -> Result<(), PolicyError>;
}

/// Policy governing market/system regime detection and hysteresis.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RegimePolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Minimum consecutive confirmations required before transitioning regime.
    pub confirmation_count: u32,
    /// Pressure threshold for entering an elevated regime.
    pub elevated_pressure_ppm: Ppm,
}

impl PolicyDocument for RegimePolicy {
    const POLICY_KIND: &'static str = "regime";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        if self.confirmation_count == 0 {
            return Err(PolicyError {
                kind: Self::POLICY_KIND,
                reason: "confirmation_count must be >= 1".to_owned(),
            });
        }
        Ok(())
    }
}

/// Policy governing emotion state transitions and damping.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EmotionTransitionPolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Damping ratio applied per transition.
    pub damping_ppm: Ppm,
}

impl PolicyDocument for EmotionTransitionPolicy {
    const POLICY_KIND: &'static str = "emotion_transition";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        Ok(())
    }
}

/// Policy governing obligation tracking and settlement.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObligationPolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Maximum outstanding obligations permitted concurrently.
    pub max_open_obligations: u32,
}

impl PolicyDocument for ObligationPolicy {
    const POLICY_KIND: &'static str = "obligation";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        if self.max_open_obligations == 0 {
            return Err(PolicyError {
                kind: Self::POLICY_KIND,
                reason: "max_open_obligations must be >= 1".to_owned(),
            });
        }
        Ok(())
    }
}

/// Policy governing courage sizing multipliers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CouragePolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Upper bound on execution multiplier.
    pub max_multiplier: MultiplierPpm,
}

impl PolicyDocument for CouragePolicy {
    const POLICY_KIND: &'static str = "courage";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        if self.max_multiplier < MultiplierPpm::ONE {
            return Err(PolicyError {
                kind: Self::POLICY_KIND,
                reason: "max_multiplier must be >= 1.0x".to_owned(),
            });
        }
        Ok(())
    }
}

/// Policy governing model inference routing and intent limits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InferenceIntentPolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Maximum output tokens permitted per request.
    pub max_output_tokens: u32,
}

impl PolicyDocument for InferenceIntentPolicy {
    const POLICY_KIND: &'static str = "inference_intent";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        if self.max_output_tokens == 0 {
            return Err(PolicyError {
                kind: Self::POLICY_KIND,
                reason: "max_output_tokens must be >= 1".to_owned(),
            });
        }
        Ok(())
    }
}

/// Policy governing execution risk limits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExecutionRiskPolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Maximum single-order notional in micro-USD.
    pub max_notional: MicroUsd,
    /// Maximum acceptable slippage in basis points.
    pub max_slippage_bps: BasisPoints,
}

impl PolicyDocument for ExecutionRiskPolicy {
    const POLICY_KIND: &'static str = "execution_risk";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        if self.max_notional <= MicroUsd::ZERO {
            return Err(PolicyError {
                kind: Self::POLICY_KIND,
                reason: "max_notional must be positive".to_owned(),
            });
        }
        Ok(())
    }
}

/// Policy governing post-hoc reflection cadence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReflectionPolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Minimum events required before triggering reflection.
    pub min_events: u32,
}

impl PolicyDocument for ReflectionPolicy {
    const POLICY_KIND: &'static str = "reflection";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        if self.min_events == 0 {
            return Err(PolicyError {
                kind: Self::POLICY_KIND,
                reason: "min_events must be >= 1".to_owned(),
            });
        }
        Ok(())
    }
}

/// Policy governing continuity decay rates.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContinuityDecayPolicy {
    /// Policy version.
    pub version: PolicyVersion,
    /// Per-interval decay ratio in parts per million.
    pub decay_per_interval_ppm: Ppm,
}

impl PolicyDocument for ContinuityDecayPolicy {
    const POLICY_KIND: &'static str = "continuity_decay";

    fn version(&self) -> PolicyVersion {
        self.version
    }

    fn validate(&self) -> Result<(), PolicyError> {
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn regime_policy_rejects_zero_confirmations() {
        let policy = RegimePolicy {
            version: PolicyVersion(1),
            confirmation_count: 0,
            elevated_pressure_ppm: Ppm::ONE,
        };
        assert!(policy.validate().is_err());
    }
}
