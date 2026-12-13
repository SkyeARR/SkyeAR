//! Chain-neutral transaction-fee viability adapter.
//!
//! Evaluates whether an operation's estimated native fee fits both a proportional
//! value ceiling and an absolute quote-currency ceiling. Estimation and conversion
//! are delegated to injected ports. Errors fail closed for viability decisions.
//!
//! Posture: Compares an estimated fee with ceilings the caller supplies. skye does not call it. A viable fee is not permission to send.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: u128 = 1_000_000;
#[doc = "BPS SCALE."] pub const BPS_SCALE: u128 = 10_000;

#[derive(Clone, Debug)]
#[doc = "Fee Policy."] pub struct FeePolicy {
    #[doc = "Maximum fee bps."] pub maximum_fee_bps: u16,
    #[doc = "Absolute fee cap quote atomic."] pub absolute_fee_cap_quote_atomic: u128,
    #[doc = "Multiplier sensitivity ppm."] pub multiplier_sensitivity_ppm: u128,
    #[doc = "Damping threshold bps."] pub damping_threshold_bps: u16,
    #[doc = "Minimum multiplier ppm."] pub minimum_multiplier_ppm: u128,
    #[doc = "Cache fresh."] pub cache_fresh: Duration,
    #[doc = "Cache stale."] pub cache_stale: Duration,
    #[doc = "Cache capacity."] pub cache_capacity: usize,
    #[doc = "Circuit failure threshold."] pub circuit_failure_threshold: u32,
    #[doc = "Circuit reset."] pub circuit_reset: Duration,
    #[doc = "Estimate timeout."] pub estimate_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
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
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Estimate."] Estimate, #[doc = "Conversion."] Conversion, #[doc = "Circuit Open."] CircuitOpen, #[doc = "Arithmetic."] Arithmetic,
    #[doc = "Persistence."] Persistence, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Fee Error."] pub struct FeeError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl FeeError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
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
#[doc = "Order Side."] pub enum OrderSide { #[doc = "Buy."] Buy, #[doc = "Sell."] Sell, #[doc = "Other."] Other }
#[derive(Clone, Debug)]
#[doc = "Fee Check Request."] pub struct FeeCheckRequest {
    #[doc = "Network id."] pub network_id: String,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Side."] pub side: OrderSide,
    #[doc = "Amount atomic."] pub amount_atomic: u128,
    #[doc = "Expected value quote atomic."] pub expected_value_quote_atomic: u128,
}
#[derive(Clone, Debug)]
#[doc = "Fee Estimate."] pub struct FeeEstimate {
    #[doc = "Fee native atomic."] pub fee_native_atomic: u128,
    #[doc = "Price impact ppm."] pub price_impact_ppm: i64,
    #[doc = "Observed wall ms."] pub observed_wall_ms: u64,
}
#[doc = "Contract for fee estimator."] pub trait FeeEstimator: Send + Sync + 'static {
    #[doc = "Estimate."] fn estimate(&self, request: &FeeCheckRequest, timeout: Duration)
        -> Result<FeeEstimate, FeeError>;
}
#[doc = "Contract for native fee converter."] pub trait NativeFeeConverter: Send + Sync + 'static {
    #[doc = "Native to quote atomic."] fn native_to_quote_atomic(&self, network_id: &str, native_atomic: u128)
        -> Result<u128, FeeError>;
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), FeeError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Viability Reason."] pub enum ViabilityReason {
    #[doc = "Viable."] Viable,
    #[doc = "Fee Ceiling Exceeded."] FeeCeilingExceeded,
    #[doc = "Estimate Unavailable."] EstimateUnavailable,
    #[doc = "Circuit Open."] CircuitOpen,
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Shutting Down."] ShuttingDown,
}
#[derive(Clone, Debug)]
#[doc = "Viability Decision."] pub struct ViabilityDecision {
    #[doc = "Viable."] pub viable: bool,
    #[doc = "Reason."] pub reason: ViabilityReason,
    #[doc = "Fee native atomic."] pub fee_native_atomic: u128,
    #[doc = "Fee quote atomic."] pub fee_quote_atomic: u128,
    #[doc = "Maximum fee quote atomic."] pub maximum_fee_quote_atomic: u128,
    #[doc = "Price impact ppm."] pub price_impact_ppm: i64,
    #[doc = "Cached."] pub cached: bool,
    #[doc = "Stale."] pub stale: bool,
    #[doc = "Latency micros."] pub latency_micros: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Maximum fee bps."] maximum_fee_bps: u16, #[doc = "Absolute cap atomic."] absolute_cap_atomic: u128,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Checked."] Checked { #[doc = "Network id."] network_id: String, #[doc = "Asset id."] asset_id: String, #[doc = "Side."] side: OrderSide,
        #[doc = "Decision."] decision: ViabilityDecision, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Metrics."] metrics: FeeMetrics, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[derive(Clone, Debug, Default)]
#[doc = "Fee Metrics."] pub struct FeeMetrics {
    #[doc = "Checks."] pub checks: u64,
    #[doc = "Viable."] pub viable: u64,
    #[doc = "Rejected."] pub rejected: u64,
    #[doc = "Cache hits."] pub cache_hits: u64,
    #[doc = "Cache misses."] pub cache_misses: u64,
    #[doc = "Stale hits."] pub stale_hits: u64,
    #[doc = "Errors."] pub errors: u64,
    #[doc = "Last fee native atomic."] pub last_fee_native_atomic: u128,
    #[doc = "Last check micros."] pub last_check_micros: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Circuit State."] pub enum CircuitState { #[doc = "Closed."] Closed, #[doc = "Open."] Open, #[doc = "Half Open."] HalfOpen }
#[derive(Clone, Debug)]
#[doc = "Fee Status."] pub struct FeeStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Circuit state."] pub circuit_state: CircuitState,
    #[doc = "Metrics."] pub metrics: FeeMetrics,
    #[doc = "Cache entries."] pub cache_entries: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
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

#[doc = "Fee Viability Adapter."] pub struct FeeViabilityAdapter {
    estimator: Arc<dyn FeeEstimator>,
    converter: Arc<dyn NativeFeeConverter>,
    journal: Arc<dyn Journal>,
    policy: FeePolicy,
    state: Mutex<State>,
    started: Instant,
}
impl FeeViabilityAdapter {
    #[doc = "New."] pub fn new(estimator: Arc<dyn FeeEstimator>, converter: Arc<dyn NativeFeeConverter>,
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

    #[doc = "Evaluate."] pub fn evaluate(&self, request: &FeeCheckRequest) -> ViabilityDecision {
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

    #[doc = "Multiplier ppm."] pub fn multiplier_ppm(&self, request: &FeeCheckRequest) -> u128 {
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

    #[doc = "Status."] pub fn status(&self) -> FeeStatus {
        let mut state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        prune_cache(&mut state, self.policy.cache_stale);
        FeeStatus { component: "FeeViabilityAdapter", version: VERSION,
            healthy: !state.shutting_down && state.circuit.state != CircuitState::Open,
            shutting_down: state.shutting_down, circuit_state: state.circuit.state,
            metrics: state.metrics.clone(), cache_entries: state.cache.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), FeeError> {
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
