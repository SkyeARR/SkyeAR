//! Chain-profile-driven adaptive leverage engine.
//!
//! Provides one deterministic formula for confidence-, reputation-, regime-, and
//! loss-streak-adjusted leverage. Every decision requires a correlation identifier.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.0-rust";
pub const PPM_SCALE: u128 = 1_000_000;

#[derive(Clone, Debug)]
pub struct ChainProfile {
    pub maximum_leverage_ppm: u32,
    pub minimum_leverage_ppm: u32,
    pub minimum_hold_seconds: u64,
    pub maximum_hold_seconds: u64,
}
impl ChainProfile {
    fn validate(&self) -> Result<(), LeverageError> {
        if self.minimum_leverage_ppm == 0
            || self.minimum_leverage_ppm > self.maximum_leverage_ppm
            || self.minimum_hold_seconds > self.maximum_hold_seconds {
            return Err(LeverageError::invalid("invalid chain profile"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct LeveragePolicy {
    pub confidence_exponent_milli: u32,
    pub reputation_floor_ppm: u32,
    pub reputation_range_ppm: u32,
    pub regime_multipliers_ppm: BTreeMap<String, u32>,
    pub moderate_loss_streak: u32,
    pub moderate_loss_factor_ppm: u32,
    pub severe_loss_streak: u32,
    pub severe_loss_factor_ppm: u32,
    pub cache_fresh: Duration,
    pub cache_stale: Duration,
    pub cache_capacity: usize,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for LeveragePolicy {
    fn default() -> Self {
        let mut regimes = BTreeMap::new();
        regimes.insert("BULL_YIELD".into(), 1_450_000);
        regimes.insert("BULL".into(), 1_250_000);
        regimes.insert("HOT".into(), 1_250_000);
        regimes.insert("NEUTRAL".into(), 1_000_000);
        regimes.insert("BEAR".into(), 350_000);
        regimes.insert("COLD".into(), 500_000);
        regimes.insert("DEFAULT".into(), 750_000);
        Self { confidence_exponent_milli: 1_800,
            reputation_floor_ppm: 600_000, reputation_range_ppm: 800_000,
            regime_multipliers_ppm: regimes, moderate_loss_streak: 3,
            moderate_loss_factor_ppm: 550_000, severe_loss_streak: 6,
            severe_loss_factor_ppm: 350_000, cache_fresh: Duration::from_millis(500),
            cache_stale: Duration::from_secs(2), cache_capacity: 4_096,
            journal_timeout: Duration::from_secs(2), max_identifier_len: 256 }
    }
}
impl LeveragePolicy {
    fn validate(mut self) -> Result<Self, LeverageError> {
        if self.confidence_exponent_milli < 1_000 || self.confidence_exponent_milli > 2_000
            || self.reputation_floor_ppm > PPM_SCALE as u32
            || self.reputation_range_ppm > PPM_SCALE as u32
            || self.moderate_loss_streak >= self.severe_loss_streak
            || self.cache_fresh.is_zero() || self.cache_stale < self.cache_fresh
            || self.journal_timeout.is_zero() {
            return Err(LeverageError::invalid("invalid leverage policy"));
        }
        self.cache_capacity = self.cache_capacity.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind { InvalidInput, MissingCorrelationId, Arithmetic, Persistence, ShuttingDown, Poisoned }
#[derive(Clone, Debug)]
pub struct LeverageError { pub kind: ErrorKind, pub message: String }
impl LeverageError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: bounded(message.into(), 512) }
    }
    fn invalid(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message) }
}
impl fmt::Display for LeverageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for LeverageError {}

#[derive(Clone, Debug)]
pub struct LeverageSignal { pub signal_type: String, pub chain: String }
#[derive(Clone, Debug)]
pub struct LeverageContext {
    pub correlation_id: String,
    pub confidence_ppm: u32,
    pub reputation_score_ppm: u32,
    pub regime: String,
    pub loss_streak: u32,
}
#[derive(Clone, Debug)]
pub struct Components {
    pub confidence_weight_ppm: u32,
    pub reputation_factor_ppm: u32,
    pub regime_multiplier_ppm: u32,
    pub loss_streak_penalty_ppm: u32,
    pub raw_leverage_ppm: u32,
}
#[derive(Clone, Debug)]
pub struct LeverageDecision {
    pub leverage_ppm: u32,
    pub chain_profile: ChainProfile,
    pub components: Components,
    pub recommended_hold_seconds: (u64, u64),
    pub correlation_id: String,
    pub halted: bool,
    pub cached: bool,
    pub stale: bool,
    pub compute_micros: u64,
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { chains: Vec<String>, confidence_exponent_milli: u32, wall_ms: u64, mono_ms: u64 },
    Decision { chain: String, regime: String, context: LeverageContext,
        decision: LeverageDecision, wall_ms: u64, mono_ms: u64 },
    ProfileUpdated { chain: String, profile: ChainProfile, wall_ms: u64, mono_ms: u64 },
    Flushed { metrics: LeverageMetrics, wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), LeverageError>;
}
#[derive(Clone, Debug, Default)]
pub struct LeverageMetrics { pub total_decisions: u64, pub halted_decisions: u64, pub cache_hits: u64 }
#[derive(Clone, Debug)]
pub struct LeverageStatus {
    pub component: &'static str, pub version: &'static str, pub healthy: bool,
    pub shutting_down: bool, pub chains: Vec<String>, pub metrics: LeverageMetrics,
    pub cache_entries: usize, pub uptime_ms: u64, pub wall_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CacheKey { chain: String, correlation_id: String }
#[derive(Clone)]
struct CacheEntry { value: LeverageDecision, inserted: Instant }
struct State {
    profiles: HashMap<String, ChainProfile>, cache: HashMap<CacheKey, CacheEntry>,
    order: VecDeque<CacheKey>, metrics: LeverageMetrics, shutting_down: bool,
    flush_result: Option<Result<(), LeverageError>>,
}

pub struct AdaptiveLeverageEngine {
    journal: Arc<dyn Journal>, policy: LeveragePolicy, default_profile: ChainProfile,
    state: Mutex<State>, started: Instant,
}
impl AdaptiveLeverageEngine {
    pub fn new(journal: Arc<dyn Journal>, policy: LeveragePolicy) -> Result<Self, LeverageError> {
        let policy = policy.validate()?;
        let default_profile = ChainProfile { maximum_leverage_ppm: 2_000_000,
            minimum_leverage_ppm: 100_000, minimum_hold_seconds: 30,
            maximum_hold_seconds: 120 };
        let mut profiles = HashMap::new();
        profiles.insert("bitcoin".into(), ChainProfile { maximum_leverage_ppm: 10_000_000,
            minimum_leverage_ppm: 100_000, minimum_hold_seconds: 300, maximum_hold_seconds: 600 });
        profiles.insert("ethereum".into(), ChainProfile { maximum_leverage_ppm: 5_000_000,
            minimum_leverage_ppm: 100_000, minimum_hold_seconds: 60, maximum_hold_seconds: 180 });
        profiles.insert("solana".into(), ChainProfile { maximum_leverage_ppm: 3_000_000,
            minimum_leverage_ppm: 100_000, minimum_hold_seconds: 5, maximum_hold_seconds: 60 });
        let engine = Self { journal, policy: policy.clone(), default_profile,
            state: Mutex::new(State { profiles, cache: HashMap::new(), order: VecDeque::new(),
                metrics: LeverageMetrics::default(), shutting_down: false, flush_result: None }),
            started: Instant::now() };
        let chains = engine.state.lock().map_err(poison)?.profiles.keys().cloned().collect();
        let _ = engine.journal.append(&JournalEvent::Initialized { chains,
            confidence_exponent_milli: policy.confidence_exponent_milli,
            wall_ms: unix_ms(), mono_ms: millis(engine.started.elapsed()) }, policy.journal_timeout);
        Ok(engine)
    }

    pub fn compute_leverage(&self, signal: &LeverageSignal,
        context: &LeverageContext) -> Result<LeverageDecision, LeverageError> {
        validate_inputs(signal, context, &self.policy)?;
        let chain = signal.chain.trim().to_ascii_lowercase();
        let key = CacheKey { chain: chain.clone(), correlation_id: context.correlation_id.clone() };
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.shutting_down { return Err(LeverageError::new(ErrorKind::ShuttingDown, "leverage engine is shut down")); }
            if let Some(entry) = state.cache.get(&key).cloned() {
                if entry.inserted.elapsed() <= self.policy.cache_fresh {
                    state.metrics.cache_hits = state.metrics.cache_hits.saturating_add(1);
                    let mut value = entry.value; value.cached = true; return Ok(value);
                }
                if entry.inserted.elapsed() <= self.policy.cache_stale {
                    state.metrics.cache_hits = state.metrics.cache_hits.saturating_add(1);
                    let mut value = entry.value; value.cached = true; value.stale = true; return Ok(value);
                }
            }
        }
        let started = Instant::now();
        let profile = self.chain_profile(&chain);
        let confidence = context.confidence_ppm.min(1_000_000);
        let reputation = context.reputation_score_ppm.min(1_000_000);
        let confidence_weight = curved_ppm(confidence, self.policy.confidence_exponent_milli);
        let reputation_factor = u128::from(self.policy.reputation_floor_ppm)
            + u128::from(reputation) * u128::from(self.policy.reputation_range_ppm) / PPM_SCALE;
        let regime_multiplier = self.policy.regime_multipliers_ppm.get(&context.regime)
            .copied().or_else(|| self.policy.regime_multipliers_ppm.get("DEFAULT").copied())
            .unwrap_or(750_000);
        let loss_penalty = if context.loss_streak >= self.policy.severe_loss_streak {
            self.policy.severe_loss_factor_ppm
        } else if context.loss_streak >= self.policy.moderate_loss_streak {
            self.policy.moderate_loss_factor_ppm
        } else { 1_000_000 };
        let raw = mul_ppm(profile.maximum_leverage_ppm, confidence_weight)?;
        let raw = mul_ppm(raw, u32::try_from(reputation_factor).unwrap_or(u32::MAX))?;
        let raw = mul_ppm(raw, regime_multiplier)?;
        let raw = mul_ppm(raw, loss_penalty)?;
        let leverage = raw.clamp(profile.minimum_leverage_ppm, profile.maximum_leverage_ppm);
        let halted = leverage == profile.minimum_leverage_ppm && raw < profile.minimum_leverage_ppm;
        let decision = LeverageDecision { leverage_ppm: leverage, chain_profile: profile.clone(),
            components: Components { confidence_weight_ppm: confidence_weight,
                reputation_factor_ppm: u32::try_from(reputation_factor).unwrap_or(u32::MAX),
                regime_multiplier_ppm: regime_multiplier,
                loss_streak_penalty_ppm: loss_penalty, raw_leverage_ppm: raw },
            recommended_hold_seconds: (profile.minimum_hold_seconds, profile.maximum_hold_seconds),
            correlation_id: context.correlation_id.clone(), halted, cached: false, stale: false,
            compute_micros: micros(started.elapsed()) };
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.metrics.total_decisions = state.metrics.total_decisions.saturating_add(1);
            if halted { state.metrics.halted_decisions = state.metrics.halted_decisions.saturating_add(1); }
            if !state.cache.contains_key(&key) { state.order.push_back(key.clone()); }
            state.cache.insert(key, CacheEntry { value: decision.clone(), inserted: Instant::now() });
            while state.cache.len() > self.policy.cache_capacity {
                if let Some(oldest) = state.order.pop_front() { state.cache.remove(&oldest); }
            }
        }
        let _ = self.journal.append(&JournalEvent::Decision { chain, regime: context.regime.clone(),
            context: context.clone(), decision: decision.clone(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
        Ok(decision)
    }

    pub fn set_chain_profile(&self, chain: &str, profile: ChainProfile) -> Result<(), LeverageError> {
        profile.validate()?;
        let chain = validated(chain, self.policy.max_identifier_len)?.to_ascii_lowercase();
        let mut state = self.state.lock().map_err(poison)?;
        state.profiles.insert(chain.clone(), profile.clone()); state.cache.clear(); state.order.clear();
        drop(state);
        let _ = self.journal.append(&JournalEvent::ProfileUpdated { chain, profile,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
        Ok(())
    }
    pub fn chain_profile(&self, chain: &str) -> ChainProfile {
        self.state.lock().ok().and_then(|state| state.profiles.get(&chain.to_ascii_lowercase()).cloned())
            .unwrap_or_else(|| self.default_profile.clone())
    }
    pub fn status(&self) -> LeverageStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        LeverageStatus { component: "AdaptiveLeverageEngine", version: VERSION,
            healthy: !state.shutting_down, shutting_down: state.shutting_down,
            chains: state.profiles.keys().cloned().collect(), metrics: state.metrics.clone(),
            cache_entries: state.cache.len(), uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    pub fn flush(&self) -> Result<(), LeverageError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        state.shutting_down = true; state.cache.clear(); state.order.clear(); let metrics = state.metrics.clone();
        drop(state);
        let result = self.journal.append(&JournalEvent::Flushed { metrics,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
        self.state.lock().map_err(poison)?.flush_result = Some(result.clone()); result
    }
}

fn curved_ppm(value: u32, exponent_milli: u32) -> u32 {
    let x = u128::from(value); let x2 = x.saturating_mul(x) / PPM_SCALE;
    let fraction = u128::from(exponent_milli.saturating_sub(1_000).min(1_000));
    u32::try_from(x.saturating_mul(1_000-fraction)/1_000 + x2.saturating_mul(fraction)/1_000)
        .unwrap_or(u32::MAX)
}
fn mul_ppm(left: u32, right: u32) -> Result<u32, LeverageError> {
    let result = u128::from(left).checked_mul(u128::from(right))
        .map(|value| value / PPM_SCALE)
        .ok_or_else(|| LeverageError::new(ErrorKind::Arithmetic, "leverage multiplication overflow"))?;
    u32::try_from(result).map_err(|_| LeverageError::new(ErrorKind::Arithmetic, "leverage exceeds supported range"))
}
fn validate_inputs(signal:&LeverageSignal,context:&LeverageContext,policy:&LeveragePolicy)->Result<(),LeverageError>{
    validated(&signal.signal_type,policy.max_identifier_len)?;validated(&signal.chain,policy.max_identifier_len)?;
    if context.correlation_id.trim().is_empty(){return Err(LeverageError::new(ErrorKind::MissingCorrelationId,"correlation_id is required"));}
    validated(&context.correlation_id,policy.max_identifier_len)?;validated(&context.regime,policy.max_identifier_len)?;Ok(())
}
fn validated(value:&str,max:usize)->Result<String,LeverageError>{let value=value.trim();if value.is_empty()||value.len()>max||value.bytes().any(|b|b.is_ascii_control()){Err(LeverageError::invalid("identifier is empty, oversized, or contains controls"))}else{Ok(value.into())}}
fn bounded(mut value:String,max:usize)->String{if value.len()<=max{return value;}let mut end=max;while !value.is_char_boundary(end){end=end.saturating_sub(1);}value.truncate(end);value}
fn poison<T>(_:std::sync::PoisonError<T>)->LeverageError{LeverageError::new(ErrorKind::Poisoned,"adaptive-leverage lock poisoned")}
fn millis(d:Duration)->u64{u64::try_from(d.as_millis()).unwrap_or(u64::MAX)}fn micros(d:Duration)->u64{u64::try_from(d.as_micros()).unwrap_or(u64::MAX)}fn unix_ms()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)}
