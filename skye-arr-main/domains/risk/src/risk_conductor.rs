//! Chain-neutral global risk conductor.
//!
//! Aggregates fail-safe equity snapshots from registered execution ports, enforces
//! global drawdown protection and per-domain exposure limits, journals before halt,
//! broadcasts idempotent halt commands, and persists state atomically through ports.
//!
//! Posture: Global risk decision from injected inputs. A pass is not a send. skye does not call it. Failure should stop the caller, not guess.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Risk Policy."] pub struct RiskPolicy {
    #[doc = "Initial capital atomic."] pub initial_capital_atomic: u128,
    #[doc = "Global drawdown limit ppm."] pub global_drawdown_limit_ppm: i64,
    #[doc = "Maximum domain exposure ppm."] pub maximum_domain_exposure_ppm: i64,
    #[doc = "Minimum snapshots before halt."] pub minimum_snapshots_before_halt: u64,
    #[doc = "Snapshot timeout."] pub snapshot_timeout: Duration,
    #[doc = "Maximum snapshot age."] pub maximum_snapshot_age: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Maximum ports."] pub maximum_ports: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for RiskPolicy {
    fn default() -> Self {
        Self {
            initial_capital_atomic: 1,
            global_drawdown_limit_ppm: 200_000,
            maximum_domain_exposure_ppm: 600_000,
            minimum_snapshots_before_halt: 3,
            snapshot_timeout: Duration::from_secs(4),
            maximum_snapshot_age: Duration::from_secs(30),
            journal_timeout: Duration::from_secs(2),
            persistence_timeout: Duration::from_secs(5),
            maximum_ports: 128,
            max_identifier_len: 256,
        }
    }
}
impl RiskPolicy {
    fn validate(mut self) -> Result<Self, RiskError> {
        if self.initial_capital_atomic == 0
            || !(1..PPM_SCALE).contains(&self.global_drawdown_limit_ppm)
            || !(1..=PPM_SCALE).contains(&self.maximum_domain_exposure_ppm)
            || self.minimum_snapshots_before_halt == 0
            || self.snapshot_timeout.is_zero()
            || self.maximum_snapshot_age.is_zero()
            || self.journal_timeout.is_zero()
            || self.persistence_timeout.is_zero()
        {
            return Err(RiskError::invalid("invalid global-risk policy"));
        }
        self.maximum_ports = self.maximum_ports.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Snapshot."] Snapshot, #[doc = "Global Halt."] GlobalHalt, #[doc = "Exposure."] Exposure, #[doc = "Persistence."] Persistence,
    #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Risk Error."] pub struct RiskError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl RiskError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for RiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for RiskError {}

#[derive(Clone, Debug)]
#[doc = "Equity Snapshot."] pub struct EquitySnapshot {
    #[doc = "Domain id."] pub domain_id: String,
    #[doc = "Equity atomic."] pub equity_atomic: u128,
    #[doc = "Observed wall ms."] pub observed_wall_ms: u64,
}
#[doc = "Contract for risk port."] pub trait RiskPort: Send + Sync + 'static {
    #[doc = "Snapshot."] fn snapshot(&self, timeout: Duration) -> Result<EquitySnapshot, RiskError>;
    #[doc = "Halt."] fn halt(&self, reason: &str) -> Result<(), RiskError>;
}
#[doc = "Contract for trade invariant port."] pub trait TradeInvariantPort: Send + Sync + 'static {
    #[doc = "Set global halt."] fn set_global_halt(&self, halted: bool, reason: &str) -> Result<(), RiskError>;
}

#[derive(Clone, Debug, Default)]
#[doc = "Online Moments."] pub struct OnlineMoments {
    #[doc = "Count."] pub count: u64,
    #[doc = "Mean atomic."] pub mean_atomic: i128,
    #[doc = "M2 atomic squared."] pub m2_atomic_squared: u128,
}
impl OnlineMoments {
    fn push(&mut self, value: u128) {
        let Ok(value) = i128::try_from(value) else { return; };
        self.count = self.count.saturating_add(1);
        let delta = value.saturating_sub(self.mean_atomic);
        self.mean_atomic = self.mean_atomic.saturating_add(
            delta / i128::from(self.count));
        let delta2 = value.saturating_sub(self.mean_atomic);
        self.m2_atomic_squared = self.m2_atomic_squared.saturating_add(
            delta.saturating_mul(delta2).unsigned_abs());
    }
    #[doc = "Variance atomic squared."] pub fn variance_atomic_squared(&self) -> u128 {
        if self.count < 2 { 0 } else { self.m2_atomic_squared / u128::from(self.count - 1) }
    }
}

#[derive(Clone, Debug)]
#[doc = "Stored Risk State."] pub struct StoredRiskState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Halted."] pub halted: bool,
    #[doc = "Halted wall ms."] pub halted_wall_ms: Option<u64>,
    #[doc = "Halt drawdown ppm."] pub halt_drawdown_ppm: i64,
    #[doc = "Peak equity atomic."] pub peak_equity_atomic: u128,
    #[doc = "Initial capital atomic."] pub initial_capital_atomic: u128,
    #[doc = "Snapshot count."] pub snapshot_count: u64,
    #[doc = "Saved wall ms."] pub saved_wall_ms: u64,
}
#[doc = "Contract for risk state store."] pub trait RiskStateStore: Send + Sync + 'static {
    #[doc = "Load."] fn load(&self, timeout: Duration) -> Result<Option<StoredRiskState>, RiskError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredRiskState, timeout: Duration)
        -> Result<(), RiskError>;
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Restored halt."] restored_halt: bool, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Evaluation."] Evaluation { #[doc = "Total equity atomic."] total_equity_atomic: u128, #[doc = "Peak equity atomic."] peak_equity_atomic: u128,
        #[doc = "Drawdown ppm."] drawdown_ppm: i64, #[doc = "Snapshots."] snapshots: u64, #[doc = "Evaluation ms."] evaluation_ms: u64,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Exposure Exceeded."] ExposureExceeded { #[doc = "Domain id."] domain_id: String, #[doc = "Exposure ppm."] exposure_ppm: i64,
        #[doc = "Limit ppm."] limit_ppm: i64, #[doc = "Equity atomic."] equity_atomic: u128, #[doc = "Total equity atomic."] total_equity_atomic: u128,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Global Halt Activated."] GlobalHaltActivated { #[doc = "Total equity atomic."] total_equity_atomic: u128, #[doc = "Drawdown ppm."] drawdown_ppm: i64,
        #[doc = "Limit ppm."] limit_ppm: i64, #[doc = "Peak equity atomic."] peak_equity_atomic: u128, #[doc = "Ports."] ports: Vec<String>,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Halt Broadcast Failed."] HaltBroadcastFailed { #[doc = "Port id."] port_id: String, #[doc = "Detail."] detail: String,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Global Halt Cleared."] GlobalHaltCleared { #[doc = "Reason."] reason: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Halted."] halted: bool, #[doc = "Snapshot count."] snapshot_count: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), RiskError>;
}

#[derive(Clone, Debug)]
#[doc = "Evaluation Report."] pub struct EvaluationReport {
    #[doc = "Total equity atomic."] pub total_equity_atomic: u128,
    #[doc = "Peak equity atomic."] pub peak_equity_atomic: u128,
    #[doc = "Drawdown ppm."] pub drawdown_ppm: i64,
    #[doc = "Halted."] pub halted: bool,
    #[doc = "Domain exposure ppm."] pub domain_exposure_ppm: BTreeMap<String, i64>,
    #[doc = "Exposure violations."] pub exposure_violations: Vec<String>,
    #[doc = "Snapshot failures."] pub snapshot_failures: Vec<String>,
    #[doc = "Evaluation ms."] pub evaluation_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Risk Status."] pub struct RiskStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Halted."] pub halted: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Evaluating."] pub evaluating: bool,
    #[doc = "Halted wall ms."] pub halted_wall_ms: Option<u64>,
    #[doc = "Halt drawdown ppm."] pub halt_drawdown_ppm: i64,
    #[doc = "Total equity atomic."] pub total_equity_atomic: u128,
    #[doc = "Peak equity atomic."] pub peak_equity_atomic: u128,
    #[doc = "Snapshot count."] pub snapshot_count: u64,
    #[doc = "Registered ports."] pub registered_ports: usize,
    #[doc = "Equity moments."] pub equity_moments: OnlineMoments,
    #[doc = "Last evaluation wall ms."] pub last_evaluation_wall_ms: Option<u64>,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    ports: HashMap<String, Arc<dyn RiskPort>>,
    domain_equity: HashMap<String, u128>,
    halted: bool,
    halted_wall_ms: Option<u64>,
    halt_drawdown_ppm: i64,
    snapshot_count: u64,
    last_evaluation_wall_ms: Option<u64>,
    last_total_equity_atomic: u128,
    peak_equity_atomic: u128,
    moments: OnlineMoments,
    evaluating: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), RiskError>>,
}

#[doc = "Risk Conductor."] pub struct RiskConductor {
    invariant: Arc<dyn TradeInvariantPort>,
    store: Arc<dyn RiskStateStore>,
    journal: Arc<dyn Journal>,
    policy: RiskPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl RiskConductor {
    #[doc = "New."] pub fn new(invariant: Arc<dyn TradeInvariantPort>, store: Arc<dyn RiskStateStore>,
        journal: Arc<dyn Journal>, policy: RiskPolicy) -> Result<Self, RiskError> {
        let policy = policy.validate()?;
        let restored = store.load(policy.persistence_timeout)?;
        let halted = restored.as_ref().map(|value| value.halted).unwrap_or(false);
        let conductor = Self { invariant, store, journal, policy: policy.clone(),
            state: Mutex::new(State { ports: HashMap::new(), domain_equity: HashMap::new(),
                halted, halted_wall_ms: restored.as_ref().and_then(|value| value.halted_wall_ms),
                halt_drawdown_ppm: restored.as_ref().map(|value| value.halt_drawdown_ppm).unwrap_or(0),
                snapshot_count: restored.as_ref().map(|value| value.snapshot_count).unwrap_or(0),
                last_evaluation_wall_ms: None, last_total_equity_atomic: 0,
                peak_equity_atomic: restored.as_ref().map(|value| value.peak_equity_atomic)
                    .unwrap_or(policy.initial_capital_atomic),
                moments: OnlineMoments::default(), evaluating: false,
                shutting_down: false, flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() };
        conductor.invariant.set_global_halt(halted,
            if halted { "restored_global_halt" } else { "initialized" })?;
        conductor.journal.append(&JournalEvent::Initialized { restored_halt: halted,
            wall_ms: unix_ms(), mono_ms: millis(conductor.started.elapsed()) },
            conductor.policy.journal_timeout)?;
        Ok(conductor)
    }

    #[doc = "Register port."] pub fn register_port(&self, id: impl Into<String>, port: Arc<dyn RiskPort>)
        -> Result<(), RiskError> {
        let id = validated(&id.into(), self.policy.max_identifier_len)?;
        let mut state = self.state.lock().map_err(poison)?;
        if state.shutting_down {
            return Err(RiskError::new(ErrorKind::ShuttingDown,
                "risk conductor is shutting down", false));
        }
        if !state.ports.contains_key(&id) && state.ports.len() >= self.policy.maximum_ports {
            return Err(RiskError::new(ErrorKind::Capacity,
                "risk port capacity exceeded", false));
        }
        state.ports.insert(id, port);
        Ok(())
    }

    #[doc = "Deregister port."] pub fn deregister_port(&self, id: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.ports.remove(id);
            state.domain_equity.remove(id);
        }
    }

    /// Scheduling belongs to the application runtime. Call this at the desired cadence.
    pub fn evaluate_once(&self) -> Result<EvaluationReport, RiskError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.shutting_down {
                return Err(RiskError::new(ErrorKind::ShuttingDown,
                    "risk conductor is shut down", false));
            }
            if state.evaluating {
                return Err(RiskError::new(ErrorKind::Capacity,
                    "risk evaluation already running", true));
            }
            state.evaluating = true;
        }
        let _guard = EvaluationGuard { state: &self.state, cv: &self.state_cv };
        let started = Instant::now();
        let ports: Vec<_> = self.state.lock().map_err(poison)?
            .ports.iter().map(|(id, port)| (id.clone(), port.clone())).collect();
        let mut total = 0u128;
        let mut domain_totals = BTreeMap::<String, u128>::new();
        let mut failures = Vec::new();
        let mut latest_by_port = HashMap::new();
        for (id, port) in &ports {
            match port.snapshot(self.policy.snapshot_timeout) {
                Ok(snapshot) if self.snapshot_is_fresh(snapshot.observed_wall_ms) => {
                    let domain = validated(&snapshot.domain_id, self.policy.max_identifier_len)
                        .unwrap_or_else(|_| id.clone());
                    let equity = snapshot.equity_atomic;
                    total = total.checked_add(equity).ok_or_else(|| RiskError::new(
                        ErrorKind::Snapshot, "aggregate equity overflow", false))?;
                    let value = domain_totals.entry(domain).or_default();
                    *value = value.checked_add(equity).ok_or_else(|| RiskError::new(
                        ErrorKind::Snapshot, "domain equity overflow", false))?;
                    latest_by_port.insert(id.clone(), equity);
                }
                Ok(_) => {
                    // A successful but stale or future-dated snapshot is not equity.
                    failures.push(format!("{id}: stale equity snapshot"));
                    latest_by_port.insert(id.clone(), 0);
                }
                Err(error) => {
                    // Fail-safe: corrupt, timed-out, or missing snapshots contribute zero.
                    failures.push(format!("{}: {}", id, error));
                    latest_by_port.insert(id.clone(), 0);
                }
            }
        }
        let (peak, drawdown, snapshots, already_halted) = {
            let mut state = self.state.lock().map_err(poison)?;
            state.domain_equity = latest_by_port;
            state.snapshot_count = state.snapshot_count.saturating_add(1);
            state.last_evaluation_wall_ms = Some(unix_ms());
            state.last_total_equity_atomic = total;
            state.peak_equity_atomic = state.peak_equity_atomic.max(total);
            state.moments.push(total);
            let drawdown = drawdown_ppm(state.peak_equity_atomic, total);
            (state.peak_equity_atomic, drawdown, state.snapshot_count, state.halted)
        };
        let mut exposures = BTreeMap::new();
        let mut violations = Vec::new();
        if total > 0 {
            for (domain, equity) in domain_totals {
                let ppm = ratio_ppm(equity, total);
                exposures.insert(domain.clone(), ppm);
                if ppm > self.policy.maximum_domain_exposure_ppm {
                    violations.push(domain.clone());
                    self.journal.append(&JournalEvent::ExposureExceeded {
                        domain_id: domain, exposure_ppm: ppm,
                        limit_ppm: self.policy.maximum_domain_exposure_ppm,
                        equity_atomic: equity, total_equity_atomic: total,
                        wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
                        self.policy.journal_timeout)?;
                }
            }
        }
        if !already_halted && !violations.is_empty() {
            self.activate_halt(total, peak, drawdown, &ports, "domain_exposure_limit")?;
        } else if !already_halted && snapshots >= self.policy.minimum_snapshots_before_halt
            && drawdown >= self.policy.global_drawdown_limit_ppm {
            self.activate_halt(total, peak, drawdown, &ports, "global_drawdown_limit")?;
        }
        self.persist()?;
        let report = EvaluationReport { total_equity_atomic: total,
            peak_equity_atomic: peak, drawdown_ppm: drawdown,
            halted: self.state.lock().map_err(poison)?.halted,
            domain_exposure_ppm: exposures, exposure_violations: violations,
            snapshot_failures: failures, evaluation_ms: millis(started.elapsed()) };
        self.journal.append(&JournalEvent::Evaluation {
            total_equity_atomic: total, peak_equity_atomic: peak,
            drawdown_ppm: drawdown, snapshots,
            evaluation_ms: report.evaluation_ms, wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)?;
        Ok(report)
    }

    fn activate_halt(&self, total: u128, peak: u128, drawdown: i64,
        ports: &[(String, Arc<dyn RiskPort>)], reason: &str) -> Result<(), RiskError> {
        {
            let state = self.state.lock().map_err(poison)?;
            if state.halted { return Ok(()); }
        }
        let names = ports.iter().map(|(id, _)| id.clone()).collect();
        // Journal and the invariant succeed before `halted` sticks. A journal
        // error leaves the flag clear so the next evaluation retries the halt
        // instead of treating a partial attempt as already done.
        self.journal.append(&JournalEvent::GlobalHaltActivated {
            total_equity_atomic: total, drawdown_ppm: drawdown,
            limit_ppm: self.policy.global_drawdown_limit_ppm,
            peak_equity_atomic: peak, ports: names,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        self.invariant.set_global_halt(true, reason)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            if !state.halted {
                state.halted = true;
                state.halted_wall_ms = Some(unix_ms());
                state.halt_drawdown_ppm = drawdown;
            }
        }
        for (id, port) in ports {
            if let Err(error) = port.halt(reason) {
                let _ = self.journal.append(&JournalEvent::HaltBroadcastFailed {
                    port_id: id.clone(), detail: error.to_string(),
                    wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
                    self.policy.journal_timeout);
            }
        }
        self.persist()
    }

    fn snapshot_is_fresh(&self, observed_wall_ms: u64) -> bool {
        let now = unix_ms();
        let limit = millis(self.policy.maximum_snapshot_age);
        now.saturating_sub(observed_wall_ms) <= limit
            && observed_wall_ms.saturating_sub(now) <= limit
    }

    #[doc = "Assert trade allowed."] pub fn assert_trade_allowed(&self) -> Result<(), RiskError> {
        let state = self.state.lock().map_err(poison)?;
        if state.halted {
            Err(RiskError::new(ErrorKind::GlobalHalt,
                format!("global halt active at {} PPM drawdown", state.halt_drawdown_ppm),
                false))
        } else { Ok(()) }
    }

    #[doc = "Clear halt."] pub fn clear_halt(&self, reason: &str) -> Result<(), RiskError> {
        let reason = validated(reason, self.policy.max_identifier_len)?;
        let was_halted = {
            let mut state = self.state.lock().map_err(poison)?;
            let was = state.halted;
            state.halted = false;
            state.halt_drawdown_ppm = 0;
            state.halted_wall_ms = None;
            was
        };
        self.invariant.set_global_halt(false, &reason)?;
        if was_halted {
            self.journal.append(&JournalEvent::GlobalHaltCleared {
                reason, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
                self.policy.journal_timeout)?;
        }
        self.persist()
    }

    #[doc = "Status."] pub fn status(&self) -> RiskStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RiskStatus { component: "RiskConductor", version: VERSION,
            healthy: !state.halted && !state.shutting_down,
            halted: state.halted, shutting_down: state.shutting_down,
            evaluating: state.evaluating, halted_wall_ms: state.halted_wall_ms,
            halt_drawdown_ppm: state.halt_drawdown_ppm,
            total_equity_atomic: state.last_total_equity_atomic,
            peak_equity_atomic: state.peak_equity_atomic,
            snapshot_count: state.snapshot_count,
            registered_ports: state.ports.len(),
            equity_moments: state.moments.clone(),
            last_evaluation_wall_ms: state.last_evaluation_wall_ms,
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), RiskError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.evaluating { state = self.state_cv.wait(state).map_err(poison)?; }
        let halted = state.halted;
        let snapshots = state.snapshot_count;
        drop(state);
        let result = self.persist().and_then(|_| self.journal.append(
            &JournalEvent::Flushed { halted, snapshot_count: snapshots,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn persist(&self) -> Result<(), RiskError> {
        let snapshot = {
            let state = self.state.lock().map_err(poison)?;
            StoredRiskState { version: VERSION, halted: state.halted,
                halted_wall_ms: state.halted_wall_ms,
                halt_drawdown_ppm: state.halt_drawdown_ppm,
                peak_equity_atomic: state.peak_equity_atomic,
                initial_capital_atomic: self.policy.initial_capital_atomic,
                snapshot_count: state.snapshot_count, saved_wall_ms: unix_ms() }
        };
        self.store.save_atomic(&snapshot, self.policy.persistence_timeout)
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
fn ratio_ppm(value: u128, total: u128) -> i64 {
    if total == 0 { return 0; }
    i64::try_from(value.saturating_mul(PPM_SCALE as u128) / total).unwrap_or(i64::MAX)
}
fn drawdown_ppm(peak: u128, current: u128) -> i64 {
    if peak == 0 || current >= peak { 0 } else { ratio_ppm(peak - current, peak) }
}
fn validated(value: &str, max: usize) -> Result<String, RiskError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(RiskError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> RiskError {
    RiskError::new(ErrorKind::Poisoned, "risk-conductor lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct OkInvariant { halted: Mutex<bool> }
    impl TradeInvariantPort for OkInvariant {
        fn set_global_halt(&self, halted: bool, _reason: &str) -> Result<(), RiskError> {
            *self.halted.lock().map_err(poison)? = halted;
            Ok(())
        }
    }
    struct MemStore;
    impl RiskStateStore for MemStore {
        fn load(&self, _: Duration) -> Result<Option<StoredRiskState>, RiskError> { Ok(None) }
        fn save_atomic(&self, _: &StoredRiskState, _: Duration) -> Result<(), RiskError> { Ok(()) }
    }
    struct GateJournal { fail_halt: AtomicBool }
    impl Journal for GateJournal {
        fn append(&self, event: &JournalEvent, _: Duration) -> Result<(), RiskError> {
            if self.fail_halt.load(Ordering::SeqCst)
                && matches!(event, JournalEvent::GlobalHaltActivated { .. }) {
                return Err(RiskError::new(ErrorKind::Persistence, "journal down", true));
            }
            Ok(())
        }
    }
    struct FixedPort { equity: u128, observed_wall_ms: u64 }
    impl RiskPort for FixedPort {
        fn snapshot(&self, _: Duration) -> Result<EquitySnapshot, RiskError> {
            Ok(EquitySnapshot { domain_id: "desk".into(), equity_atomic: self.equity,
                observed_wall_ms: self.observed_wall_ms })
        }
        fn halt(&self, _: &str) -> Result<(), RiskError> { Ok(()) }
    }

    fn conductor(journal: Arc<GateJournal>) -> RiskConductor {
        RiskConductor::new(
            Arc::new(OkInvariant { halted: Mutex::new(false) }),
            Arc::new(MemStore),
            journal,
            RiskPolicy::default(),
        ).expect("conductor")
    }

    #[test]
    fn stale_snapshot_contributes_zero() {
        let conductor = conductor(Arc::new(GateJournal { fail_halt: AtomicBool::new(false) }));
        conductor.register_port("a", Arc::new(FixedPort { equity: 5_000, observed_wall_ms: 1 }))
            .expect("register");
        let report = conductor.evaluate_once().expect("eval");
        assert_eq!(report.total_equity_atomic, 0);
        assert!(report.snapshot_failures.iter().any(|item| item.contains("stale")));
        assert!(conductor.assert_trade_allowed().is_ok());
    }

    #[test]
    fn exposure_breach_halts_and_a_failed_journal_does_not_stick() {
        let journal = Arc::new(GateJournal { fail_halt: AtomicBool::new(true) });
        let conductor = conductor(journal.clone());
        let now = unix_ms();
        conductor.register_port("small", Arc::new(FixedPort { equity: 1, observed_wall_ms: now }))
            .expect("small");
        conductor.register_port("large", Arc::new(FixedPort { equity: 1_000_000, observed_wall_ms: now }))
            .expect("large");
        assert!(conductor.evaluate_once().is_err());
        assert!(conductor.assert_trade_allowed().is_ok(), "halt flag must stay clear");
        journal.fail_halt.store(false, Ordering::SeqCst);
        let report = conductor.evaluate_once().expect("retry");
        assert!(report.halted);
        assert!(!report.exposure_violations.is_empty());
        assert!(conductor.assert_trade_allowed().is_err());
    }
}
