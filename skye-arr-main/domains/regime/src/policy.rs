//! Pure regime classification rules derived from [`RegimePolicy`].

use crate::projection::RegimeKind;
use core_fixed::Ppm;
use core_policy::RegimePolicy;

/// Evaluates target regime classifications from a [`RegimePolicy`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegimeRules;

impl RegimeRules {
    /// Maps a pressure reading to a target [`RegimeKind`] using `policy` thresholds.
    pub fn classify(policy: &RegimePolicy, pressure: Ppm) -> RegimeKind {
        let p = pressure.as_i64();
        let elevated = policy.elevated_pressure_ppm.as_i64();
        let crisis = elevated.saturating_add((1_000_000 - elevated) / 2);
        if p >= crisis {
            RegimeKind::Crisis
        } else if p >= elevated {
            RegimeKind::Elevated
        } else {
            RegimeKind::Calm
        }
    }
}
