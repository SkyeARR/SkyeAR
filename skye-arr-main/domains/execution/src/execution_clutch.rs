//! Runtime-neutral execution-path decision clutch.
//!
//! Selects HOT, YIELD_ARB, COOL, DEFENSIVE, or HOLD from regime,
//! confidence, yield opportunity, and leverage. It performs no blocking I/O
//! except a bounded best-effort journal write supplied through a port.
//!
//! Posture: Selects HOT, YIELD_ARB, COOL, DEFENSIVE, or HOLD. The selection does not broadcast. skye does not call it.

use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "3.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: u128 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Clutch Policy."] pub struct ClutchPolicy {
    #[doc = "Hot min ppm."] pub hot_min_ppm: u32,
    #[doc = "Yield min ppm."] pub yield_min_ppm: u32,
    #[doc = "Cool min ppm."] pub cool_min_ppm: u32,
    #[doc = "Risk off max ppm."] pub risk_off_max_ppm: u32,
    #[doc = "Maximum multiplier ppm."] pub maximum_multiplier_ppm: u32,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for ClutchPolicy {
    fn default() -> Self {
        Self {
            hot_min_ppm: 820_000,
            yield_min_ppm: 750_000,
            cool_min_ppm: 680_000,
            risk_off_max_ppm: 450_000,
            maximum_multiplier_ppm: 2_500_000,
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256,
        }
    }
}
impl ClutchPolicy {
    fn validate(mut self) -> Result<Self, ClutchError> {
        if self.hot_min_ppm > 1_000_000
            || self.yield_min_ppm > 1_000_000
            || self.cool_min_ppm > 1_000_000
            || self.risk_off_max_ppm > 1_000_000
            || self.maximum_multiplier_ppm == 0
            || self.journal_timeout.is_zero()
        {
            return Err(ClutchError::invalid("invalid execution-clutch policy"));
        }
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Pathway."] pub enum Pathway { #[doc = "Hot."] Hot, #[doc = "Yield Arb."] YieldArb, #[doc = "Cool."] Cool, #[doc = "Defensive."] Defensive, #[doc = "Hold."] Hold }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind { #[doc = "Invalid Input."] InvalidInput, #[doc = "Persistence."] Persistence, #[doc = "Poisoned."] Poisoned }
#[derive(Clone, Debug)]
#[doc = "Clutch Error."] pub struct ClutchError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String }
impl ClutchError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: bounded(message.into(), 512) }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }
}
impl fmt::Display for ClutchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for ClutchError {}

#[derive(Clone, Debug)]
#[doc = "Yield Status."] pub struct YieldStatus {
    #[doc = "Explicit opportunity."] pub explicit_opportunity: bool,
    #[doc = "Has early source path."] pub has_early_source_path: bool,
}
#[doc = "Contract for yield opportunity source."] pub trait YieldOpportunitySource: Send + Sync + 'static {
    #[doc = "Status."] fn status(&self) -> Result<YieldStatus, ClutchError>;
}
#[derive(Clone, Debug)]
#[doc = "Engage Context."] pub struct EngageContext {
    #[doc = "Regime."] pub regime: String,
    #[doc = "Confidence ppm."] pub confidence_ppm: u32,
    #[doc = "Yield opportunity."] pub yield_opportunity: Option<bool>,
    #[doc = "Dynamic leverage ppm."] pub dynamic_leverage_ppm: u32,
    #[doc = "Correlation id."] pub correlation_id: Option<String>,
}
impl Default for EngageContext {
    fn default() -> Self {
        Self { regime: "NEUTRAL".into(), confidence_ppm: 500_000,
            yield_opportunity: None, dynamic_leverage_ppm: 1_000_000,
            correlation_id: None }
    }
}
#[derive(Clone, Debug)]
#[doc = "Decision."] pub struct Decision {
    #[doc = "Pathway."] pub pathway: Pathway,
    #[doc = "Confidence ppm."] pub confidence_ppm: u32,
    #[doc = "Reason."] pub reason: String,
    #[doc = "Recommended multiplier ppm."] pub recommended_multiplier_ppm: u32,
    #[doc = "Regime."] pub regime: String,
    #[doc = "Decision micros."] pub decision_micros: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
    #[doc = "Mono ms."] pub mono_ms: u64,
    #[doc = "Correlation id."] pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Execution Path Selected."] ExecutionPathSelected { #[doc = "Decision."] decision: Decision, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Total decisions."] total_decisions: u64, #[doc = "Uptime ms."] uptime_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ClutchError>;
}
#[derive(Clone, Debug, Default)]
#[doc = "Clutch Stats."] pub struct ClutchStats {
    #[doc = "Total decisions."] pub total_decisions: u64,
    #[doc = "Last pathway."] pub last_pathway: Option<Pathway>,
    #[doc = "Last reason."] pub last_reason: Option<String>,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Clutch Status."] pub struct ClutchStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Decisions."] pub decisions: u64,
    #[doc = "Last pathway."] pub last_pathway: Option<Pathway>,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
    #[doc = "Mono ms."] pub mono_ms: u64,
}

struct State {
    last_decision: Option<Decision>,
    decision_count: u64,
    shutting_down: bool,
    flush_result: Option<Result<(), ClutchError>>,
}
#[doc = "Execution Clutch."] pub struct ExecutionClutch {
    yield_source: Option<Arc<dyn YieldOpportunitySource>>,
    journal: Arc<dyn Journal>,
    policy: ClutchPolicy,
    state: Mutex<State>,
    started: Instant,
}
impl ExecutionClutch {
    #[doc = "New."] pub fn new(yield_source: Option<Arc<dyn YieldOpportunitySource>>,
        journal: Arc<dyn Journal>, policy: ClutchPolicy) -> Result<Self, ClutchError> {
        let policy = policy.validate()?;
        let clutch = Self { yield_source, journal, policy,
            state: Mutex::new(State { last_decision: None, decision_count: 0,
                shutting_down: false, flush_result: None }), started: Instant::now() };
        let _ = clutch.journal.append(&JournalEvent::Initialized {
            wall_ms: unix_ms(), mono_ms: millis(clutch.started.elapsed()) },
            clutch.policy.journal_timeout);
        Ok(clutch)
    }

    #[doc = "Engage."] pub fn engage(&self, context: &EngageContext) -> Decision {
        let started = Instant::now();
        let mut state = match self.state.lock() {
            Ok(value) => value,
            Err(_) => return hold(context, "state_unavailable", started.elapsed(), self.started.elapsed()),
        };
        if state.shutting_down {
            return hold(context, "shutdown", started.elapsed(), self.started.elapsed());
        }
        let confidence = context.confidence_ppm.min(1_000_000);
        let leverage = context.dynamic_leverage_ppm;
        let regime = if valid_identifier(&context.regime, self.policy.max_identifier_len) {
            context.regime.clone()
        } else { "NEUTRAL".into() };
        let yield_opportunity = context.yield_opportunity.unwrap_or(false)
            || self.yield_source.as_ref().and_then(|source| source.status().ok())
                .map(|status| status.explicit_opportunity || status.has_early_source_path)
                .unwrap_or(false);
        let (pathway, base, exponent_milli, reason) = if confidence >= self.policy.hot_min_ppm
            && regime == "BULL" {
            (Pathway::Hot, 1_850_000u128, 1_600u32, "high_confidence_bull")
        } else if yield_opportunity && confidence >= self.policy.yield_min_ppm {
            (Pathway::YieldArb, 1_450_000, 1_400, "yield_arb_opportunity")
        } else if confidence >= self.policy.cool_min_ppm {
            (Pathway::Cool, 850_000, 1_300, "solid_confidence")
        } else if regime == "BEAR" || confidence < self.policy.risk_off_max_ppm {
            (Pathway::Defensive, 250_000, 1_000, "risk_off")
        } else {
            (Pathway::Hold, 0, 1_000, "default_hold")
        };
        let curved = curved_multiplier(base, confidence, exponent_milli);
        let recommended = curved.saturating_mul(u128::from(leverage)) / PPM_SCALE;
        let recommended = recommended.min(u128::from(self.policy.maximum_multiplier_ppm)) as u32;
        let decision = Decision { pathway, confidence_ppm: confidence,
            reason: reason.into(), recommended_multiplier_ppm: recommended,
            regime, decision_micros: micros(started.elapsed()), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()), correlation_id: context.correlation_id.clone() };
        state.last_decision = Some(decision.clone());
        state.decision_count = state.decision_count.saturating_add(1);
        drop(state);
        // Bounded best effort. A stuck journal must not block pathway selection.
        let _ = self.journal.append(&JournalEvent::ExecutionPathSelected {
            decision: decision.clone(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
        decision
    }

    #[doc = "Stats."] pub fn stats(&self) -> ClutchStats {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ClutchStats { total_decisions: state.decision_count,
            last_pathway: state.last_decision.as_ref().map(|value| value.pathway),
            last_reason: state.last_decision.as_ref().map(|value| value.reason.clone()),
            uptime_ms: millis(self.started.elapsed()) }
    }
    #[doc = "Status."] pub fn status(&self) -> ClutchStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ClutchStatus { component: "ExecutionClutch", version: VERSION,
            healthy: !state.shutting_down, shutting_down: state.shutting_down,
            decisions: state.decision_count,
            last_pathway: state.last_decision.as_ref().map(|value| value.pathway),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }
    }
    #[doc = "Flush."] pub fn flush(&self) -> Result<(), ClutchError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        state.shutting_down = true;
        let count = state.decision_count;
        drop(state);
        let result = self.journal.append(&JournalEvent::Flushed {
            total_decisions: count, uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout);
        self.state.lock().map_err(poison)?.flush_result = Some(result.clone());
        result
    }
}

fn hold(context: &EngageContext, reason: &str, decision: Duration, uptime: Duration) -> Decision {
    Decision { pathway: Pathway::Hold, confidence_ppm: 0, reason: reason.into(),
        recommended_multiplier_ppm: 0, regime: context.regime.clone(),
        decision_micros: micros(decision), wall_ms: unix_ms(), mono_ms: millis(uptime),
        correlation_id: context.correlation_id.clone() }
}
fn curved_multiplier(base: u128, confidence_ppm: u32, exponent_milli: u32) -> u128 {
    if base == 0 { return 0; }
    // Deterministic fixed-point approximation of c^e for e in [1.0, 2.0]:
    // interpolate between c and c^2. The source exponents are 1.3, 1.4, and 1.6.
    let c = u128::from(confidence_ppm);
    let c2 = c.saturating_mul(c) / PPM_SCALE;
    let fraction = u128::from(exponent_milli.saturating_sub(1_000).min(1_000));
    let power = c.saturating_mul(1_000 - fraction) / 1_000
        + c2.saturating_mul(fraction) / 1_000;
    base.saturating_mul(power) / PPM_SCALE
}
fn valid_identifier(value: &str, max: usize) -> bool {
    let value = value.trim();
    !value.is_empty() && value.len() <= max && !value.bytes().any(|b| b.is_ascii_control())
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end=max; while !value.is_char_boundary(end){end=end.saturating_sub(1);} value.truncate(end); value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> ClutchError {
    ClutchError::new(ErrorKind::Poisoned, "execution-clutch lock poisoned")
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn micros(duration: Duration) -> u64 { u64::try_from(duration.as_micros()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Quiet;
    impl Journal for Quiet {
        fn append(&self, _event: &JournalEvent, _timeout: std::time::Duration) -> Result<(), ClutchError> {
            Ok(())
        }
    }

    #[test]
    fn low_confidence_holds_the_defensive_path() {
        let clutch = match ExecutionClutch::new(None, Arc::new(Quiet), ClutchPolicy::default()) {
            Ok(clutch) => clutch,
            Err(_) => unreachable!("clutch must construct"),
        };
        let decision = clutch.engage(&EngageContext {
            regime: "NEUTRAL".into(),
            confidence_ppm: 100_000,
            yield_opportunity: Some(false),
            dynamic_leverage_ppm: 1_000_000,
            correlation_id: None,
        });
        assert_eq!(decision.pathway, Pathway::Defensive);
        assert_eq!(decision.reason, "risk_off");
    }
}
