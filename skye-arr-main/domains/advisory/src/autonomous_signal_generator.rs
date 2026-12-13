//! Chain- and venue-neutral autonomous signal generator.
//!
//! Converts filtered pipeline candidates into journaled execution intents. The
//! generator owns policy, deduplication, cooldowns, capital limits, and serialized
//! execution. Discovery, enrichment, filtering, sizing, gating, execution, portfolio
//! accounting, and persistence are injected ports.
//!
//! This rewrite intentionally separates signal generation from venue-specific swap
//! construction. It never embeds asset addresses, RPC error strings, decimal scales,
//! or protocol names.
//!
//! Posture: Produces a signal and an execution intent type. It does not seal AuthorizedPlan. skye does not call it. An intent here is not live capital.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Signal Policy."] pub struct SignalPolicy {
    #[doc = "Signal cooldown."] pub signal_cooldown: Duration,
    #[doc = "Post trade cooldown."] pub post_trade_cooldown: Duration,
    #[doc = "Attempt cooldown."] pub attempt_cooldown: Duration,
    #[doc = "Recently sold cooldown."] pub recently_sold_cooldown: Duration,
    #[doc = "Unprofitable cooldown."] pub unprofitable_cooldown: Duration,
    #[doc = "Execution lock timeout."] pub execution_lock_timeout: Duration,
    #[doc = "Minimum confidence ppm."] pub minimum_confidence_ppm: i64,
    #[doc = "Minimum convergence ppm."] pub minimum_convergence_ppm: i64,
    #[doc = "Minimum capital reserve atomic."] pub minimum_capital_reserve_atomic: u128,
    #[doc = "Maximum daily sold ppm."] pub maximum_daily_sold_ppm: i64,
    #[doc = "Maximum position ppm."] pub maximum_position_ppm: i64,
    #[doc = "Guard capacity."] pub guard_capacity: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for SignalPolicy {
    fn default() -> Self {
        Self {
            signal_cooldown: Duration::from_secs(10),
            post_trade_cooldown: Duration::from_secs(10 * 60),
            attempt_cooldown: Duration::from_secs(5 * 60),
            recently_sold_cooldown: Duration::from_secs(30 * 60),
            unprofitable_cooldown: Duration::from_secs(24 * 60 * 60),
            execution_lock_timeout: Duration::from_secs(30),
            minimum_confidence_ppm: 500_000,
            minimum_convergence_ppm: 300_000,
            minimum_capital_reserve_atomic: 100_000,
            maximum_daily_sold_ppm: 500_000,
            maximum_position_ppm: 100_000,
            guard_capacity: 4_096,
            journal_timeout: Duration::from_secs(2),
            persistence_timeout: Duration::from_secs(5),
            emergency_capacity: 512,
            max_identifier_len: 256,
        }
    }
}
impl SignalPolicy {
    fn validate(mut self) -> Result<Self, SignalError> {
        let rates = [self.minimum_confidence_ppm, self.minimum_convergence_ppm,
            self.maximum_daily_sold_ppm, self.maximum_position_ppm];
        if self.signal_cooldown.is_zero() || self.post_trade_cooldown.is_zero()
            || self.attempt_cooldown.is_zero() || self.recently_sold_cooldown.is_zero()
            || self.unprofitable_cooldown.is_zero() || self.execution_lock_timeout.is_zero()
            || rates.iter().any(|value| !(0..=PPM_SCALE).contains(value))
            || self.maximum_position_ppm == 0 || self.journal_timeout.is_zero()
            || self.persistence_timeout.is_zero()
        {
            return Err(SignalError::invalid("invalid autonomous-signal policy"));
        }
        self.guard_capacity = self.guard_capacity.clamp(1, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Policy Rejected."] PolicyRejected, #[doc = "Conflict."] Conflict, #[doc = "Capacity."] Capacity, #[doc = "Arithmetic."] Arithmetic,
    #[doc = "Dependency."] Dependency, #[doc = "Persistence."] Persistence, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Signal Error."] pub struct SignalError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl SignalError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for SignalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for SignalError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Side."] pub enum Side { #[doc = "Buy."] Buy, #[doc = "Sell."] Sell }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Regime."] pub enum Regime { #[doc = "Favorable."] Favorable, #[doc = "Neutral."] Neutral, #[doc = "Unfavorable."] Unfavorable, #[doc = "Unknown."] Unknown }
#[derive(Clone, Debug)]
#[doc = "Candidate."] pub struct Candidate {
    #[doc = "Candidate id."] pub candidate_id: String,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Side."] pub side: Side,
    #[doc = "Confidence ppm."] pub confidence_ppm: i64,
    #[doc = "Convergence ppm."] pub convergence_ppm: i64,
    #[doc = "Observed wall ms."] pub observed_wall_ms: u64,
    #[doc = "Source."] pub source: String,
}
#[derive(Clone, Debug, Default)]
#[doc = "Enrichment."] pub struct Enrichment {
    #[doc = "Quality ppm."] pub quality_ppm: Option<i64>,
    #[doc = "Liquidity atomic."] pub liquidity_atomic: Option<u128>,
    #[doc = "Volume atomic."] pub volume_atomic: Option<u128>,
    #[doc = "Buy count."] pub buy_count: Option<u64>,
    #[doc = "Sell count."] pub sell_count: Option<u64>,
}
#[derive(Clone, Debug)]
#[doc = "Filter Result."] pub struct FilterResult {
    #[doc = "Passed."] pub passed: bool,
    #[doc = "Score ppm."] pub score_ppm: i64,
    #[doc = "Reasons."] pub reasons: Vec<String>,
}
#[derive(Clone, Debug)]
#[doc = "Gate Decision."] pub struct GateDecision {
    #[doc = "Approved."] pub approved: bool,
    #[doc = "Reason."] pub reason: String,
    #[doc = "Maximum position atomic."] pub maximum_position_atomic: Option<u128>,
}
#[derive(Clone, Debug)]
#[doc = "Capital Snapshot."] pub struct CapitalSnapshot {
    #[doc = "Available atomic."] pub available_atomic: u128,
    #[doc = "Starting day atomic."] pub starting_day_atomic: u128,
    #[doc = "In use atomic."] pub in_use_atomic: u128,
}
#[derive(Clone, Debug)]
#[doc = "Execution Intent."] pub struct ExecutionIntent {
    #[doc = "Operation id."] pub operation_id: String,
    #[doc = "Candidate id."] pub candidate_id: String,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Side."] pub side: Side,
    #[doc = "Amount atomic."] pub amount_atomic: u128,
    #[doc = "Confidence ppm."] pub confidence_ppm: i64,
    #[doc = "Source."] pub source: String,
}
#[derive(Clone, Debug)]
#[doc = "Execution Receipt."] pub struct ExecutionReceipt {
    #[doc = "Transaction id."] pub transaction_id: String,
    #[doc = "Input atomic."] pub input_atomic: u128,
    #[doc = "Output atomic."] pub output_atomic: u128,
    #[doc = "Fee atomic."] pub fee_atomic: u128,
    #[doc = "Confirmed."] pub confirmed: bool,
}

#[doc = "Contract for candidate source."] pub trait CandidateSource: Send + Sync + 'static {
    #[doc = "Next candidates."] fn next_candidates(&self, limit: usize) -> Result<Vec<Candidate>, SignalError>;
}
#[doc = "Contract for candidate enricher."] pub trait CandidateEnricher: Send + Sync + 'static {
    #[doc = "Enrich."] fn enrich(&self, candidate: &Candidate) -> Result<Enrichment, SignalError>;
}
#[doc = "Contract for candidate filter."] pub trait CandidateFilter: Send + Sync + 'static {
    #[doc = "Evaluate."] fn evaluate(&self, candidate: &Candidate, enrichment: &Enrichment)
        -> Result<FilterResult, SignalError>;
}
#[doc = "Contract for execution gate."] pub trait ExecutionGate: Send + Sync + 'static {
    #[doc = "Evaluate."] fn evaluate(&self, candidate: &Candidate, enrichment: &Enrichment,
        filter: &FilterResult, regime: Regime, capital: &CapitalSnapshot)
        -> Result<GateDecision, SignalError>;
}
#[doc = "Contract for regime source."] pub trait RegimeSource: Send + Sync + 'static {
    #[doc = "Regime."] fn regime(&self) -> Result<Regime, SignalError>;
}
#[doc = "Contract for capital source."] pub trait CapitalSource: Send + Sync + 'static {
    #[doc = "Snapshot."] fn snapshot(&self) -> Result<CapitalSnapshot, SignalError>;
    #[doc = "Apply execution."] fn apply_execution(&self, intent: &ExecutionIntent, receipt: &ExecutionReceipt)
        -> Result<(), SignalError>;
}
#[doc = "Contract for position sizer."] pub trait PositionSizer: Send + Sync + 'static {
    #[doc = "Size."] fn size(&self, candidate: &Candidate, enrichment: &Enrichment,
        filter: &FilterResult, gate: &GateDecision, capital: &CapitalSnapshot,
        policy_limit_atomic: u128) -> Result<u128, SignalError>;
}
#[doc = "Contract for trade executor."] pub trait TradeExecutor: Send + Sync + 'static {
    #[doc = "Execute."] fn execute(&self, intent: &ExecutionIntent) -> Result<ExecutionReceipt, SignalError>;
}
#[doc = "Contract for position sink."] pub trait PositionSink: Send + Sync + 'static {
    #[doc = "Opened."] fn opened(&self, intent: &ExecutionIntent, receipt: &ExecutionReceipt)
        -> Result<(), SignalError>;
}

#[derive(Clone, Debug)]
#[doc = "Guard Entry."] pub struct GuardEntry { #[doc = "Asset id."] pub asset_id: String, #[doc = "Remaining ms."] pub remaining_ms: u64 }
#[derive(Clone, Debug)]
#[doc = "Stored Signal State."] pub struct StoredSignalState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Recently sold."] pub recently_sold: Vec<GuardEntry>,
    #[doc = "Attempted."] pub attempted: Vec<GuardEntry>,
    #[doc = "Unprofitable."] pub unprofitable: Vec<GuardEntry>,
    #[doc = "Daily sold atomic."] pub daily_sold_atomic: u128,
    #[doc = "Day key."] pub day_key: String,
    #[doc = "Saved wall ms."] pub saved_wall_ms: u64,
}
#[doc = "Contract for signal state store."] pub trait SignalStateStore: Send + Sync + 'static {
    #[doc = "Load."] fn load(&self, timeout: Duration) -> Result<Option<StoredSignalState>, SignalError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredSignalState, timeout: Duration)
        -> Result<(), SignalError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Decision."] Decision { #[doc = "Candidate id."] candidate_id: String, #[doc = "Asset id."] asset_id: String, #[doc = "Approved."] approved: bool,
        #[doc = "Reason."] reason: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Intent Recorded."] IntentRecorded { #[doc = "Intent Recorded."] intent: ExecutionIntent, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Execution Completed."] ExecutionCompleted { #[doc = "Intent."] intent: ExecutionIntent, #[doc = "Receipt."] receipt: ExecutionReceipt,
        #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Execution Failed."] ExecutionFailed { #[doc = "Operation id."] operation_id: String, #[doc = "Asset id."] asset_id: String, #[doc = "Error kind."] error_kind: ErrorKind,
        #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: SignalStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), SignalError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), SignalError>;
}

#[derive(Clone, Debug, Default)]
#[doc = "Signal Stats."] pub struct SignalStats {
    #[doc = "Candidates seen."] pub candidates_seen: u64,
    #[doc = "Signals generated."] pub signals_generated: u64,
    #[doc = "Executions succeeded."] pub executions_succeeded: u64,
    #[doc = "Executions failed."] pub executions_failed: u64,
    #[doc = "Rejected."] pub rejected: u64,
    #[doc = "Duplicate or cooldown."] pub duplicate_or_cooldown: u64,
}
#[derive(Clone, Debug)]
#[doc = "Process Outcome."] pub enum ProcessOutcome {
    #[doc = "Executed."] Executed(ExecutionReceipt),
    #[doc = "Rejected."] Rejected(String),
    #[doc = "Cooldown."] Cooldown,
}
#[derive(Clone, Debug)]
#[doc = "Signal Generator Status."] pub struct SignalGeneratorStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Executing."] pub executing: bool,
    #[doc = "Guard entries."] pub guard_entries: usize,
    #[doc = "Daily sold atomic."] pub daily_sold_atomic: u128,
    #[doc = "Stats."] pub stats: SignalStats,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct ExpiringSet {
    values: HashMap<String, Instant>,
    order: VecDeque<String>,
    capacity: usize,
}
impl ExpiringSet {
    fn new(capacity: usize) -> Self {
        Self { values: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity), capacity }
    }
    fn contains(&mut self, key: &str) -> bool {
        self.prune();
        self.values.get(key).map(|expiry| *expiry > Instant::now()).unwrap_or(false)
    }
    fn insert(&mut self, key: String, ttl: Duration) {
        self.prune();
        if !self.values.contains_key(&key) { self.order.push_back(key.clone()); }
        self.values.insert(key, Instant::now() + ttl);
        while self.values.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() { self.values.remove(&oldest); }
        }
    }
    fn remove(&mut self, key: &str) { self.values.remove(key); }
    fn prune(&mut self) {
        let now = Instant::now();
        self.values.retain(|_, expiry| *expiry > now);
        self.order.retain(|key| self.values.contains_key(key));
    }
    fn snapshot(&mut self) -> Vec<GuardEntry> {
        self.prune();
        let now = Instant::now();
        self.values.iter().map(|(asset, expiry)| GuardEntry {
            asset_id: asset.clone(),
            remaining_ms: millis(expiry.saturating_duration_since(now)),
        }).collect()
    }
    fn restore(&mut self, entries: Vec<GuardEntry>, max_identifier_len: usize)
        -> Result<(), SignalError> {
        for entry in entries.into_iter().take(self.capacity) {
            let asset = validated(&entry.asset_id, max_identifier_len)?;
            if entry.remaining_ms > 0 {
                self.insert(asset, Duration::from_millis(entry.remaining_ms));
            }
        }
        Ok(())
    }
    fn len(&mut self) -> usize { self.prune(); self.values.len() }
}

struct State {
    signal_cooldown: ExpiringSet,
    post_trade: ExpiringSet,
    attempted: ExpiringSet,
    recently_sold: ExpiringSet,
    unprofitable: ExpiringSet,
    execution_locks: ExpiringSet,
    daily_sold_atomic: u128,
    reserved_atomic: u128,
    day_key: String,
    stats: SignalStats,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    executing: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), SignalError>>,
}

#[doc = "Autonomous Signal Generator."] pub struct AutonomousSignalGenerator {
    candidates: Arc<dyn CandidateSource>,
    enricher: Arc<dyn CandidateEnricher>,
    filter: Arc<dyn CandidateFilter>,
    gate: Arc<dyn ExecutionGate>,
    regime: Arc<dyn RegimeSource>,
    capital: Arc<dyn CapitalSource>,
    sizer: Arc<dyn PositionSizer>,
    executor: Arc<dyn TradeExecutor>,
    positions: Arc<dyn PositionSink>,
    store: Arc<dyn SignalStateStore>,
    journal: Arc<dyn Journal>,
    policy: SignalPolicy,
    state: Mutex<State>,
    execution_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl AutonomousSignalGenerator {
    #[allow(clippy::too_many_arguments)]
    #[doc = "New."] pub fn new(candidates: Arc<dyn CandidateSource>, enricher: Arc<dyn CandidateEnricher>,
        filter: Arc<dyn CandidateFilter>, gate: Arc<dyn ExecutionGate>,
        regime: Arc<dyn RegimeSource>, capital: Arc<dyn CapitalSource>,
        sizer: Arc<dyn PositionSizer>, executor: Arc<dyn TradeExecutor>,
        positions: Arc<dyn PositionSink>, store: Arc<dyn SignalStateStore>,
        journal: Arc<dyn Journal>, policy: SignalPolicy)
        -> Result<Self, SignalError> {
        let policy = policy.validate()?;
        let capacity = policy.guard_capacity;
        let mut state = State {
            signal_cooldown: ExpiringSet::new(capacity),
            post_trade: ExpiringSet::new(capacity),
            attempted: ExpiringSet::new(capacity),
            recently_sold: ExpiringSet::new(capacity),
            unprofitable: ExpiringSet::new(capacity),
            execution_locks: ExpiringSet::new(capacity),
            daily_sold_atomic: 0,
            reserved_atomic: 0,
            day_key: utc_day_key(),
            stats: SignalStats::default(), emergency: VecDeque::new(),
            healthy: true, shutting_down: false, executing: false,
            flush_in_progress: false, flush_result: None,
        };
        if let Some(saved) = store.load(policy.persistence_timeout)? {
            if saved.day_key == utc_day_key() {
                state.daily_sold_atomic = saved.daily_sold_atomic;
                state.day_key = saved.day_key;
            }
            state.recently_sold.restore(saved.recently_sold, policy.max_identifier_len)?;
            state.attempted.restore(saved.attempted, policy.max_identifier_len)?;
            state.unprofitable.restore(saved.unprofitable, policy.max_identifier_len)?;
        }
        let engine = Self { candidates, enricher, filter, gate, regime, capital,
            sizer, executor, positions, store, journal, policy,
            state: Mutex::new(state), execution_cv: Condvar::new(),
            flush_cv: Condvar::new(), started: Instant::now() };
        engine.journal_or_buffer(JournalEvent::Initialized {
            wall_ms: unix_ms(), mono_ms: millis(engine.started.elapsed()) })?;
        Ok(engine)
    }

    #[doc = "Poll once."] pub fn poll_once(&self, limit: usize) -> Result<Vec<ProcessOutcome>, SignalError> {
        self.ensure_running()?;
        let candidates = self.candidates.next_candidates(limit.clamp(1, 10_000))?;
        candidates.into_iter().map(|candidate| self.process(candidate)).collect()
    }

    #[doc = "Process."] pub fn process(&self, candidate: Candidate) -> Result<ProcessOutcome, SignalError> {
        self.ensure_running()?;
        validate_candidate(&candidate, &self.policy)?;
        self.roll_day();
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.candidates_seen = state.stats.candidates_seen.saturating_add(1);
            let blocked = state.signal_cooldown.contains(&candidate.asset_id)
                || state.post_trade.contains(&candidate.asset_id)
                || state.attempted.contains(&candidate.asset_id)
                || state.recently_sold.contains(&candidate.asset_id)
                || state.unprofitable.contains(&candidate.asset_id)
                || state.execution_locks.contains(&candidate.asset_id);
            if blocked {
                state.stats.duplicate_or_cooldown = state.stats.duplicate_or_cooldown.saturating_add(1);
                return Ok(ProcessOutcome::Cooldown);
            }
            state.execution_locks.insert(candidate.asset_id.clone(),
                self.policy.execution_lock_timeout);
            state.signal_cooldown.insert(candidate.asset_id.clone(),
                self.policy.signal_cooldown);
        }
        let result = self.process_locked(&candidate);
        if result.is_err() {
            if let Ok(mut state) = self.state.lock() {
                state.execution_locks.remove(&candidate.asset_id);
            }
        }
        result
    }

    fn process_locked(&self, candidate: &Candidate) -> Result<ProcessOutcome, SignalError> {
        if candidate.confidence_ppm < self.policy.minimum_confidence_ppm {
            return self.reject(candidate, "confidence_below_threshold");
        }
        if candidate.convergence_ppm < self.policy.minimum_convergence_ppm {
            return self.reject(candidate, "convergence_below_threshold");
        }
        let enrichment = self.enricher.enrich(candidate)?;
        let filter = self.filter.evaluate(candidate, &enrichment)?;
        if !filter.passed { return self.reject(candidate, "candidate_filter_rejected"); }
        let regime = self.regime.regime()?;
        let capital = self.capital.snapshot()?;
        let available = capital.available_atomic.saturating_sub(capital.in_use_atomic);
        if available <= self.policy.minimum_capital_reserve_atomic {
            return self.reject(candidate, "capital_reserve_guard");
        }
        let daily_limit = apply_ppm(capital.starting_day_atomic,
            self.policy.maximum_daily_sold_ppm)?;
        {
            let state = self.state.lock().map_err(poison)?;
            if state.daily_sold_atomic.saturating_add(state.reserved_atomic) >= daily_limit {
                drop(state);
                return self.reject(candidate, "daily_sold_limit");
            }
        }
        let gate = self.gate.evaluate(candidate, &enrichment, &filter, regime, &capital)?;
        if !gate.approved { return self.reject(candidate, &gate.reason); }
        let policy_limit = apply_ppm(available,
            self.policy.maximum_position_ppm)?
            .min(gate.maximum_position_atomic.unwrap_or(u128::MAX))
            .min(daily_limit.saturating_sub({
                let state = self.state.lock().map_err(poison)?;
                state.daily_sold_atomic.saturating_add(state.reserved_atomic)
            }));
        let amount = self.sizer.size(candidate, &enrichment, &filter,
            &gate, &capital, policy_limit)?.min(policy_limit);
        if amount == 0 { return self.reject(candidate, "position_size_zero"); }
        let intent = ExecutionIntent {
            operation_id: format!("{}-{}", candidate.candidate_id, unix_ms()),
            candidate_id: candidate.candidate_id.clone(),
            asset_id: candidate.asset_id.clone(), side: candidate.side,
            amount_atomic: amount, confidence_ppm: candidate.confidence_ppm,
            source: candidate.source.clone(),
        };
        self.journal_or_buffer(JournalEvent::Decision {
            candidate_id: candidate.candidate_id.clone(), asset_id: candidate.asset_id.clone(),
            approved: true, reason: "approved".into(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })?;
        self.journal_or_buffer(JournalEvent::IntentRecorded { intent: intent.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        self.execute_serialized(intent, daily_limit)
    }

    fn execute_serialized(&self, intent: ExecutionIntent, daily_limit: u128)
        -> Result<ProcessOutcome, SignalError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.executing && !state.shutting_down {
                state = self.execution_cv.wait(state).map_err(poison)?;
            }
            if state.shutting_down {
                return Err(SignalError::new(ErrorKind::ShuttingDown,
                    "signal generator is shutting down", false));
            }
            let used = state.daily_sold_atomic.saturating_add(state.reserved_atomic);
            if intent.amount_atomic == 0 || intent.amount_atomic > daily_limit.saturating_sub(used) {
                return Err(SignalError::new(ErrorKind::Capacity,
                    "daily sold limit", false));
            }
            state.reserved_atomic = state.reserved_atomic.checked_add(intent.amount_atomic)
                .ok_or_else(|| SignalError::new(ErrorKind::Arithmetic,
                    "reserved amount overflow", false))?;
            state.executing = true;
            state.attempted.insert(intent.asset_id.clone(), self.policy.attempt_cooldown);
        }
        let started = Instant::now();
        let receipt = self.executor.execute(&intent);
        let mut state = self.state.lock().map_err(poison)?;
        state.executing = false;
        state.reserved_atomic = state.reserved_atomic.saturating_sub(intent.amount_atomic);
        state.execution_locks.remove(&intent.asset_id);
        self.execution_cv.notify_all();
        match receipt {
            Ok(receipt) => {
                state.stats.signals_generated = state.stats.signals_generated.saturating_add(1);
                state.stats.executions_succeeded = state.stats.executions_succeeded.saturating_add(1);
                state.daily_sold_atomic = state.daily_sold_atomic.checked_add(intent.amount_atomic)
                    .ok_or_else(|| SignalError::new(ErrorKind::Arithmetic,
                        "daily sold amount overflow", false))?;
                state.post_trade.insert(intent.asset_id.clone(), self.policy.post_trade_cooldown);
                drop(state);
                self.capital.apply_execution(&intent, &receipt)?;
                self.positions.opened(&intent, &receipt)?;
                self.journal_or_buffer(JournalEvent::ExecutionCompleted {
                    intent: intent.clone(), receipt: receipt.clone(),
                    latency_ms: millis(started.elapsed()), wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()) })?;
                self.persist()?;
                Ok(ProcessOutcome::Executed(receipt))
            }
            Err(error) => {
                state.stats.executions_failed = state.stats.executions_failed.saturating_add(1);
                drop(state);
                self.journal_or_buffer(JournalEvent::ExecutionFailed {
                    operation_id: intent.operation_id, asset_id: intent.asset_id,
                    error_kind: error.kind, latency_ms: millis(started.elapsed()),
                    wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
                self.persist()?;
                Err(error)
            }
        }
    }

    fn reject(&self, candidate: &Candidate, reason: &str)
        -> Result<ProcessOutcome, SignalError> {
        let reason = validated(reason, self.policy.max_identifier_len)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.rejected = state.stats.rejected.saturating_add(1);
            state.execution_locks.remove(&candidate.asset_id);
        }
        self.journal_or_buffer(JournalEvent::Decision {
            candidate_id: candidate.candidate_id.clone(), asset_id: candidate.asset_id.clone(),
            approved: false, reason: reason.clone(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })?;
        Ok(ProcessOutcome::Rejected(reason))
    }

    #[doc = "Mark recently sold."] pub fn mark_recently_sold(&self, asset_id: &str) -> Result<(), SignalError> {
        self.ensure_running()?;
        let asset = validated(asset_id, self.policy.max_identifier_len)?;
        self.state.lock().map_err(poison)?.recently_sold
            .insert(asset, self.policy.recently_sold_cooldown);
        self.persist()
    }
    #[doc = "Blacklist unprofitable."] pub fn blacklist_unprofitable(&self, asset_id: &str) -> Result<(), SignalError> {
        self.ensure_running()?;
        let asset = validated(asset_id, self.policy.max_identifier_len)?;
        self.state.lock().map_err(poison)?.unprofitable
            .insert(asset, self.policy.unprofitable_cooldown);
        self.persist()
    }
    #[doc = "Status."] pub fn status(&self) -> SignalGeneratorStatus {
        let mut state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        let guards = state.signal_cooldown.len() + state.post_trade.len()
            + state.attempted.len() + state.recently_sold.len()
            + state.unprofitable.len() + state.execution_locks.len();
        SignalGeneratorStatus { component: "AutonomousSignalGenerator", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, executing: state.executing,
            guard_entries: guards, daily_sold_atomic: state.daily_sold_atomic,
            stats: state.stats.clone(), emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), SignalError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.executing { state = self.execution_cv.wait(state).map_err(poison)?; }
        drop(state);
        let result = self.persist().and_then(|_| self.persist_emergency()).and_then(|_| {
            self.journal.log(&JournalEvent::Flushed { stats: self.status().stats,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
                self.policy.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn roll_day(&self) {
        if let Ok(mut state) = self.state.lock() {
            let today = utc_day_key();
            if state.day_key != today { state.day_key = today; state.daily_sold_atomic = 0; }
        }
    }
    fn persist(&self) -> Result<(), SignalError> {
        let snapshot = {
            let mut state = self.state.lock().map_err(poison)?;
            StoredSignalState { version: VERSION,
                recently_sold: state.recently_sold.snapshot(),
                attempted: state.attempted.snapshot(),
                unprofitable: state.unprofitable.snapshot(),
                daily_sold_atomic: state.daily_sold_atomic,
                day_key: state.day_key.clone(), saved_wall_ms: unix_ms() }
        };
        self.store.save_atomic(&snapshot, self.policy.persistence_timeout)
    }
    fn persist_emergency(&self) -> Result<(), SignalError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.policy.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }
    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), SignalError> {
        match self.journal.log(&event, self.policy.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.policy.emergency_capacity {
                    state.healthy = false;
                    return Err(SignalError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), SignalError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(SignalError::new(ErrorKind::ShuttingDown,
                "autonomous signal generator is shut down", false))
        } else { Ok(()) }
    }
}

fn validate_candidate(candidate: &Candidate, policy: &SignalPolicy) -> Result<(), SignalError> {
    validated(&candidate.candidate_id, policy.max_identifier_len)?;
    validated(&candidate.asset_id, policy.max_identifier_len)?;
    validated(&candidate.source, policy.max_identifier_len)?;
    if !(0..=PPM_SCALE).contains(&candidate.confidence_ppm)
        || !(0..=PPM_SCALE).contains(&candidate.convergence_ppm)
        || candidate.observed_wall_ms == 0
        || candidate.observed_wall_ms > unix_ms().saturating_add(5 * 60 * 1_000)
    {
        return Err(SignalError::invalid("candidate values or timestamp are invalid"));
    }
    Ok(())
}
fn apply_ppm(value: u128, ppm: i64) -> Result<u128, SignalError> {
    let ppm = u128::try_from(ppm).map_err(|_| SignalError::invalid("negative rate"))?;
    value.checked_mul(ppm).map(|scaled| scaled / PPM_SCALE as u128)
        .ok_or_else(|| SignalError::new(ErrorKind::Arithmetic,
            "scaled amount overflow", false))
}
fn validated(value: &str, max: usize) -> Result<String, SignalError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(SignalError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn utc_day_key() -> String {
    // Day number is sufficient as a stable UTC rollover key and avoids a date library.
    (unix_ms() / 86_400_000).to_string()
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> SignalError {
    SignalError::new(ErrorKind::Poisoned, "autonomous-signal-generator lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Noop;
    impl CandidateSource for Noop {
        fn next_candidates(&self, _limit: usize) -> Result<Vec<Candidate>, SignalError> { Ok(Vec::new()) }
    }
    impl CandidateEnricher for Noop {
        fn enrich(&self, _candidate: &Candidate) -> Result<Enrichment, SignalError> { Ok(Enrichment::default()) }
    }
    impl CandidateFilter for Noop {
        fn evaluate(&self, _candidate: &Candidate, _enrichment: &Enrichment) -> Result<FilterResult, SignalError> {
            Ok(FilterResult { passed: true, score_ppm: 1, reasons: Vec::new() })
        }
    }
    impl ExecutionGate for Noop {
        fn evaluate(&self, _candidate: &Candidate, _enrichment: &Enrichment, _filter: &FilterResult,
            _regime: Regime, _capital: &CapitalSnapshot) -> Result<GateDecision, SignalError> {
            Ok(GateDecision { approved: true, reason: "ok".into(), maximum_position_atomic: None })
        }
    }
    impl RegimeSource for Noop {
        fn regime(&self) -> Result<Regime, SignalError> { Ok(Regime::Neutral) }
    }
    impl CapitalSource for Noop {
        fn snapshot(&self) -> Result<CapitalSnapshot, SignalError> {
            Ok(CapitalSnapshot { available_atomic: 1, in_use_atomic: 0, starting_day_atomic: 1 })
        }
        fn apply_execution(&self, _intent: &ExecutionIntent, _receipt: &ExecutionReceipt) -> Result<(), SignalError> { Ok(()) }
    }
    impl PositionSizer for Noop {
        fn size(&self, _candidate: &Candidate, _enrichment: &Enrichment, _filter: &FilterResult,
            _gate: &GateDecision, _capital: &CapitalSnapshot, _policy_limit_atomic: u128) -> Result<u128, SignalError> {
            Ok(1)
        }
    }
    struct Exec(AtomicUsize);
    impl TradeExecutor for Exec {
        fn execute(&self, _intent: &ExecutionIntent) -> Result<ExecutionReceipt, SignalError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(SignalError::new(ErrorKind::Dependency, "must not execute", false))
        }
    }
    impl PositionSink for Noop {
        fn opened(&self, _intent: &ExecutionIntent, _receipt: &ExecutionReceipt) -> Result<(), SignalError> { Ok(()) }
    }
    impl SignalStateStore for Noop {
        fn load(&self, _timeout: Duration) -> Result<Option<StoredSignalState>, SignalError> { Ok(None) }
        fn save_atomic(&self, _state: &StoredSignalState, _timeout: Duration) -> Result<(), SignalError> { Ok(()) }
    }
    impl Journal for Noop {
        fn log(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), SignalError> { Ok(()) }
        fn persist_emergency_atomic(&self, _events: &[JournalEvent], _timeout: Duration) -> Result<(), SignalError> { Ok(()) }
    }

    #[test]
    fn low_confidence_does_not_execute() {
        let exec = Arc::new(Exec(AtomicUsize::new(0)));
        let engine = match AutonomousSignalGenerator::new(
            Arc::new(Noop), Arc::new(Noop), Arc::new(Noop), Arc::new(Noop), Arc::new(Noop),
            Arc::new(Noop), Arc::new(Noop), Arc::clone(&exec) as Arc<dyn TradeExecutor>, Arc::new(Noop), Arc::new(Noop),
            Arc::new(Noop), SignalPolicy::default(),
        ) {
            Ok(engine) => engine,
            Err(_) => unreachable!("signal generator must construct"),
        };
        let outcome = match engine.process(Candidate {
            candidate_id: "c1".into(), asset_id: "asset".into(), side: Side::Buy,
            confidence_ppm: 0, convergence_ppm: 1_000_000, observed_wall_ms: 1, source: "test".into(),
        }) {
            Ok(outcome) => outcome,
            Err(_) => unreachable!("low confidence is a rejection"),
        };
        assert!(matches!(outcome, ProcessOutcome::Rejected(_)));
        assert_eq!(exec.0.load(Ordering::SeqCst), 0);
    }
}
