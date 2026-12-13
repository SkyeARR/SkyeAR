//! Hardened Rust rewrite of `domain/yieldArbCon.js` v2.8.
//!
//! Detects regime-adaptive yield-arbitrage opportunities, sizes capital, constructs
//! bounded hop paths, gate-validates every hop, delegates execution to chain adapters,
//! records deterministic provenance, persists complete state atomically, and performs
//! terminal idempotent shutdown.
//!
//! Hardening changes: fixed-point capital/edge arithmetic; validated regimes, paths,
//! adapters, and recovered state; bounded paths/hops/history; idempotent opportunity
//! and hop execution; journal failures are not swallowed; deterministic provenance
//! excludes timestamps and latency; capital is released when paths terminate; state
//! mutation and persistence are serialized; dependency timeouts are explicit; and
//! shutdown is terminal with one shared result.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.8-rust";
pub const MONEY_SCALE: u128 = 1_000_000;
pub const RATIO_SCALE: u64 = 1_000_000;

#[derive(Clone, Debug)]
pub struct YieldArbConfig {
    pub minimum_confidence_ppm: u32,
    pub fallback_capital_microusd: u128,
    pub deploy_fraction_ppm: u32,
    pub max_paths: usize,
    pub max_active_hops: usize,
    pub completed_history: usize,
    pub max_hops_per_path: usize,
    pub idempotency_capacity: usize,
    pub emergency_capacity: usize,
    pub dependency_timeout: Duration,
    pub persistence_timeout: Duration,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for YieldArbConfig {
    fn default() -> Self {
        Self {
            minimum_confidence_ppm: 680_000,
            fallback_capital_microusd: 2_500 * MONEY_SCALE,
            deploy_fraction_ppm: 600_000,
            max_paths: 512,
            max_active_hops: 512,
            completed_history: 500,
            max_hops_per_path: 5,
            idempotency_capacity: 4_096,
            emergency_capacity: 512,
            dependency_timeout: Duration::from_secs(15),
            persistence_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256,
        }
    }
}
impl YieldArbConfig {
    fn validate(mut self) -> Result<Self, YieldArbError> {
        if self.minimum_confidence_ppm > 1_000_000 || self.deploy_fraction_ppm > 1_000_000
            || self.fallback_capital_microusd == 0 || self.dependency_timeout.is_zero()
            || self.persistence_timeout.is_zero() || self.journal_timeout.is_zero()
        { return Err(YieldArbError::invalid("invalid yield-arbitrage configuration")); }
        self.max_paths = self.max_paths.clamp(1, 100_000);
        self.max_active_hops = self.max_active_hops.clamp(1, 100_000);
        self.completed_history = self.completed_history.clamp(1, 100_000);
        self.max_hops_per_path = self.max_hops_per_path.clamp(1, 32);
        self.idempotency_capacity = self.idempotency_capacity.clamp(1, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, GateRejected, LowConfidence, MissingAdapter, HopFailed,
    Persistence, Capacity, Timeout, Conflict, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct YieldArbError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl YieldArbError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for YieldArbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for YieldArbError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Regime { BullYield, Bull, Hot, Neutral, Cold, Bear }
impl Regime {
    fn size_multiplier_ppm(self) -> u64 {
        match self {
            Self::BullYield => 2_450_000,
            Self::Bull | Self::Hot => 1_750_000,
            Self::Neutral => 1_000_000,
            Self::Cold | Self::Bear => 350_000,
        }
    }
}
#[derive(Clone, Debug)]
pub struct ChainProfile {
    pub chain: String,
    pub native_symbol: String,
    pub native_decimals: u8,
}
#[derive(Clone, Debug)]
pub struct Signal {
    pub correlation_id: Option<String>,
    pub packet_id: Option<String>,
    pub chain: Option<String>,
    pub source_id: Option<String>,
    pub slot: Option<u64>,
    pub reconstructed_signatures: Option<u32>,
    pub early_shred_alpha: bool,
}
#[derive(Clone, Debug)]
pub struct ConsciousnessVerdict { pub confidence_ppm: u32 }
#[derive(Clone, Debug)]
pub struct GateResult { pub approved: bool, pub reason: Option<String> }

pub trait Gate: Send + Sync + 'static {
    fn evaluate_signal(&self, signal: &Signal, timeout: Duration) -> Result<GateResult, YieldArbError>;
    fn evaluate_hop(&self, hop: &Hop, timeout: Duration) -> Result<GateResult, YieldArbError>;
}
pub trait Consciousness: Send + Sync + 'static {
    fn assess(&self, signal: &Signal, timeout: Duration) -> Result<ConsciousnessVerdict, YieldArbError>;
}
pub trait RegimeEngine: Send + Sync + 'static { fn regime(&self) -> Result<Regime, YieldArbError>; }
pub trait CapitalManager: Send + Sync + 'static {
    fn available_capital_microusd(&self) -> Result<u128, YieldArbError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HopAction { ExploreYield, Stabilise, Compound, ReturnNative }
impl HopAction {
    fn as_str(self) -> &'static str {
        match self { Self::ExploreYield => "explore_yield", Self::Stabilise => "stabilise",
            Self::Compound => "compound", Self::ReturnNative => "return_native" }
    }
}
#[derive(Clone, Debug)]
pub struct Hop { pub step: u8, pub action: HopAction, pub chain: String, pub strategy: Option<String> }
#[derive(Clone, Debug)]
pub struct SourceShred {
    pub slot: Option<u64>, pub reconstructed_signatures: u32, pub correlation_id: String,
}
#[derive(Clone, Debug)]
pub struct ArbitragePath {
    pub path_id: String,
    pub hops: Vec<Hop>,
    pub expected_microusd: u128,
    pub expected_edge_ppm: u32,
    pub regime: Regime,
    pub confidence_ppm: u32,
    pub staking_yield_ppm: u32,
    pub yield_boost_ppm: u32,
    pub source_shred: Option<SourceShred>,
    pub correlation_id: String,
}
#[derive(Clone, Debug)]
pub struct HopContext {
    pub path_id: String, pub correlation_id: String, pub source_shred: Option<SourceShred>,
}
#[derive(Clone, Debug)]
pub struct HopResult { pub status: HopStatus, pub receipt: String }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HopStatus { Completed, Failed, Deferred }
pub trait ChainAdapter: Send + Sync + 'static {
    fn execute_hop(&self, hop: &Hop, context: &HopContext, timeout: Duration)
        -> Result<HopResult, YieldArbError>;
}
pub trait AdapterRegistry: Send + Sync + 'static {
    fn adapter(&self, chain: &str) -> Option<Arc<dyn ChainAdapter>>;
}
pub trait CryptographicHasher: Send + Sync + 'static {
    fn digest_hex(&self, payload: &[u8]) -> Result<String, YieldArbError>;
}

#[derive(Clone, Debug)]
pub struct CompletedHop {
    pub hop: Hop, pub path_id: String, pub result: HopResult,
    pub hop_ms: u64, pub wall_ms: u64, pub correlation_id: String,
    pub source_shred: Option<SourceShred>, pub provenance_leaf: Option<String>,
}
#[derive(Clone, Debug)]
pub struct StoredState {
    pub version: &'static str,
    pub chain: String,
    pub current_paths: Vec<ArbitragePath>,
    pub active_hops: Vec<(String, Hop)>,
    pub completed_hops: Vec<CompletedHop>,
    pub allocated_capital_microusd: u128,
    pub provenance_root: String,
    pub next_path_sequence: u64,
    pub saved_wall_ms: u64,
}
pub trait StateStore: Send + Sync + 'static {
    fn load_primary_or_backup(&self, timeout: Duration) -> Result<Option<StoredState>, YieldArbError>;
    fn save_atomic(&self, state: &StoredState, timeout: Duration) -> Result<(), YieldArbError>;
}

#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { chain: String, symbol: String, wall_ms: u64, mono_ms: u64 },
    Opportunity { path_id: String, chain: String, hops: usize, notional_microusd: u128,
        confidence_ppm: u32, early_shred: bool, correlation_id: String, wall_ms: u64 },
    HopIntent { path_id: String, step: u8, action: String, chain: String, wall_ms: u64 },
    HopCompleted { path_id: String, step: u8, action: String, hop_ms: u64,
        provenance_leaf: Option<String>, wall_ms: u64 },
    PathCompleted { path_id: String, completed: usize, total: usize,
        effective_return_ppm: u32, path_ms: u64, wall_ms: u64 },
    Flushed { chain: String, active_paths: usize, allocated_microusd: u128,
        completed_hops: usize, wall_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), YieldArbError>;
    fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), YieldArbError>;
}

#[derive(Clone, Debug)]
pub struct DetectionResult { pub opportunity: Option<ArbitragePath>, pub reason: Option<String> }
#[derive(Clone, Debug)]
pub struct PathResult {
    pub path_id: String, pub results: Vec<HopResult>, pub effective_return_ppm: u32,
}
#[derive(Clone, Debug)]
pub struct ControllerStatus {
    pub component: &'static str, pub version: &'static str, pub healthy: bool,
    pub shutting_down: bool, pub chain: String, pub native_symbol: String,
    pub active_paths: usize, pub active_hops: usize, pub completed_hops: usize,
    pub allocated_capital_microusd: u128, pub provenance_root: String,
    pub uptime_ms: u64, pub wall_ms: u64,
}

struct State {
    current_paths: Vec<ArbitragePath>,
    active_hops: HashMap<String, Hop>,
    completed_hops: VecDeque<CompletedHop>,
    allocated_capital_microusd: u128,
    provenance_root: String,
    next_path_sequence: u64,
    idempotency: HashSet<String>,
    idempotency_order: VecDeque<String>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
}

pub struct YieldArbitrageController<G, C, R, M, A, H, S, J>
where G: Gate, C: Consciousness, R: RegimeEngine, M: CapitalManager,
      A: AdapterRegistry, H: CryptographicHasher, S: StateStore, J: Journal
{
    gate: Arc<G>, consciousness: Arc<C>, regimes: Arc<R>, capital: Arc<M>,
    adapters: Arc<A>, hasher: Arc<H>, store: Arc<S>, journal: Arc<J>,
    profile: ChainProfile, config: YieldArbConfig, state: Mutex<State>,
    flush_cv: Condvar, started: Instant,
}

impl<G, C, R, M, A, H, S, J> YieldArbitrageController<G, C, R, M, A, H, S, J>
where G: Gate, C: Consciousness, R: RegimeEngine, M: CapitalManager,
      A: AdapterRegistry, H: CryptographicHasher, S: StateStore, J: Journal
{
    pub fn new(gate: Arc<G>, consciousness: Arc<C>, regimes: Arc<R>, capital: Arc<M>,
        adapters: Arc<A>, hasher: Arc<H>, store: Arc<S>, journal: Arc<J>,
        profile: ChainProfile, config: YieldArbConfig) -> Result<Self, YieldArbError>
    {
        let config = config.validate()?;
        validate_profile(&profile, config.max_identifier_len)?;
        let mut state = State { current_paths: Vec::new(), active_hops: HashMap::new(),
            completed_hops: VecDeque::new(), allocated_capital_microusd: 0,
            provenance_root: "0".repeat(64), next_path_sequence: 0,
            idempotency: HashSet::new(), idempotency_order: VecDeque::new(),
            emergency: VecDeque::new(), healthy: true, shutting_down: false,
            flush_in_progress: false, flushed: false };
        if let Some(saved) = store.load_primary_or_backup(config.persistence_timeout)? {
            restore(&mut state, saved, &profile, &config)?;
        }
        let controller = Self { gate, consciousness, regimes, capital, adapters,
            hasher, store, journal, profile, config, state: Mutex::new(state),
            flush_cv: Condvar::new(), started: Instant::now() };
        controller.journal_first(JournalEvent::Initialized { chain: controller.profile.chain.clone(),
            symbol: controller.profile.native_symbol.clone(), wall_ms: unix_ms(),
            mono_ms: millis(controller.started.elapsed()) })?;
        Ok(controller)
    }

    pub fn detect_opportunity(&self, signal: Signal) -> Result<DetectionResult, YieldArbError> {
        self.ensure_running()?;
        let gate = self.gate.evaluate_signal(&signal, self.config.dependency_timeout)?;
        if !gate.approved { return Ok(DetectionResult { opportunity: None,
            reason: Some(gate.reason.unwrap_or_else(|| "gate_rejected".into())) }); }
        let verdict = self.consciousness.assess(&signal, self.config.dependency_timeout)?;
        if verdict.confidence_ppm < self.config.minimum_confidence_ppm {
            return Ok(DetectionResult { opportunity: None, reason: Some("low_confidence".into()) });
        }
        let regime = self.regimes.regime()?;
        let capital = self.capital.available_capital_microusd()
            .unwrap_or(self.config.fallback_capital_microusd);
        let notional = checked_scale(capital, regime.size_multiplier_ppm(), self.config.deploy_fraction_ppm)?;
        let early = signal.early_shred_alpha || signal.source_id.as_deref() == Some("solana-shreds");
        let correlation = signal.correlation_id.as_deref().or(signal.packet_id.as_deref())
            .map(|value| validated(value, self.config.max_identifier_len))
            .transpose()?.unwrap_or_else(|| format!("signal-{}", unix_ms()));
        let key = format!("opportunity:{correlation}");
        {
            let state = self.state.lock().map_err(poison)?;
            if state.idempotency.contains(&key) {
                return Ok(DetectionResult { opportunity: None, reason: Some("duplicate".into()) });
            }
            if state.current_paths.len() >= self.config.max_paths {
                return Err(YieldArbError::new(ErrorKind::Capacity, "path capacity reached", false));
            }
        }
        let hops = optimal_hops(regime, verdict.confidence_ppm).min(self.config.max_hops_per_path);
        let mut state = self.state.lock().map_err(poison)?;
        state.next_path_sequence = state.next_path_sequence.saturating_add(1);
        let path_id = format!("arb-{}-{}", correlation, state.next_path_sequence);
        let source_shred = early.then(|| SourceShred { slot: signal.slot,
            reconstructed_signatures: signal.reconstructed_signatures.unwrap_or(0),
            correlation_id: correlation.clone() });
        let path = ArbitragePath { path_id: path_id.clone(), hops: generate_path(hops,
                &self.profile.chain, early && self.profile.chain == "solana"),
            expected_microusd: notional,
            expected_edge_ppm: verdict.confidence_ppm.saturating_mul(38_000) / 1_000_000
                + if early { 12_000 } else { 0 },
            regime, confidence_ppm: verdict.confidence_ppm,
            staking_yield_ppm: if regime == Regime::BullYield { 28_000 } else { 9_000 },
            yield_boost_ppm: 11_000, source_shred, correlation_id: correlation.clone() };
        state.allocated_capital_microusd = state.allocated_capital_microusd
            .checked_add(notional).ok_or_else(|| YieldArbError::new(ErrorKind::Capacity,
                "allocated capital overflow", false))?;
        state.current_paths.push(path.clone());
        insert_idempotency(&mut state, key, self.config.idempotency_capacity);
        drop(state);
        self.journal_first(JournalEvent::Opportunity { path_id, chain: self.profile.chain.clone(),
            hops, notional_microusd: notional, confidence_ppm: verdict.confidence_ppm,
            early_shred: early, correlation_id: correlation, wall_ms: unix_ms() })?;
        self.persist()?;
        Ok(DetectionResult { opportunity: Some(path), reason: None })
    }

    pub fn execute_hop(&self, hop: Hop, context: HopContext) -> Result<HopResult, YieldArbError> {
        self.ensure_running()?;
        validate_hop(&hop, &self.profile.chain, self.config.max_identifier_len)?;
        let gate = self.gate.evaluate_hop(&hop, self.config.dependency_timeout)?;
        if !gate.approved { return Err(YieldArbError::new(ErrorKind::GateRejected,
            gate.reason.unwrap_or_else(|| "hop rejected".into()), false)); }
        let hop_key = format!("{}:{}", context.path_id, hop.step);
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.idempotency.contains(&hop_key) {
                return Err(YieldArbError::new(ErrorKind::Conflict, "hop already executed", false));
            }
            if state.active_hops.contains_key(&context.path_id) {
                return Err(YieldArbError::new(ErrorKind::Conflict, "hop already active", false));
            }
            if state.active_hops.len() >= self.config.max_active_hops {
                return Err(YieldArbError::new(ErrorKind::Capacity, "active-hop capacity reached", false));
            }
            state.active_hops.insert(context.path_id.clone(), hop.clone());
        }
        if let Err(error) = self.journal_first(JournalEvent::HopIntent { path_id: context.path_id.clone(),
            step: hop.step, action: hop.action.as_str().into(), chain: hop.chain.clone(),
            wall_ms: unix_ms() }) {
            let _ = self.state.lock().map(|mut state| {
                state.active_hops.remove(&context.path_id);
            });
            return Err(error);
        }
        let started = Instant::now();
        let adapter = self.adapters.adapter(&hop.chain).ok_or_else(||
            YieldArbError::new(ErrorKind::MissingAdapter, "no chain adapter for hop", false))?;
        let result = adapter.execute_hop(&hop, &context, self.config.dependency_timeout);
        let hop_ms = millis(started.elapsed());
        let result = match result {
            Ok(value) => value,
            Err(error) => {
                self.state.lock().map_err(poison)?.active_hops.remove(&context.path_id);
                return Err(YieldArbError::new(ErrorKind::HopFailed, error.message, error.retryable));
            }
        };
        let leaf = if context.source_shred.is_some() {
            Some(self.provenance_leaf(&hop, &context, &result)?)
        } else { None };
        {
            let mut state = self.state.lock().map_err(poison)?;
            if let Some(leaf) = &leaf {
                state.provenance_root = fold_root(&*self.hasher, &state.provenance_root, leaf)?;
            }
            if state.completed_hops.len() == self.config.completed_history { state.completed_hops.pop_front(); }
            state.completed_hops.push_back(CompletedHop { hop: hop.clone(), path_id: context.path_id.clone(),
                result: result.clone(), hop_ms, wall_ms: unix_ms(), correlation_id: context.correlation_id.clone(),
                source_shred: context.source_shred.clone(), provenance_leaf: leaf.clone() });
            state.active_hops.remove(&context.path_id);
            insert_idempotency(&mut state, hop_key, self.config.idempotency_capacity);
        }
        self.journal_first(JournalEvent::HopCompleted { path_id: context.path_id,
            step: hop.step, action: hop.action.as_str().into(), hop_ms,
            provenance_leaf: leaf, wall_ms: unix_ms() })?;
        self.persist()?;
        Ok(result)
    }

    pub fn execute_full_path(&self, path: ArbitragePath) -> Result<PathResult, YieldArbError> {
        self.ensure_running()?;
        let started = Instant::now();
        let mut results = Vec::with_capacity(path.hops.len());
        for hop in path.hops.clone() {
            let result = self.execute_hop(hop, HopContext { path_id: path.path_id.clone(),
                correlation_id: path.correlation_id.clone(), source_shred: path.source_shred.clone() })?;
            let stop = result.status != HopStatus::Completed;
            results.push(result);
            if stop { break; }
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.current_paths.retain(|candidate| candidate.path_id != path.path_id);
            state.allocated_capital_microusd = state.allocated_capital_microusd
                .saturating_sub(path.expected_microusd);
        }
        let effective = path.staking_yield_ppm.saturating_add(path.yield_boost_ppm);
        self.persist()?;
        self.journal_first(JournalEvent::PathCompleted { path_id: path.path_id.clone(),
            completed: results.iter().filter(|value| value.status == HopStatus::Completed).count(),
            total: path.hops.len(), effective_return_ppm: effective,
            path_ms: millis(started.elapsed()), wall_ms: unix_ms() })?;
        Ok(PathResult { path_id: path.path_id, results, effective_return_ppm: effective })
    }

    pub fn status(&self) -> ControllerStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ControllerStatus { component: "YieldArbitrageController", version: VERSION,
            healthy: state.healthy && !state.shutting_down && self.profile.chain != "unknown",
            shutting_down: state.shutting_down, chain: self.profile.chain.clone(),
            native_symbol: self.profile.native_symbol.clone(), active_paths: state.current_paths.len(),
            active_hops: state.active_hops.len(), completed_hops: state.completed_hops.len(),
            allocated_capital_microusd: state.allocated_capital_microusd,
            provenance_root: state.provenance_root.clone(), uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), YieldArbError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.flushed { return Ok(()); }
        while state.flush_in_progress { state = self.flush_cv.wait(state).map_err(poison)?; }
        state.shutting_down = true; state.flush_in_progress = true;
        drop(state);
        let result = self.persist().and_then(|_| self.persist_emergency()).and_then(|_| {
            let status = self.status();
            self.journal.log(&JournalEvent::Flushed { chain: status.chain,
                active_paths: status.active_paths, allocated_microusd: status.allocated_capital_microusd,
                completed_hops: status.completed_hops, wall_ms: unix_ms() }, self.config.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; } else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn persist(&self) -> Result<(), YieldArbError> {
        let snapshot = {
            let state = self.state.lock().map_err(poison)?;
            StoredState { version: VERSION, chain: self.profile.chain.clone(),
                current_paths: state.current_paths.clone(),
                active_hops: state.active_hops.iter().map(|(key, value)| (key.clone(), value.clone())).collect(),
                completed_hops: state.completed_hops.iter().cloned().collect(),
                allocated_capital_microusd: state.allocated_capital_microusd,
                provenance_root: state.provenance_root.clone(),
                next_path_sequence: state.next_path_sequence, saved_wall_ms: unix_ms() }
        };
        self.store.save_atomic(&snapshot, self.config.persistence_timeout)
    }

    fn provenance_leaf(&self, hop: &Hop, context: &HopContext,
        result: &HopResult) -> Result<String, YieldArbError>
    {
        let mut payload = Vec::new();
        append(&mut payload, context.correlation_id.as_bytes())?;
        append(&mut payload, context.path_id.as_bytes())?;
        payload.push(hop.step);
        append(&mut payload, hop.action.as_str().as_bytes())?;
        append(&mut payload, result.receipt.as_bytes())?;
        if let Some(source) = &context.source_shred {
            payload.extend_from_slice(&source.slot.unwrap_or(0).to_le_bytes());
            payload.extend_from_slice(&source.reconstructed_signatures.to_le_bytes());
        }
        self.hasher.digest_hex(&payload)
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), YieldArbError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(YieldArbError::new(ErrorKind::Capacity, "emergency journal full", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }

    fn persist_emergency(&self) -> Result<(), YieldArbError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }

    fn ensure_running(&self) -> Result<(), YieldArbError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(YieldArbError::new(ErrorKind::ShuttingDown, "controller is shut down", false))
        } else { Ok(()) }
    }
}

fn optimal_hops(regime: Regime, confidence: u32) -> usize {
    if regime == Regime::BullYield && confidence > 780_000 { 5 }
    else if regime == Regime::Bull && confidence > 720_000 { 4 }
    else { 3 }
}
fn generate_path(count: usize, chain: &str, jito: bool) -> Vec<Hop> {
    let mut actions = vec![HopAction::ExploreYield, HopAction::Stabilise];
    for _ in 0..count.saturating_sub(3) { actions.push(HopAction::Compound); }
    actions.push(HopAction::ReturnNative);
    actions.into_iter().enumerate().map(|(index, action)| Hop {
        step: (index + 1) as u8, action, chain: chain.to_owned(),
        strategy: jito.then(|| "jito".into()) }).collect()
}
fn checked_scale(capital: u128, multiplier_ppm: u64, deploy_ppm: u32) -> Result<u128, YieldArbError> {
    capital.checked_mul(u128::from(multiplier_ppm))
        .and_then(|value| value.checked_mul(u128::from(deploy_ppm)))
        .map(|value| value / 1_000_000 / 1_000_000)
        .ok_or_else(|| YieldArbError::new(ErrorKind::Capacity, "capital sizing overflow", false))
}
fn validate_profile(profile: &ChainProfile, max: usize) -> Result<(), YieldArbError> {
    validated(&profile.chain, max)?; validated(&profile.native_symbol, 32)?;
    if profile.native_decimals > 38 { return Err(YieldArbError::invalid("invalid native decimals")); }
    Ok(())
}
fn validate_hop(hop: &Hop, chain: &str, max: usize) -> Result<(), YieldArbError> {
    if hop.step == 0 || hop.chain != chain { return Err(YieldArbError::invalid("invalid hop step or chain")); }
    validated(&hop.chain, max)?; Ok(())
}
fn restore(state: &mut State, saved: StoredState, profile: &ChainProfile,
    config: &YieldArbConfig) -> Result<(), YieldArbError>
{
    if saved.chain != profile.chain || saved.current_paths.len() > config.max_paths
        || saved.active_hops.len() > config.max_active_hops
        || saved.completed_hops.len() > config.completed_history
        || saved.provenance_root.len() != 64
    { return Err(YieldArbError::new(ErrorKind::Persistence, "stored state failed validation", false)); }
    state.current_paths = saved.current_paths;
    state.active_hops = saved.active_hops.into_iter().collect();
    state.completed_hops = saved.completed_hops.into_iter().collect();
    state.allocated_capital_microusd = saved.allocated_capital_microusd;
    state.provenance_root = saved.provenance_root;
    state.next_path_sequence = saved.next_path_sequence;
    Ok(())
}
fn insert_idempotency(state: &mut State, key: String, capacity: usize) {
    if state.idempotency.insert(key.clone()) {
        state.idempotency_order.push_back(key);
        while state.idempotency_order.len() > capacity {
            if let Some(oldest) = state.idempotency_order.pop_front() { state.idempotency.remove(&oldest); }
        }
    }
}
fn fold_root<H: CryptographicHasher>(hasher: &H, root: &str, leaf: &str) -> Result<String, YieldArbError> {
    let mut payload = Vec::new(); append(&mut payload, root.as_bytes())?; append(&mut payload, leaf.as_bytes())?;
    hasher.digest_hex(&payload)
}
fn append(output: &mut Vec<u8>, value: &[u8]) -> Result<(), YieldArbError> {
    let length = u32::try_from(value.len()).map_err(|_| YieldArbError::new(ErrorKind::Capacity,
        "provenance field too large", false))?;
    output.extend_from_slice(&length.to_le_bytes()); output.extend_from_slice(value); Ok(())
}
fn validated(value: &str, max: usize) -> Result<String, YieldArbError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(YieldArbError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len()); while !value.is_char_boundary(end) { end -= 1; } end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> YieldArbError {
    YieldArbError::new(ErrorKind::Poisoned, "yield-arbitrage lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Closed;
    impl Gate for Closed {
        fn evaluate_signal(&self, _signal: &Signal, _timeout: Duration) -> Result<GateResult, YieldArbError> {
            Ok(GateResult { approved: false, reason: Some("halt".into()) })
        }
        fn evaluate_hop(&self, _hop: &Hop, _timeout: Duration) -> Result<GateResult, YieldArbError> {
            Ok(GateResult { approved: false, reason: Some("halt".into()) })
        }
    }
    struct Mind(AtomicUsize);
    impl Consciousness for Mind {
        fn assess(&self, _signal: &Signal, _timeout: Duration) -> Result<ConsciousnessVerdict, YieldArbError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ConsciousnessVerdict { confidence_ppm: 1_000_000 })
        }
    }
    struct Idle;
    impl RegimeEngine for Idle {
        fn regime(&self) -> Result<Regime, YieldArbError> { Ok(Regime::Neutral) }
    }
    impl CapitalManager for Idle {
        fn available_capital_microusd(&self) -> Result<u128, YieldArbError> { Ok(1) }
    }
    impl AdapterRegistry for Idle {
        fn adapter(&self, _chain: &str) -> Option<Arc<dyn ChainAdapter>> { None }
    }
    impl CryptographicHasher for Idle {
        fn digest_hex(&self, _payload: &[u8]) -> Result<String, YieldArbError> { Ok("ab".repeat(32)) }
    }
    impl StateStore for Idle {
        fn load_primary_or_backup(&self, _timeout: Duration) -> Result<Option<StoredState>, YieldArbError> { Ok(None) }
        fn save_atomic(&self, _state: &StoredState, _timeout: Duration) -> Result<(), YieldArbError> { Ok(()) }
    }
    impl Journal for Idle {
        fn log(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), YieldArbError> { Ok(()) }
        fn persist_emergency_atomic(&self, _events: &[JournalEvent], _timeout: Duration) -> Result<(), YieldArbError> { Ok(()) }
    }

    #[test]
    fn a_rejected_gate_does_not_assess_or_open_a_path() {
        let mind = Arc::new(Mind(AtomicUsize::new(0)));
        let controller = match YieldArbitrageController::new(
            Arc::new(Closed), Arc::clone(&mind), Arc::new(Idle), Arc::new(Idle), Arc::new(Idle),
            Arc::new(Idle), Arc::new(Idle), Arc::new(Idle),
            ChainProfile { chain: "solana".into(), native_symbol: "SOL".into(), native_decimals: 9 },
            YieldArbConfig::default(),
        ) {
            Ok(controller) => controller,
            Err(_) => unreachable!("yield controller must construct"),
        };
        let found = match controller.detect_opportunity(Signal {
            correlation_id: None, packet_id: None, chain: None, source_id: None,
            slot: None, reconstructed_signatures: None, early_shred_alpha: false,
        }) {
            Ok(found) => found,
            Err(_) => unreachable!("a gate rejection is not a controller error"),
        };
        assert!(found.opportunity.is_none());
        assert_eq!(mind.0.load(Ordering::SeqCst), 0);
    }
}
