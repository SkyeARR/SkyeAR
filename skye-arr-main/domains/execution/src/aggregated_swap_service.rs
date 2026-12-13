//! Provider-neutral aggregated swap service.
//!
//! Coordinates order acquisition, transaction-signing, and managed execution behind
//! injected ports. It keeps secrets inside the signer, uses bounded unroutable-asset
//! cooldowns, distinguishes structural failures from retryable transport failures,
//! and records intent before external execution.
//!
//! Posture: Asks injected venues for a route. skye does not call it. A quoted route is not an executed swap and not a seal.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";

#[derive(Clone, Debug)]
#[doc = "Swap Policy."] pub struct SwapPolicy {
    #[doc = "Maximum attempts."] pub maximum_attempts: u32,
    #[doc = "Request timeout."] pub request_timeout: Duration,
    #[doc = "Execute timeout."] pub execute_timeout: Duration,
    #[doc = "Retry base."] pub retry_base: Duration,
    #[doc = "Retry cap."] pub retry_cap: Duration,
    #[doc = "Unroutable cooldown."] pub unroutable_cooldown: Duration,
    #[doc = "Cooldown capacity."] pub cooldown_capacity: usize,
    #[doc = "Maximum slippage bps."] pub maximum_slippage_bps: u16,
    #[doc = "Circuit failure threshold."] pub circuit_failure_threshold: u32,
    #[doc = "Circuit reset."] pub circuit_reset: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for SwapPolicy {
    fn default() -> Self {
        Self { maximum_attempts: 3,
            request_timeout: Duration::from_secs(15),
            execute_timeout: Duration::from_secs(20),
            retry_base: Duration::from_secs(1),
            retry_cap: Duration::from_secs(8),
            unroutable_cooldown: Duration::from_secs(5 * 60),
            cooldown_capacity: 4_096,
            maximum_slippage_bps: 5_000,
            circuit_failure_threshold: 3,
            circuit_reset: Duration::from_secs(30),
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256 }
    }
}
impl SwapPolicy {
    fn validate(mut self) -> Result<Self, SwapError> {
        if self.maximum_attempts == 0 || self.request_timeout.is_zero()
            || self.execute_timeout.is_zero() || self.retry_base.is_zero()
            || self.retry_cap.is_zero() || self.retry_base > self.retry_cap
            || self.unroutable_cooldown.is_zero() || self.circuit_failure_threshold == 0
            || self.circuit_reset.is_zero() || self.journal_timeout.is_zero() {
            return Err(SwapError::invalid("invalid aggregated-swap policy"));
        }
        self.maximum_attempts = self.maximum_attempts.clamp(1, 32);
        self.cooldown_capacity = self.cooldown_capacity.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Failure Class."] pub enum FailureClass {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Authentication."] Authentication, #[doc = "Rate Limited."] RateLimited, #[doc = "Unroutable."] Unroutable, #[doc = "Transport."] Transport,
    #[doc = "Signing."] Signing, #[doc = "Execution."] Execution, #[doc = "Circuit Open."] CircuitOpen, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Swap Error."] pub struct SwapError { #[doc = "Class."] pub class: FailureClass, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl SwapError {
    #[doc = "New."] pub fn new(class: FailureClass, message: impl Into<String>, retryable: bool) -> Self {
        Self { class, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(FailureClass::InvalidInput, message, false)
    }
}
impl fmt::Display for SwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.class, self.message)
    }
}
impl Error for SwapError {}

#[derive(Clone, Debug)]
#[doc = "Swap Request."] pub struct SwapRequest {
    #[doc = "Operation id."] pub operation_id: String,
    #[doc = "Input asset id."] pub input_asset_id: String,
    #[doc = "Output asset id."] pub output_asset_id: String,
    #[doc = "Amount atomic."] pub amount_atomic: u128,
    #[doc = "Slippage bps."] pub slippage_bps: u16,
    #[doc = "Taker id."] pub taker_id: String,
}
#[derive(Clone, Debug)]
#[doc = "Order Envelope."] pub struct OrderEnvelope {
    #[doc = "Order id."] pub order_id: String,
    #[doc = "Input asset id."] pub input_asset_id: String,
    #[doc = "Output asset id."] pub output_asset_id: String,
    #[doc = "Input amount atomic."] pub input_amount_atomic: u128,
    #[doc = "Expected output atomic."] pub expected_output_atomic: u128,
    #[doc = "Minimum output atomic."] pub minimum_output_atomic: u128,
    #[doc = "Price impact ppm."] pub price_impact_ppm: i64,
    #[doc = "Route count."] pub route_count: usize,
    #[doc = "Unsigned transaction."] pub unsigned_transaction: Vec<u8>,
    #[doc = "Provider metadata."] pub provider_metadata: HashMap<String, String>,
}
#[derive(Clone, Debug)]
#[doc = "Signed Transaction."] pub struct SignedTransaction {
    #[doc = "Bytes."] pub bytes: Vec<u8>,
    #[doc = "Signer id."] pub signer_id: String,
}
#[derive(Clone, Debug)]
#[doc = "Execution Receipt."] pub struct ExecutionReceipt {
    #[doc = "Transaction id."] pub transaction_id: String,
    #[doc = "Status."] pub status: String,
    #[doc = "Input amount atomic."] pub input_amount_atomic: u128,
    #[doc = "Output amount atomic."] pub output_amount_atomic: u128,
    #[doc = "Fee atomic."] pub fee_atomic: u128,
}
#[derive(Clone, Debug)]
#[doc = "Health Report."] pub struct HealthReport {
    #[doc = "Ok."] pub ok: bool,
    #[doc = "Provider status."] pub provider_status: Option<u16>,
    #[doc = "Latency ms."] pub latency_ms: u64,
    #[doc = "Detail."] pub detail: String,
}

#[doc = "Contract for order provider."] pub trait OrderProvider: Send + Sync + 'static {
    #[doc = "Order."] fn order(&self, request: &SwapRequest, timeout: Duration)
        -> Result<OrderEnvelope, SwapError>;
    #[doc = "Health check."] fn health_check(&self, timeout: Duration) -> Result<HealthReport, SwapError>;
}
#[doc = "Contract for transaction signer."] pub trait TransactionSigner: Send + Sync + 'static {
    #[doc = "Signer id."] fn signer_id(&self) -> Result<String, SwapError>;
    #[doc = "Sign."] fn sign(&self, request: &SwapRequest, order: &OrderEnvelope) -> Result<SignedTransaction, SwapError>;
}
#[doc = "Contract for managed executor."] pub trait ManagedExecutor: Send + Sync + 'static {
    #[doc = "Execute."] fn execute(&self, order: &OrderEnvelope, transaction: &SignedTransaction,
        timeout: Duration) -> Result<ExecutionReceipt, SwapError>;
}
#[doc = "Contract for sleeper."] pub trait Sleeper: Send + Sync + 'static { #[doc = "Sleeper."] fn sleep(&self, duration: Duration); }

#[derive(Clone, Debug, Default)]
#[doc = "Swap Stats."] pub struct SwapStats {
    #[doc = "Orders requested."] pub orders_requested: u64,
    #[doc = "Swaps attempted."] pub swaps_attempted: u64,
    #[doc = "Swaps succeeded."] pub swaps_succeeded: u64,
    #[doc = "Failed."] pub failed: u64,
    #[doc = "Cooled down."] pub cooled_down: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Signer id."] signer_id: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Order Received."] OrderReceived { #[doc = "Operation id."] operation_id: String, #[doc = "Order id."] order_id: String,
        #[doc = "Expected output atomic."] expected_output_atomic: u128, #[doc = "Route count."] route_count: usize,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Execution Intent."] ExecutionIntent { #[doc = "Operation id."] operation_id: String, #[doc = "Order id."] order_id: String,
        #[doc = "Signed transaction digest."] signed_transaction_digest: [u8; 32], #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Execution Completed."] ExecutionCompleted { #[doc = "Operation id."] operation_id: String, #[doc = "Receipt."] receipt: ExecutionReceipt,
        #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Execution Failed."] ExecutionFailed { #[doc = "Operation id."] operation_id: String, #[doc = "Class."] class: FailureClass,
        #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: SwapStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), SwapError>;
}
#[doc = "Contract for digest provider."] pub trait DigestProvider: Send + Sync + 'static {
    #[doc = "Digest."] fn digest(&self, domain: &'static str, bytes: &[u8]) -> [u8; 32];
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Circuit State."] pub enum CircuitState { #[doc = "Closed."] Closed, #[doc = "Open."] Open, #[doc = "Half Open."] HalfOpen }
struct CircuitBreaker {
    failures: u32,
    state: CircuitState,
    opened_at: Option<Instant>,
}
impl CircuitBreaker {
    fn new() -> Self { Self { failures: 0, state: CircuitState::Closed, opened_at: None } }
    fn permit(&mut self, policy: &SwapPolicy) -> Result<(), SwapError> {
        if self.state == CircuitState::Open {
            if self.opened_at.map(|time| time.elapsed() >= policy.circuit_reset).unwrap_or(false) {
                self.state = CircuitState::HalfOpen;
            } else {
                return Err(SwapError::new(FailureClass::CircuitOpen,
                    "swap provider circuit is open", true));
            }
        }
        Ok(())
    }
    fn success(&mut self) { self.failures = 0; self.state = CircuitState::Closed; self.opened_at = None; }
    fn failure(&mut self, policy: &SwapPolicy) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= policy.circuit_failure_threshold {
            self.state = CircuitState::Open;
            self.opened_at = Some(Instant::now());
        }
    }
}

struct Cooldowns {
    values: HashMap<String, Instant>,
    order: VecDeque<String>,
}
impl Cooldowns {
    fn contains(&mut self, asset_id: &str) -> bool {
        self.prune();
        self.values.get(asset_id).map(|expiry| *expiry > Instant::now()).unwrap_or(false)
    }
    fn insert(&mut self, asset_id: String, ttl: Duration, capacity: usize) {
        self.prune();
        if !self.values.contains_key(&asset_id) { self.order.push_back(asset_id.clone()); }
        self.values.insert(asset_id, Instant::now() + ttl);
        while self.values.len() > capacity {
            if let Some(oldest) = self.order.pop_front() { self.values.remove(&oldest); }
        }
    }
    fn prune(&mut self) {
        let now = Instant::now();
        self.values.retain(|_, expiry| *expiry > now);
        self.order.retain(|asset| self.values.contains_key(asset));
    }
}

#[derive(Clone, Debug)]
#[doc = "Swap Service Status."] pub struct SwapServiceStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Circuit state."] pub circuit_state: CircuitState,
    #[doc = "Cooldown assets."] pub cooldown_assets: usize,
    #[doc = "Stats."] pub stats: SwapStats,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}
struct State {
    circuit: CircuitBreaker,
    cooldowns: Cooldowns,
    stats: SwapStats,
    healthy: bool,
    shutting_down: bool,
    flush_result: Option<Result<(), SwapError>>,
}

#[doc = "Aggregated Swap Service."] pub struct AggregatedSwapService {
    provider: Arc<dyn OrderProvider>,
    signer: Arc<dyn TransactionSigner>,
    executor: Arc<dyn ManagedExecutor>,
    sleeper: Arc<dyn Sleeper>,
    journal: Arc<dyn Journal>,
    digest: Arc<dyn DigestProvider>,
    policy: SwapPolicy,
    state: Mutex<State>,
    started: Instant,
}
impl AggregatedSwapService {
    #[doc = "New."] pub fn new(provider: Arc<dyn OrderProvider>, signer: Arc<dyn TransactionSigner>,
        executor: Arc<dyn ManagedExecutor>, sleeper: Arc<dyn Sleeper>,
        journal: Arc<dyn Journal>, digest: Arc<dyn DigestProvider>,
        policy: SwapPolicy) -> Result<Self, SwapError> {
        let policy = policy.validate()?;
        let signer_id = validated(&signer.signer_id()?, policy.max_identifier_len)?;
        let service = Self { provider, signer, executor, sleeper, journal, digest, policy,
            state: Mutex::new(State { circuit: CircuitBreaker::new(),
                cooldowns: Cooldowns { values: HashMap::new(), order: VecDeque::new() },
                stats: SwapStats::default(), healthy: true, shutting_down: false,
                flush_result: None }), started: Instant::now() };
        service.journal.append(&JournalEvent::Initialized { signer_id,
            wall_ms: unix_ms(), mono_ms: millis(service.started.elapsed()) },
            service.policy.journal_timeout)?;
        Ok(service)
    }

    #[doc = "Health check."] pub fn health_check(&self) -> Result<HealthReport, SwapError> {
        self.ensure_running()?;
        self.provider.health_check(self.policy.request_timeout)
    }

    #[doc = "Execute swap."] pub fn execute_swap(&self, request: SwapRequest)
        -> Result<ExecutionReceipt, SwapError> {
        self.ensure_running()?;
        validate_request(&request, &self.policy)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.cooldowns.contains(&request.input_asset_id) {
                state.stats.cooled_down = state.stats.cooled_down.saturating_add(1);
                return Err(SwapError::new(FailureClass::Unroutable,
                    "input asset is in unroutable cooldown", false));
            }
            state.circuit.permit(&self.policy)?;
            state.stats.swaps_attempted = state.stats.swaps_attempted.saturating_add(1);
        }
        let started = Instant::now();
        match self.execute_inner(&request) {
            Ok(receipt) => {
                let mut state = self.state.lock().map_err(poison)?;
                state.circuit.success();
                state.stats.swaps_succeeded = state.stats.swaps_succeeded.saturating_add(1);
                drop(state);
                self.journal.append(&JournalEvent::ExecutionCompleted {
                    operation_id: request.operation_id, receipt: receipt.clone(),
                    latency_ms: millis(started.elapsed()), wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)?;
                Ok(receipt)
            }
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                state.stats.failed = state.stats.failed.saturating_add(1);
                if error.class == FailureClass::Unroutable {
                    state.cooldowns.insert(request.input_asset_id.clone(),
                        self.policy.unroutable_cooldown, self.policy.cooldown_capacity);
                } else if error.retryable {
                    state.circuit.failure(&self.policy);
                }
                drop(state);
                let _ = self.journal.append(&JournalEvent::ExecutionFailed {
                    operation_id: request.operation_id, class: error.class,
                    latency_ms: millis(started.elapsed()), wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
                Err(error)
            }
        }
    }

    fn execute_inner(&self, request: &SwapRequest) -> Result<ExecutionReceipt, SwapError> {
        let order = self.request_order_with_retry(request)?;
        self.journal.append(&JournalEvent::OrderReceived {
            operation_id: request.operation_id.clone(), order_id: order.order_id.clone(),
            expected_output_atomic: order.expected_output_atomic,
            route_count: order.route_count, wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)?;
        let signed = self.signer.sign(request, &order)?;
        if signed.bytes.is_empty() {
            return Err(SwapError::new(FailureClass::Signing,
                "signer returned an empty transaction", false));
        }
        let tx_digest = self.digest.digest("aggregated-swap-signed-transaction-v1", &signed.bytes);
        self.journal.append(&JournalEvent::ExecutionIntent {
            operation_id: request.operation_id.clone(), order_id: order.order_id.clone(),
            signed_transaction_digest: tx_digest, wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)?;
        self.executor.execute(&order, &signed, self.policy.execute_timeout)
    }

    fn request_order_with_retry(&self, request: &SwapRequest)
        -> Result<OrderEnvelope, SwapError> {
        let mut last_error = None;
        for attempt in 0..self.policy.maximum_attempts {
            {
                let mut state = self.state.lock().map_err(poison)?;
                state.stats.orders_requested = state.stats.orders_requested.saturating_add(1);
            }
            match self.provider.order(request, self.policy.request_timeout) {
                Ok(order) => { validate_order(&order, request, &self.policy)?; return Ok(order); }
                Err(error) if matches!(error.class,
                    FailureClass::Authentication | FailureClass::Unroutable
                    | FailureClass::InvalidInput) => return Err(error),
                Err(error) => {
                    let retry = error.retryable && attempt + 1 < self.policy.maximum_attempts;
                    last_error = Some(error);
                    if retry { self.sleeper.sleep(retry_backoff(&self.policy, attempt)); }
                    else { break; }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| SwapError::new(FailureClass::Transport,
            "order provider exhausted retries", true)))
    }

    #[doc = "Reset circuit."] pub fn reset_circuit(&self) -> Result<(), SwapError> {
        self.ensure_running()?;
        self.state.lock().map_err(poison)?.circuit = CircuitBreaker::new();
        Ok(())
    }
    #[doc = "Status."] pub fn status(&self) -> SwapServiceStatus {
        let mut state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        state.cooldowns.prune();
        SwapServiceStatus { component: "AggregatedSwapService", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            circuit_state: state.circuit.state,
            cooldown_assets: state.cooldowns.values.len(), stats: state.stats.clone(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    #[doc = "Flush."] pub fn flush(&self) -> Result<(), SwapError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        state.shutting_down = true;
        let stats = state.stats.clone();
        drop(state);
        let result = self.journal.append(&JournalEvent::Flushed { stats,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout);
        let mut state = self.state.lock().map_err(poison)?;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        result
    }
    fn ensure_running(&self) -> Result<(), SwapError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(SwapError::new(FailureClass::ShuttingDown,
                "aggregated swap service is shut down", false))
        } else { Ok(()) }
    }
}

fn validate_request(request: &SwapRequest, policy: &SwapPolicy) -> Result<(), SwapError> {
    validated(&request.operation_id, policy.max_identifier_len)?;
    validated(&request.input_asset_id, policy.max_identifier_len)?;
    validated(&request.output_asset_id, policy.max_identifier_len)?;
    validated(&request.taker_id, policy.max_identifier_len)?;
    if request.input_asset_id == request.output_asset_id || request.amount_atomic == 0
        || request.slippage_bps > policy.maximum_slippage_bps {
        Err(SwapError::invalid("swap request failed validation"))
    } else { Ok(()) }
}
fn validate_order(order: &OrderEnvelope, request: &SwapRequest, policy: &SwapPolicy)
    -> Result<(), SwapError> {
    validated(&order.order_id, policy.max_identifier_len)?;
    let floor = slippage_floor(order.expected_output_atomic, request.slippage_bps)?;
    let bound = authorized_transaction(request, order);
    if order.input_asset_id != request.input_asset_id
        || order.output_asset_id != request.output_asset_id
        || order.input_amount_atomic != request.amount_atomic
        || order.expected_output_atomic == 0
        || order.minimum_output_atomic == 0
        || order.minimum_output_atomic < floor
        || order.minimum_output_atomic > order.expected_output_atomic
        || order.unsigned_transaction != bound {
        Err(SwapError::new(FailureClass::Execution,
            "order response failed consistency validation", false))
    } else { Ok(()) }
}
fn slippage_floor(expected: u128, slippage_bps: u16) -> Result<u128, SwapError> {
    let kept = 10_000u128.checked_sub(u128::from(slippage_bps))
        .ok_or_else(|| SwapError::invalid("slippage exceeds 10000 bps"))?;
    expected.checked_mul(kept).and_then(|value| value.checked_div(10_000))
        .ok_or_else(|| SwapError::new(FailureClass::Execution, "slippage floor overflow", false))
}
fn authorized_transaction(request: &SwapRequest, order: &OrderEnvelope) -> Vec<u8> {
    let mut out = b"skye-swap-authorized-v1".to_vec();
    for part in [
        request.operation_id.as_bytes(),
        request.taker_id.as_bytes(),
        request.input_asset_id.as_bytes(),
        request.output_asset_id.as_bytes(),
        order.order_id.as_bytes(),
    ] {
        let len = u32::try_from(part.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&part[..len as usize]);
    }
    out.extend_from_slice(&request.amount_atomic.to_be_bytes());
    out.extend_from_slice(&order.expected_output_atomic.to_be_bytes());
    out.extend_from_slice(&order.minimum_output_atomic.to_be_bytes());
    out.extend_from_slice(&request.slippage_bps.to_be_bytes());
    out
}
fn retry_backoff(policy: &SwapPolicy, attempt: u32) -> Duration {
    let multiplier = 1u32.checked_shl(attempt.min(31)).unwrap_or(u32::MAX);
    policy.retry_base.checked_mul(multiplier)
        .unwrap_or(policy.retry_cap).min(policy.retry_cap)
}
fn validated(value: &str, max: usize) -> Result<String, SwapError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(SwapError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> SwapError {
    SwapError::new(FailureClass::Poisoned, "aggregated-swap lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> SwapRequest {
        SwapRequest { operation_id: "op".into(), input_asset_id: "in".into(),
            output_asset_id: "out".into(), amount_atomic: 1_000,
            slippage_bps: 100, taker_id: "taker".into() }
    }
    fn order(minimum: u128, tx: Vec<u8>) -> OrderEnvelope {
        OrderEnvelope { order_id: "ord".into(), input_asset_id: "in".into(),
            output_asset_id: "out".into(), input_amount_atomic: 1_000,
            expected_output_atomic: 10_000, minimum_output_atomic: minimum,
            price_impact_ppm: 0, route_count: 1, unsigned_transaction: tx,
            provider_metadata: HashMap::new() }
    }

    #[test]
    fn zero_or_unbound_output_is_rejected_and_the_canonical_tx_is_accepted() {
        let policy = SwapPolicy::default();
        let request = request();
        assert!(validate_order(&order(0, vec![1]), &request, &policy).is_err());
        let floor = slippage_floor(10_000, 100).unwrap();
        assert_eq!(floor, 9_900);
        let mut bound = order(floor, Vec::new());
        bound.unsigned_transaction = authorized_transaction(&request, &bound);
        assert!(validate_order(&bound, &request, &policy).is_ok());
        bound.unsigned_transaction = b"attacker-transfer".to_vec();
        assert!(validate_order(&bound, &request, &policy).is_err());
    }
}
