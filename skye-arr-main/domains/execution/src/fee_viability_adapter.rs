//! Chain-neutral transaction-fee viability adapter.
//!
//! Evaluates whether an operation's estimated native fee fits both a proportional
//! value ceiling and an absolute quote-currency ceiling. Estimation and conversion
//! are delegated to injected ports. Errors fail closed for viability decisions.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.0-rust";
pub const PPM_SCALE: u128 = 1_000_000;
pub const BPS_SCALE: u128 = 10_000;

#[derive(Clone, Debug)]
pub struct FeePolicy {
    pub maximum_fee_bps: u16,
    pub absolute_fee_cap_quote_atomic: u128,
    pub multiplier_sensitivity_ppm: u128,
    pub damping_threshold_bps: u16,
    pub minimum_multiplier_ppm: u128,
    pub cache_fresh: Duration,
    pub cache_stale: Duration,
    pub cache_capacity: usize,
    pub circuit_failure_threshold: u32,
    pub circuit_reset: Duration,
    pub estimate_timeout: Duration,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for FeePolicy {
    fn default() -> Self {
        Self {
            maximum_fee_bps: 50,
            absolute_fee_cap_quote_atomic: 20_000_000,
            multiplier_sensitivity_ppm: 50_000,
            damping_threshold_bps: 10,
            minimum_multiplier_ppm: 100_000,
            cache_fresh: Duration::from_secs(3),
            cache_stale: Duration::from_secs(12),
            cache_capacity: 4_096,
            circuit_failure_threshold: 3,
            circuit_reset: Duration::from_secs(30),
            estimate_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256,
        }
    }
}
impl FeePolicy {
    fn validate(mut self) -> Result<Self, FeeError> {
        if self.maximum_fee_bps > 10_000
            || self.damping_threshold_bps > self.maximum_fee_bps
            || self.absolute_fee_cap_quote_atomic == 0
            || self.multiplier_sensitivity_ppm == 0
            || !(1..=PPM_SCALE).contains(&self.minimum_multiplier_ppm)
            || self.cache_fresh.is_zero() || self.cache_stale < self.cache_fresh
            || self.circuit_failure_threshold == 0 || self.circuit_reset.is_zero()
            || self.estimate_timeout.is_zero() || self.journal_timeout.is_zero()
        {
            return Err(FeeError::invalid("invalid fee-viability policy"));
        }
        self.cache_capacity = self.cache_capacity.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, Estimate, Conversion, CircuitOpen, Arithmetic,
    Persistence, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct FeeError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl FeeError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for FeeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for FeeError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum OrderSide { Buy, Sell, Other }
#[derive(Clone, Debug)]
pub struct FeeCheckRequest {
    pub network_id: String,
    pub asset_id: String,
    pub side: OrderSide,
    pub amount_atomic: u128,
    pub expected_value_quote_atomic: u128,
}
#[derive(Clone, Debug)]
pub struct FeeEstimate {
    pub fee_native_atomic: u128,
    pub price_impact_ppm: i64,
    pub observed_wall_ms: u64,
}
pub trait FeeEstimator: Send + Sync + 'static {
    fn estimate(&self, request: &FeeCheckRequest, timeout: Duration)
        -> Result<FeeEstimate, FeeError>;
}
pub trait NativeFeeConverter: Send + Sync + 'static {
    fn native_to_quote_atomic(&self, network_id: &str, native_atomic: u128)
        -> Result<u128, FeeError>;
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), FeeError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViabilityReason {
    Viable,
    FeeCeilingExceeded,
    EstimateUnavailable,
    CircuitOpen,
    InvalidInput,
    ShuttingDown,
}
#[derive(Clone, Debug)]
pub struct ViabilityDecision {
    pub viable: bool,
    pub reason: ViabilityReason,
    pub fee_native_atomic: u128,
    pub fee_quote_atomic: u128,
    pub maximum_fee_quote_atomic: u128,
    pub price_impact_ppm: i64,
    pub cached: bool,
    pub stale: bool,
    pub latency_micros: u64,
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { maximum_fee_bps: u16, absolute_cap_atomic: u128,
        wall_ms: u64, mono_ms: u64 },
    Checked { network_id: String, asset_id: String, side: OrderSide,
        decision: ViabilityDecision, wall_ms: u64, mono_ms: u64 },
    Flushed { metrics: FeeMetrics, wall_ms: u64, mono_ms: u64 },
}
#[derive(Clone, Debug, Default)]
pub struct FeeMetrics {
    pub checks: u64,
    pub viable: u64,
    pub rejected: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub stale_hits: u64,
    pub errors: u64,
    pub last_fee_native_atomic: u128,
    pub last_check_micros: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CircuitState { Closed, Open, HalfOpen }
#[derive(Clone, Debug)]
pub struct FeeStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub circuit_state: CircuitState,
    pub metrics: FeeMetrics,
    pub cache_entries: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CacheKey { network_id: String, asset_id: String, side: OrderSide }
#[derive(Clone)]
struct CacheEntry { decision: ViabilityDecision, inserted: Instant }
struct CircuitBreaker { state: CircuitState, failures: u32, opened_at: Option<Instant> }
impl CircuitBreaker {
    fn new() -> Self { Self { state: CircuitState::Closed, failures: 0, opened_at: None } }
    fn permit(&mut self, policy: &FeePolicy) -> Result<(), FeeError> {
        if self.state == CircuitState::Open {
            if self.opened_at.map(|time| time.elapsed() >= policy.circuit_reset).unwrap_or(false) {
                self.state = CircuitState::HalfOpen;
            } else {
                return Err(FeeError::new(ErrorKind::CircuitOpen,
                    "fee-estimation circuit is open", true));
            }
        }
        Ok(())
    }
    fn success(&mut self) { self.state = CircuitState::Closed; self.failures = 0; self.opened_at = None; }
    fn failure(&mut self, policy: &FeePolicy) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= policy.circuit_failure_threshold {
            self.state = CircuitState::Open;
            self.opened_at = Some(Instant::now());
        }
    }
}
struct State {
    cache: HashMap<CacheKey, CacheEntry>,
    order: VecDeque<CacheKey>,
    circuit: CircuitBreaker,
    metrics: FeeMetrics,
    shutting_down: bool,
    flush_result: Option<Result<(), FeeError>>,
}

pub struct FeeViabilityAdapter {
    estimator: Arc<dyn FeeEstimator>,
    converter: Arc<dyn NativeFeeConverter>,
    journal: Arc<dyn Journal>,
    policy: FeePolicy,
    state: Mutex<State>,
    started: Instant,
}
impl FeeViabilityAdapter {
    pub fn new(estimator: Arc<dyn FeeEstimator>, converter: Arc<dyn NativeFeeConverter>,
        journal: Arc<dyn Journal>, policy: FeePolicy) -> Result<Self, FeeError> {
        let policy = policy.validate()?;
        let adapter = Self { estimator, converter, journal, policy: policy.clone(),
            state: Mutex::new(State { cache: HashMap::new(), order: VecDeque::new(),
                circuit: CircuitBreaker::new(), metrics: FeeMetrics::default(),
                shutting_down: false, flush_result: None }), started: Instant::now() };
        adapter.journal.append(&JournalEvent::Initialized {
            maximum_fee_bps: adapter.policy.maximum_fee_bps,
            absolute_cap_atomic: adapter.policy.absolute_fee_cap_quote_atomic,
            wall_ms: unix_ms(), mono_ms: millis(adapter.started.elapsed()) },
            adapter.policy.journal_timeout)?;
        Ok(adapter)
    }

    /// Returns `Some` only for a fresh cache entry. `None` means use `evaluate`.
    pub fn quick_is_viable(&self, request: &FeeCheckRequest) -> Option<bool> {
        if validate_request(request, &self.policy).is_err() { return Some(false); }
        let mut state = self.state.lock().ok()?;
        if state.shutting_down { return Some(false); }
        state.metrics.checks = state.metrics.checks.saturating_add(1);
        let key = cache_key(request);
        let entry = state.cache.get(&key)?.clone();
        if entry.inserted.elapsed() <= self.policy.cache_fresh {
            state.metrics.cache_hits = state.metrics.cache_hits.saturating_add(1);
            Some(entry.decision.viable)
        } else { None }
    }

    pub fn evaluate(&self, request: &FeeCheckRequest) -> ViabilityDecision {
        let started = Instant::now();
        if validate_request(request, &self.policy).is_err() {
            self.record_error();
            return rejected(ViabilityReason::InvalidInput, started.elapsed());
        }
        {
            let mut state = match self.state.lock() {
                Ok(value) => value, Err(_) => return rejected(ViabilityReason::EstimateUnavailable, started.elapsed()) };
            if state.shutting_down {
                return rejected(ViabilityReason::ShuttingDown, started.elapsed());
            }
            state.metrics.checks = state.metrics.checks.saturating_add(1);
            let key = cache_key(request);
            if let Some(entry) = state.cache.get(&key).cloned() {
                if entry.inserted.elapsed() <= self.policy.cache_fresh {
                    state.metrics.cache_hits = state.metrics.cache_hits.saturating_add(1);
                    let mut value = entry.decision;
                    value.cached = true;
                    return value;
                }
                if entry.inserted.elapsed() <= self.policy.cache_stale {
                    state.metrics.stale_hits = state.metrics.stale_hits.saturating_add(1);
                    let mut value = entry.decision;
                    value.cached = true;
                    value.stale = true;
                    return value;
                }
            }
            state.metrics.cache_misses = state.metrics.cache_misses.saturating_add(1);
            if state.circuit.permit(&self.policy).is_err() {
                return rejected(ViabilityReason::CircuitOpen, started.elapsed());
            }
        }
        match self.compute(request, started) {
            Ok(decision) => {
                self.store_decision(request, &decision, true);
                let _ = self.journal.append(&JournalEvent::Checked {
                    network_id: request.network_id.clone(), asset_id: request.asset_id.clone(),
                    side: request.side, decision: decision.clone(), wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
                decision
            }
            Err(_) => {
                self.store_failure();
                rejected(ViabilityReason::EstimateUnavailable, started.elapsed())
            }
        }
    }

    pub fn multiplier_ppm(&self, request: &FeeCheckRequest) -> u128 {
        let decision = self.evaluate(request);
        if decision.reason == ViabilityReason::EstimateUnavailable
            || decision.maximum_fee_quote_atomic == 0 {
            return PPM_SCALE;
        }
        let ratio_ppm = decision.fee_quote_atomic.saturating_mul(PPM_SCALE)
            / decision.maximum_fee_quote_atomic;
        let threshold_ppm = if self.policy.maximum_fee_bps == 0 { 0 } else {
            u128::from(self.policy.damping_threshold_bps).saturating_mul(PPM_SCALE)
                / u128::from(self.policy.maximum_fee_bps) };
        if ratio_ppm <= threshold_ppm { return PPM_SCALE; }
        let excess = ratio_ppm - threshold_ppm;
        let denominator = PPM_SCALE.saturating_add(
            self.policy.multiplier_sensitivity_ppm.saturating_mul(excess) / PPM_SCALE);
        let damped = PPM_SCALE.saturating_mul(PPM_SCALE) / denominator.max(1);
        damped.clamp(self.policy.minimum_multiplier_ppm, PPM_SCALE)
    }

    fn compute(&self, request: &FeeCheckRequest, started: Instant)
        -> Result<ViabilityDecision, FeeError> {
        let estimate = self.estimator.estimate(request, self.policy.estimate_timeout)?;
        let fee_quote = self.converter.native_to_quote_atomic(
            &request.network_id, estimate.fee_native_atomic)?;
        let proportional = request.expected_value_quote_atomic
            .checked_mul(u128::from(self.policy.maximum_fee_bps))
            .map(|value| value / BPS_SCALE)
            .ok_or_else(|| FeeError::new(ErrorKind::Arithmetic,
                "proportional fee ceiling overflow", false))?;
        let ceiling = if request.expected_value_quote_atomic == 0 {
            self.policy.absolute_fee_cap_quote_atomic
        } else {
            proportional.min(self.policy.absolute_fee_cap_quote_atomic)
        };
        let viable = fee_quote <= ceiling;
        Ok(ViabilityDecision { viable,
            reason: if viable { ViabilityReason::Viable }
                else { ViabilityReason::FeeCeilingExceeded },
            fee_native_atomic: estimate.fee_native_atomic,
            fee_quote_atomic: fee_quote, maximum_fee_quote_atomic: ceiling,
            price_impact_ppm: estimate.price_impact_ppm,
            cached: false, stale: false, latency_micros: micros(started.elapsed()) })
    }

    fn store_decision(&self, request: &FeeCheckRequest,
        decision: &ViabilityDecision, cache: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.circuit.success();
            state.metrics.last_fee_native_atomic = decision.fee_native_atomic;
            state.metrics.last_check_micros = decision.latency_micros;
            if decision.viable { state.metrics.viable = state.metrics.viable.saturating_add(1); }
            else { state.metrics.rejected = state.metrics.rejected.saturating_add(1); }
            if cache {
                let key = cache_key(request);
                if !state.cache.contains_key(&key) { state.order.push_back(key.clone()); }
                state.cache.insert(key, CacheEntry { decision: decision.clone(), inserted: Instant::now() });
                while state.cache.len() > self.policy.cache_capacity {
                    if let Some(oldest) = state.order.pop_front() { state.cache.remove(&oldest); }
                }
            }
        }
    }
    fn store_failure(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.metrics.rejected = state.metrics.rejected.saturating_add(1);
            state.metrics.errors = state.metrics.errors.saturating_add(1);
            state.circuit.failure(&self.policy);
        }
    }
    fn record_error(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.metrics.checks = state.metrics.checks.saturating_add(1);
            state.metrics.rejected = state.metrics.rejected.saturating_add(1);
            state.metrics.errors = state.metrics.errors.saturating_add(1);
        }
    }

    pub fn status(&self) -> FeeStatus {
        let mut state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        prune_cache(&mut state, self.policy.cache_stale);
        FeeStatus { component: "FeeViabilityAdapter", version: VERSION,
            healthy: !state.shutting_down && state.circuit.state != CircuitState::Open,
            shutting_down: state.shutting_down, circuit_state: state.circuit.state,
            metrics: state.metrics.clone(), cache_entries: state.cache.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), FeeError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        state.shutting_down = true;
        state.cache.clear();
        state.order.clear();
        let metrics = state.metrics.clone();
        drop(state);
        let result = self.journal.append(&JournalEvent::Flushed { metrics,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout);
        self.state.lock().map_err(poison)?.flush_result = Some(result.clone());
        result
    }
}

fn cache_key(request: &FeeCheckRequest) -> CacheKey {
    CacheKey { network_id: request.network_id.clone(),
        asset_id: request.asset_id.clone(), side: request.side }
}
fn validate_request(request: &FeeCheckRequest, policy: &FeePolicy) -> Result<(), FeeError> {
    validated(&request.network_id, policy.max_identifier_len)?;
    validated(&request.asset_id, policy.max_identifier_len)?;
    if request.amount_atomic == 0 {
        Err(FeeError::invalid("operation amount must be positive"))
    } else { Ok(()) }
}
fn rejected(reason: ViabilityReason, elapsed: Duration) -> ViabilityDecision {
    ViabilityDecision { viable: false, reason, fee_native_atomic: 0,
        fee_quote_atomic: 0, maximum_fee_quote_atomic: 0, price_impact_ppm: 0,
        cached: false, stale: false, latency_micros: micros(elapsed) }
}
fn prune_cache(state: &mut State, ttl: Duration) {
    let now = Instant::now();
    state.cache.retain(|_, entry| now.duration_since(entry.inserted) <= ttl);
    let keys: std::collections::HashSet<_> = state.cache.keys().cloned().collect();
    state.order.retain(|key| keys.contains(key));
}
fn validated(value: &str, max: usize) -> Result<String, FeeError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(FeeError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> FeeError {
    FeeError::new(ErrorKind::Poisoned, "fee-viability lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn micros(duration: Duration) -> u64 { u64::try_from(duration.as_micros()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::Arc;

    struct Estimate;
    impl FeeEstimator for Estimate {
        fn estimate(&self, _request: &FeeCheckRequest, _timeout: Duration) -> Result<FeeEstimate, FeeError> {
            Ok(FeeEstimate { fee_native_atomic: 1, price_impact_ppm: 0, observed_wall_ms: 1 })
        }
    }
    struct Convert;
    impl NativeFeeConverter for Convert {
        fn native_to_quote_atomic(&self, _network_id: &str, _native_atomic: u128) -> Result<u128, FeeError> {
            Ok(6_000)
        }
    }
    struct Quiet;
    impl Journal for Quiet {
        fn append(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), FeeError> { Ok(()) }
    }

    #[test]
    fn a_fee_above_the_ceiling_is_not_viable() {
        let adapter = match FeeViabilityAdapter::new(
            Arc::new(Estimate), Arc::new(Convert), Arc::new(Quiet), FeePolicy::default(),
        ) {
            Ok(adapter) => adapter,
            Err(_) => unreachable!("fee adapter must construct"),
        };
        let decision = adapter.evaluate(&FeeCheckRequest {
            network_id: "solana".into(),
            asset_id: "asset".into(),
            side: OrderSide::Buy,
            amount_atomic: 1,
            expected_value_quote_atomic: 1_000_000,
        });
        assert!(!decision.viable);
        assert_eq!(decision.reason, ViabilityReason::FeeCeilingExceeded);
    }
}
