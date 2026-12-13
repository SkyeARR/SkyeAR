//! Deterministic, chain-neutral pre-execution gate.
//!
//! Evaluates signals through an ordered fail-closed pipeline. External judgments are
//! injected as typed guard steps; the gate owns validation, freshness, deduplication,
//! stage ordering, bounded statistics, journaling, and terminal shutdown.
//!
//! Posture: Fail-closed checks on a signal. A pass is not a seal and not a send. skye does not call it.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "4.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Gate Policy."] pub struct GatePolicy {
    #[doc = "Maximum signal age."] pub maximum_signal_age: Duration,
    #[doc = "Deduplication window."] pub deduplication_window: Duration,
    #[doc = "Maximum signal size bytes."] pub maximum_signal_size_bytes: usize,
    #[doc = "Maximum adversarial pressure ppm."] pub maximum_adversarial_pressure_ppm: i64,
    #[doc = "Forbidden regimes."] pub forbidden_regimes: Vec<String>,
    #[doc = "Default network."] pub default_network: Option<String>,
    #[doc = "Deduplication capacity."] pub deduplication_capacity: usize,
    #[doc = "History capacity."] pub history_capacity: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for GatePolicy {
    fn default() -> Self {
        Self { maximum_signal_age: Duration::from_secs(30),
            deduplication_window: Duration::from_secs(5),
            maximum_signal_size_bytes: 8_192,
            maximum_adversarial_pressure_ppm: 800_000,
            forbidden_regimes: Vec::new(), default_network: None,
            deduplication_capacity: 8_192, history_capacity: 512,
            journal_timeout: Duration::from_secs(2), max_identifier_len: 256 }
    }
}
impl GatePolicy {
    fn validate(mut self) -> Result<Self, GateError> {
        if self.maximum_signal_age.is_zero() || self.deduplication_window.is_zero()
            || self.maximum_signal_size_bytes == 0
            || !(0..=PPM_SCALE).contains(&self.maximum_adversarial_pressure_ppm)
            || self.journal_timeout.is_zero() {
            return Err(GateError::invalid("invalid pre-execution gate policy"));
        }
        self.deduplication_capacity = self.deduplication_capacity.clamp(1, 1_000_000);
        self.history_capacity = self.history_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[doc = "Gate Stage."] pub enum GateStage {
    #[doc = "Mathematical Safety."] MathematicalSafety,
    #[doc = "Signal Validation."] SignalValidation,
    #[doc = "Signal Age."] SignalAge,
    #[doc = "Duplicate."] Duplicate,
    #[doc = "Regime."] Regime,
    #[doc = "Quorum."] Quorum,
    #[doc = "Adaptive Assessment."] AdaptiveAssessment,
    #[doc = "Drawdown."] Drawdown,
    #[doc = "Operation Viability."] OperationViability,
    #[doc = "Fee Viability."] FeeViability,
    #[doc = "Adversarial Ordering."] AdversarialOrdering,
    #[doc = "Network Health."] NetworkHealth,
}

const REQUIRED_STAGES: &[GateStage] = &[
    GateStage::MathematicalSafety,
    GateStage::Regime,
    GateStage::Quorum,
    GateStage::AdaptiveAssessment,
    GateStage::Drawdown,
    GateStage::OperationViability,
    GateStage::FeeViability,
    GateStage::AdversarialOrdering,
    GateStage::NetworkHealth,
];
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Verdict."] pub enum Verdict { #[doc = "Approved."] Approved, #[doc = "Rejected."] Rejected }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Reason Code."] pub enum ReasonCode {
    #[doc = "All Gates Passed."] AllGatesPassed,
    #[doc = "Mathematical Veto."] MathematicalVeto,
    #[doc = "Signal Invalid."] SignalInvalid,
    #[doc = "Signal Stale."] SignalStale,
    #[doc = "Signal Duplicate."] SignalDuplicate,
    #[doc = "Regime Forbidden."] RegimeForbidden,
    #[doc = "Regime Unavailable."] RegimeUnavailable,
    #[doc = "Quorum Unhealthy."] QuorumUnhealthy,
    #[doc = "Adaptive Veto."] AdaptiveVeto,
    #[doc = "Adaptive Unavailable."] AdaptiveUnavailable,
    #[doc = "Drawdown Breached."] DrawdownBreached,
    #[doc = "Kill Switch Active."] KillSwitchActive,
    #[doc = "Operation Failure Limit."] OperationFailureLimit,
    #[doc = "Fee Limit Exceeded."] FeeLimitExceeded,
    #[doc = "Fee Guard Unavailable."] FeeGuardUnavailable,
    #[doc = "Adversarial Pressure High."] AdversarialPressureHigh,
    #[doc = "Adversarial Check Failed."] AdversarialCheckFailed,
    #[doc = "Network Unavailable."] NetworkUnavailable,
    #[doc = "Unexpected Gate Error."] UnexpectedGateError,
    #[doc = "Shutting Down."] ShuttingDown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind { #[doc = "Invalid Input."] InvalidInput, #[doc = "Dependency."] Dependency, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned }
#[derive(Clone, Debug)]
#[doc = "Gate Error."] pub struct GateError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl GateError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for GateError {}

#[derive(Clone, Debug)]
#[doc = "Signal."] pub struct Signal {
    #[doc = "Signal id."] pub signal_id: String,
    #[doc = "Signal type."] pub signal_type: String,
    #[doc = "Asset id."] pub asset_id: Option<String>,
    #[doc = "Network id."] pub network_id: Option<String>,
    #[doc = "Observed wall ms."] pub observed_wall_ms: u64,
    #[doc = "Serialized size bytes."] pub serialized_size_bytes: usize,
    #[doc = "Historical."] pub historical: bool,
    #[doc = "Attributes."] pub attributes: BTreeMap<String, String>,
}
#[derive(Clone, Debug, Default)]
#[doc = "Evaluation Context."] pub struct EvaluationContext {
    #[doc = "Network id."] pub network_id: Option<String>,
    #[doc = "Elapsed."] pub elapsed: Duration,
    #[doc = "Attributes."] pub attributes: BTreeMap<String, String>,
}
#[derive(Clone, Debug)]
#[doc = "Stage Decision."] pub struct StageDecision {
    #[doc = "Approved."] pub approved: bool,
    #[doc = "Reason."] pub reason: ReasonCode,
    #[doc = "Detail."] pub detail: String,
    #[doc = "Metadata."] pub metadata: BTreeMap<String, String>,
}
impl StageDecision {
    #[doc = "Approved."] pub fn approved() -> Self {
        Self { approved: true, reason: ReasonCode::AllGatesPassed,
            detail: String::new(), metadata: BTreeMap::new() }
    }
    #[doc = "Rejected."] pub fn rejected(reason: ReasonCode, detail: impl Into<String>) -> Self {
        Self { approved: false, reason, detail: bounded(detail.into(), 512),
            metadata: BTreeMap::new() }
    }
}

#[doc = "Contract for gate check."] pub trait GateCheck: Send + Sync + 'static {
    #[doc = "Stage."] fn stage(&self) -> GateStage;
    #[doc = "Evaluate."] fn evaluate(&self, signal: &Signal, context: &EvaluationContext)
        -> Result<StageDecision, GateError>;
}
#[derive(Clone, Debug)]
#[doc = "Gate Result."] pub struct GateResult {
    #[doc = "Verdict."] pub verdict: Verdict,
    #[doc = "Reason."] pub reason: ReasonCode,
    #[doc = "Passed."] pub passed: Vec<GateStage>,
    #[doc = "Failed."] pub failed: Vec<GateStage>,
    #[doc = "Metadata."] pub metadata: BTreeMap<String, String>,
    #[doc = "Evaluation ms."] pub evaluation_ms: u64,
}
#[derive(Clone, Debug, Default)]
#[doc = "Gate Stats."] pub struct GateStats {
    #[doc = "Approved."] pub approved: u64,
    #[doc = "Rejected."] pub rejected: u64,
    #[doc = "By reason."] pub by_reason: BTreeMap<String, u64>,
    #[doc = "By stage."] pub by_stage: BTreeMap<String, u64>,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Stage count."] stage_count: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Evaluated."] Evaluated { #[doc = "Signal id."] signal_id: String, #[doc = "Result."] result: GateResult,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: GateStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), GateError>;
}
#[derive(Clone, Debug)]
#[doc = "Gate Status."] pub struct GateStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Evaluating."] pub evaluating: bool,
    #[doc = "Deduplication entries."] pub deduplication_entries: usize,
    #[doc = "Stage count."] pub stage_count: usize,
    #[doc = "Stats."] pub stats: GateStats,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    recent: HashMap<String, Instant>,
    recent_order: VecDeque<String>,
    history: VecDeque<GateResult>,
    stats: GateStats,
    healthy: bool,
    shutting_down: bool,
    evaluating: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), GateError>>,
}

#[doc = "Pre Execution Gate."] pub struct PreExecutionGate {
    checks: Vec<Arc<dyn GateCheck>>,
    journal: Arc<dyn Journal>,
    policy: GatePolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl PreExecutionGate {
    #[doc = "New."] pub fn new(mut checks: Vec<Arc<dyn GateCheck>>, journal: Arc<dyn Journal>,
        policy: GatePolicy) -> Result<Self, GateError> {
        let policy = policy.validate()?;
        checks.sort_by_key(|check| check.stage());
        let mut previous = None;
        for check in &checks {
            if previous == Some(check.stage()) {
                return Err(GateError::invalid("duplicate gate stage"));
            }
            previous = Some(check.stage());
        }
        let gate = Self { checks, journal, policy: policy.clone(),
            state: Mutex::new(State { recent: HashMap::new(),
                recent_order: VecDeque::new(),
                history: VecDeque::with_capacity(policy.history_capacity),
                stats: GateStats::default(), healthy: true, shutting_down: false,
                evaluating: false, flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() };
        gate.journal.append(&JournalEvent::Initialized { stage_count: gate.checks.len(),
            wall_ms: unix_ms(), mono_ms: millis(gate.started.elapsed()) },
            gate.policy.journal_timeout)?;
        Ok(gate)
    }

    #[doc = "Is duplicate."] pub fn is_duplicate(&self, signal: &Signal) -> bool {
        let Some(asset) = signal.asset_id.as_ref() else { return false; };
        let key = format!("{}:{}", signal.signal_type, asset);
        let Ok(mut state) = self.state.lock() else { return true; };
        prune_recent(&mut state, self.policy.deduplication_window);
        state.recent.contains_key(&key)
    }

    #[doc = "Evaluate."] pub fn evaluate(&self, signal: &Signal, context: &EvaluationContext)
        -> Result<GateResult, GateError> {
        self.ensure_running()?;
        validate_signal(signal, &self.policy)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.evaluating && !state.shutting_down {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
            if state.shutting_down {
                return Err(GateError::new(ErrorKind::ShuttingDown,
                    "pre-execution gate is shutting down", false));
            }
            state.evaluating = true;
        }
        let _guard = EvaluationGuard { state: &self.state, cv: &self.state_cv };
        let started = Instant::now();
        let mut passed = Vec::new();
        let mut metadata = BTreeMap::new();

        if !signal.historical {
            let age = unix_ms().saturating_sub(signal.observed_wall_ms);
            if age > millis(self.policy.maximum_signal_age) {
                return self.finish(signal, reject(ReasonCode::SignalStale,
                    GateStage::SignalAge, passed, metadata, started));
            }
        }
        passed.push(GateStage::SignalValidation);
        passed.push(GateStage::SignalAge);

        if let Some(asset) = &signal.asset_id {
            let key = format!("{}:{}", signal.signal_type, asset);
            let mut state = self.state.lock().map_err(poison)?;
            prune_recent(&mut state, self.policy.deduplication_window);
            if state.recent.contains_key(&key) {
                drop(state);
                return self.finish(signal, reject(ReasonCode::SignalDuplicate,
                    GateStage::Duplicate, passed, metadata, started));
            }
            insert_recent(&mut state, key, self.policy.deduplication_capacity);
        }
        passed.push(GateStage::Duplicate);

        for check in &self.checks {
            if matches!(check.stage(), GateStage::SignalValidation
                | GateStage::SignalAge | GateStage::Duplicate) { continue; }
            let decision = match check.evaluate(signal, context) {
                Ok(value) => value,
                Err(error) => StageDecision::rejected(reason_for_failure(check.stage()), error.to_string()),
            };
            metadata.extend(decision.metadata);
            if !decision.approved {
                return self.finish(signal, reject(decision.reason,
                    check.stage(), passed, metadata, started));
            }
            passed.push(check.stage());
        }
        if let Some(reason) = self.policy_rejection(signal, context) {
            return self.finish(signal, reject(reason.0, reason.1, passed, metadata, started));
        }
        if let Some(missing) = REQUIRED_STAGES.iter().copied()
            .find(|stage| !self.checks.iter().any(|check| check.stage() == *stage)) {
            return self.finish(signal, reject(reason_for_failure(missing),
                missing, passed, metadata, started));
        }
        let result = GateResult { verdict: Verdict::Approved,
            reason: ReasonCode::AllGatesPassed, passed, failed: Vec::new(),
            metadata, evaluation_ms: millis(started.elapsed()) };
        self.finish(signal, result)
    }

    fn finish(&self, signal: &Signal, result: GateResult)
        -> Result<GateResult, GateError> {
        self.journal.append(&JournalEvent::Evaluated {
            signal_id: signal.signal_id.clone(), result: result.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        let mut state = self.state.lock().map_err(poison)?;
        match result.verdict {
            Verdict::Approved => state.stats.approved = state.stats.approved.saturating_add(1),
            Verdict::Rejected => state.stats.rejected = state.stats.rejected.saturating_add(1),
        }
        let reason = format!("{:?}", result.reason);
        *state.stats.by_reason.entry(reason).or_default() += 1;
        for stage in &result.failed {
            *state.stats.by_stage.entry(format!("{:?}", stage)).or_default() += 1;
        }
        if state.history.len() == self.policy.history_capacity { state.history.pop_front(); }
        state.history.push_back(result.clone());
        Ok(result)
    }

    fn policy_rejection(&self, _signal: &Signal, context: &EvaluationContext)
        -> Option<(ReasonCode, GateStage)> {
        let regime = context.attributes.get("regime");
        match regime {
            Some(regime) if self.policy.forbidden_regimes.iter().any(|item| item == regime) => {
                return Some((ReasonCode::RegimeForbidden, GateStage::Regime));
            }
            None if !self.policy.forbidden_regimes.is_empty() => {
                return Some((ReasonCode::RegimeUnavailable, GateStage::Regime));
            }
            _ => {}
        }
        let pressure = context.attributes.get("adversarial_pressure_ppm");
        if let Some(raw) = pressure {
            match raw.parse::<i64>() {
                Ok(ppm) if ppm > self.policy.maximum_adversarial_pressure_ppm => {
                    return Some((ReasonCode::AdversarialPressureHigh, GateStage::AdversarialOrdering));
                }
                Ok(_) => {}
                Err(_) => return Some((ReasonCode::AdversarialCheckFailed, GateStage::AdversarialOrdering)),
            }
        }
        None
    }

    #[doc = "Status."] pub fn status(&self) -> GateStatus {
        let mut state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        prune_recent(&mut state, self.policy.deduplication_window);
        GateStatus { component: "PreExecutionGate", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, evaluating: state.evaluating,
            deduplication_entries: state.recent.len(), stage_count: self.checks.len(),
            stats: state.stats.clone(), uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), GateError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.evaluating { state = self.state_cv.wait(state).map_err(poison)?; }
        let stats = state.stats.clone();
        drop(state);
        let result = self.journal.append(&JournalEvent::Flushed { stats,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout);
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }
    fn ensure_running(&self) -> Result<(), GateError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(GateError::new(ErrorKind::ShuttingDown,
                "pre-execution gate is shut down", false))
        } else { Ok(()) }
    }
}

struct EvaluationGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for EvaluationGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.evaluating = false;
            self.cv.notify_all();
        }
    }
}
fn reject(reason: ReasonCode, stage: GateStage, passed: Vec<GateStage>,
    metadata: BTreeMap<String, String>, started: Instant) -> GateResult {
    GateResult { verdict: Verdict::Rejected, reason, passed,
        failed: vec![stage], metadata, evaluation_ms: millis(started.elapsed()) }
}
fn reason_for_failure(stage: GateStage) -> ReasonCode {
    match stage {
        GateStage::MathematicalSafety => ReasonCode::MathematicalVeto,
        GateStage::Regime => ReasonCode::RegimeUnavailable,
        GateStage::Quorum => ReasonCode::QuorumUnhealthy,
        GateStage::AdaptiveAssessment => ReasonCode::AdaptiveUnavailable,
        GateStage::Drawdown => ReasonCode::KillSwitchActive,
        GateStage::OperationViability => ReasonCode::OperationFailureLimit,
        GateStage::FeeViability => ReasonCode::FeeGuardUnavailable,
        GateStage::AdversarialOrdering => ReasonCode::AdversarialCheckFailed,
        GateStage::NetworkHealth => ReasonCode::NetworkUnavailable,
        _ => ReasonCode::UnexpectedGateError,
    }
}
fn validate_signal(signal: &Signal, policy: &GatePolicy) -> Result<(), GateError> {
    validated(&signal.signal_id, policy.max_identifier_len)?;
    validated(&signal.signal_type, policy.max_identifier_len)?;
    if let Some(asset) = &signal.asset_id { validated(asset, policy.max_identifier_len)?; }
    let network = signal.network_id.as_ref().or(policy.default_network.as_ref());
    if network.is_none() || signal.observed_wall_ms == 0
        || signal.serialized_size_bytes > policy.maximum_signal_size_bytes
        || signal.observed_wall_ms > unix_ms().saturating_add(300_000) {
        return Err(GateError::invalid("signal validation failed"));
    }
    Ok(())
}
fn prune_recent(state: &mut State, window: Duration) {
    while let Some(key) = state.recent_order.front().cloned() {
        let expired = state.recent.get(&key)
            .map(|seen| seen.elapsed() > window).unwrap_or(true);
        if !expired { break; }
        state.recent_order.pop_front();
        state.recent.remove(&key);
    }
}
fn insert_recent(state: &mut State, key: String, capacity: usize) {
    state.recent.insert(key.clone(), Instant::now());
    state.recent_order.push_back(key);
    while state.recent.len() > capacity {
        if let Some(oldest) = state.recent_order.pop_front() { state.recent.remove(&oldest); }
    }
}
fn validated(value: &str, max: usize) -> Result<String, GateError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(GateError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> GateError {
    GateError::new(ErrorKind::Poisoned, "pre-execution-gate lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;

    struct OkJournal;
    impl Journal for OkJournal {
        fn append(&self, _: &JournalEvent, _: Duration) -> Result<(), GateError> { Ok(()) }
    }

    fn signal(extra: BTreeMap<String, String>) -> Signal {
        Signal { signal_id: "sig".into(), signal_type: "enter".into(),
            asset_id: Some("btc".into()), network_id: Some("main".into()),
            observed_wall_ms: unix_ms(), serialized_size_bytes: 32,
            historical: false, attributes: extra }
    }

    #[test]
    fn empty_check_list_does_not_approve() {
        let gate = PreExecutionGate::new(vec![], Arc::new(OkJournal), GatePolicy::default())
            .expect("gate");
        let result = gate.evaluate(&signal(BTreeMap::new()), &EvaluationContext::default())
            .expect("eval");
        assert_eq!(result.verdict, Verdict::Rejected);
        assert_ne!(result.reason, ReasonCode::AllGatesPassed);
    }

    #[test]
    fn forbidden_regime_is_rejected() {
        let mut policy = GatePolicy::default();
        policy.forbidden_regimes = vec!["PANIC".into()];
        let gate = PreExecutionGate::new(vec![], Arc::new(OkJournal), policy).expect("gate");
        let context = EvaluationContext {
            attributes: BTreeMap::from([("regime".into(), "PANIC".into())]),
            ..EvaluationContext::default()
        };
        let result = gate.evaluate(&signal(BTreeMap::new()), &context).expect("eval");
        assert_eq!(result.verdict, Verdict::Rejected);
        assert_eq!(result.reason, ReasonCode::RegimeForbidden);
    }

    #[test]
    fn untrusted_signal_attributes_cannot_mask_trusted_policy_values() {
        let mut policy = GatePolicy::default();
        policy.forbidden_regimes = vec!["PANIC".into()];
        let gate = PreExecutionGate::new(vec![], Arc::new(OkJournal), policy).expect("gate");
        let signal = signal(BTreeMap::from([
            ("regime".into(), "SAFE".into()),
            ("adversarial_pressure_ppm".into(), "0".into()),
        ]));
        let context = EvaluationContext {
            attributes: BTreeMap::from([
                ("regime".into(), "PANIC".into()),
                ("adversarial_pressure_ppm".into(), "900000".into()),
            ]),
            ..EvaluationContext::default()
        };
        assert_eq!(
            gate.policy_rejection(&signal, &context),
            Some((ReasonCode::RegimeForbidden, GateStage::Regime))
        );
    }
}
