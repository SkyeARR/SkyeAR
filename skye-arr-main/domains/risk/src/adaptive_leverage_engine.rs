//! Chain-profile-driven adaptive leverage engine.
//!
//! Provides one deterministic formula for confidence-, reputation-, regime-, and
//! loss-streak-adjusted leverage. Every decision requires a correlation identifier.
//!
//! Posture: Proposes a leverage figure from a chain profile the caller supplies. skye does not call it. The figure is not applied to an order here.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: u128 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Chain Profile."] pub struct ChainProfile {
    #[doc = "Maximum leverage ppm."] pub maximum_leverage_ppm: u32,
    #[doc = "Minimum leverage ppm."] pub minimum_leverage_ppm: u32,
    #[doc = "Minimum hold seconds."] pub minimum_hold_seconds: u64,
    #[doc = "Maximum hold seconds."] pub maximum_hold_seconds: u64,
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
#[doc = "Leverage Policy."] pub struct LeveragePolicy {
    #[doc = "Confidence exponent milli."] pub confidence_exponent_milli: u32,
    #[doc = "Reputation floor ppm."] pub reputation_floor_ppm: u32,
    #[doc = "Reputation range ppm."] pub reputation_range_ppm: u32,
    #[doc = "Regime multipliers ppm."] pub regime_multipliers_ppm: BTreeMap<String, u32>,
    #[doc = "Erate loss streak."] pub moderate_loss_streak: u32,
    #[doc = "Erate loss factor ppm."] pub moderate_loss_factor_ppm: u32,
    #[doc = "Severe loss streak."] pub severe_loss_streak: u32,
    #[doc = "Severe loss factor ppm."] pub severe_loss_factor_ppm: u32,
    #[doc = "Cache fresh."] pub cache_fresh: Duration,
    #[doc = "Cache stale."] pub cache_stale: Duration,
    #[doc = "Cache capacity."] pub cache_capacity: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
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
#[doc = "Error Kind."] pub enum ErrorKind { #[doc = "Invalid Input."] InvalidInput, #[doc = "Missing Correlation Id."] MissingCorrelationId, #[doc = "Arithmetic."] Arithmetic, #[doc = "Persistence."] Persistence, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned }
#[derive(Clone, Debug)]
#[doc = "Leverage Error."] pub struct LeverageError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String }
impl LeverageError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: bounded(message.into(), 512) }
    }
    fn invalid(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message) }
}
impl fmt::Display for LeverageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for LeverageError {}

#[derive(Clone, Debug)]
#[doc = "Leverage Signal."] pub struct LeverageSignal { #[doc = "Signal type."] pub signal_type: String, #[doc = "Chain."] pub chain: String }
#[derive(Clone, Debug)]
#[doc = "Leverage Context."] pub struct LeverageContext {
    #[doc = "Correlation id."] pub correlation_id: String,
    #[doc = "Confidence ppm."] pub confidence_ppm: u32,
    #[doc = "Reputation score ppm."] pub reputation_score_ppm: u32,
    #[doc = "Regime."] pub regime: String,
    #[doc = "Loss streak."] pub loss_streak: u32,
}
#[derive(Clone, Debug)]
#[doc = "Components."] pub struct Components {
    #[doc = "Confidence weight ppm."] pub confidence_weight_ppm: u32,
    #[doc = "Reputation factor ppm."] pub reputation_factor_ppm: u32,
    #[doc = "Regime multiplier ppm."] pub regime_multiplier_ppm: u32,
    #[doc = "Loss streak penalty ppm."] pub loss_streak_penalty_ppm: u32,
    #[doc = "Raw leverage ppm."] pub raw_leverage_ppm: u32,
}
#[derive(Clone, Debug)]
#[doc = "Leverage Decision."] pub struct LeverageDecision {
    #[doc = "Leverage ppm."] pub leverage_ppm: u32,
    #[doc = "Chain profile."] pub chain_profile: ChainProfile,
    #[doc = "Components."] pub components: Components,
    #[doc = "Recommended hold seconds."] pub recommended_hold_seconds: (u64, u64),
    #[doc = "Correlation id."] pub correlation_id: String,
    #[doc = "Halted."] pub halted: bool,
    #[doc = "Cached."] pub cached: bool,
    #[doc = "Stale."] pub stale: bool,
    #[doc = "Compute micros."] pub compute_micros: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Chains."] chains: Vec<String>, #[doc = "Confidence exponent milli."] confidence_exponent_milli: u32, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Decision."] Decision { #[doc = "Chain."] chain: String, #[doc = "Regime."] regime: String, #[doc = "Context."] context: LeverageContext,
        #[doc = "Decision."] decision: LeverageDecision, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Profile Updated."] ProfileUpdated { #[doc = "Chain."] chain: String, #[doc = "Profile Updated."] profile: ChainProfile, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Metrics."] metrics: LeverageMetrics, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), LeverageError>;
}
#[derive(Clone, Debug, Default)]
#[doc = "Leverage Metrics."] pub struct LeverageMetrics { #[doc = "Total decisions."] pub total_decisions: u64, #[doc = "Halted decisions."] pub halted_decisions: u64, #[doc = "Cache hits."] pub cache_hits: u64 }
#[derive(Clone, Debug)]
#[doc = "Leverage Status."] pub struct LeverageStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool, #[doc = "Chains."] pub chains: Vec<String>, #[doc = "Metrics."] pub metrics: LeverageMetrics,
    #[doc = "Cache entries."] pub cache_entries: usize, #[doc = "Uptime ms."] pub uptime_ms: u64, #[doc = "Wall ms."] pub wall_ms: u64,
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

#[doc = "Adaptive Leverage Engine."] pub struct AdaptiveLeverageEngine {
    journal: Arc<dyn Journal>, policy: LeveragePolicy, default_profile: ChainProfile,
    state: Mutex<State>, started: Instant,
}
impl AdaptiveLeverageEngine {
    #[doc = "New."] pub fn new(journal: Arc<dyn Journal>, policy: LeveragePolicy) -> Result<Self, LeverageError> {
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

    #[doc = "Compute leverage."] pub fn compute_leverage(&self, signal: &LeverageSignal,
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

    #[doc = "Set chain profile."] pub fn set_chain_profile(&self, chain: &str, profile: ChainProfile) -> Result<(), LeverageError> {
        profile.validate()?;
        let chain = validated(chain, self.policy.max_identifier_len)?.to_ascii_lowercase();
        let mut state = self.state.lock().map_err(poison)?;
        state.profiles.insert(chain.clone(), profile.clone()); state.cache.clear(); state.order.clear();
        drop(state);
        let _ = self.journal.append(&JournalEvent::ProfileUpdated { chain, profile,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
        Ok(())
    }
    #[doc = "Chain profile."] pub fn chain_profile(&self, chain: &str) -> ChainProfile {
        self.state.lock().ok().and_then(|state| state.profiles.get(&chain.to_ascii_lowercase()).cloned())
            .unwrap_or_else(|| self.default_profile.clone())
    }
    #[doc = "Status."] pub fn status(&self) -> LeverageStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        LeverageStatus { component: "AdaptiveLeverageEngine", version: VERSION,
            healthy: !state.shutting_down, shutting_down: state.shutting_down,
            chains: state.profiles.keys().cloned().collect(), metrics: state.metrics.clone(),
            cache_entries: state.cache.len(), uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    #[doc = "Flush."] pub fn flush(&self) -> Result<(), LeverageError> {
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
