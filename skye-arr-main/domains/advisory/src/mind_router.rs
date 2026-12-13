//! Provider-agnostic Rust rewrite of `core/mind-router.js`.
//!
//! No vendor, runtime, transport, endpoint shape, or model family is hardcoded.
//! Providers implement `InferenceProvider`; intent policy and model identifiers are
//! configuration data. The router owns bounded concurrency, cancellation, circuit
//! state, response normalization, statistics, evidence, and terminal shutdown.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use port_model::{
    CancellationToken, ErrorKind, InferenceProvider, InferenceRequest, Intent, MindError,
    ProviderResponse,
};

pub const VERSION: &str = "2.0-universal";

#[derive(Clone, Debug)]
pub struct IntentPolicy {
    pub model_identifier: String,
    pub timeout: Duration,
    pub temperature_milli: u16,
    pub max_output_tokens: u32,
}
#[derive(Clone, Debug)]
pub struct RouterConfig {
    pub policies: BTreeMap<Intent, IntentPolicy>,
    pub max_in_flight: usize,
    pub max_queue: usize,
    pub receipt_capacity: usize,
    pub emergency_capacity: usize,
    pub journal_timeout: Duration,
    pub max_prompt_bytes: usize,
    pub max_response_bytes: usize,
    pub max_identifier_len: usize,
}
impl RouterConfig {
    fn validate(mut self) -> Result<Self, MindError> {
        if self.policies.is_empty() || self.journal_timeout.is_zero() {
            return Err(MindError::invalid("router policies and timeout are required"));
        }
        self.max_in_flight = self.max_in_flight.clamp(1, 1_024);
        self.max_queue = self.max_queue.clamp(1, 100_000);
        self.receipt_capacity = self.receipt_capacity.clamp(1, 100_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_prompt_bytes = self.max_prompt_bytes.clamp(1, 16 * 1024 * 1024);
        self.max_response_bytes = self.max_response_bytes.clamp(1, 64 * 1024 * 1024);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        for policy in self.policies.values() {
            validate_identifier(&policy.model_identifier, self.max_identifier_len)?;
            if policy.timeout.is_zero() || policy.temperature_milli > 2_000
                || policy.max_output_tokens == 0 {
                return Err(MindError::invalid("invalid intent policy"));
            }
        }
        Ok(self)
    }
}

pub trait CryptographicHasher: Send + Sync + 'static {
    fn digest_hex(&self, payload: &[u8]) -> Result<String, MindError>;
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    RouterInitialized { provider_kind: String, wall_ms: u64 },
    InferenceCompleted { intent: Intent, model_identifier: String, latency_ms: u64,
        correlation_id: Option<String>, receipt_root: String, wall_ms: u64 },
    InferenceFailed { intent: Intent, model_identifier: String, error_kind: ErrorKind,
        correlation_id: Option<String>, wall_ms: u64 },
    Flushed { in_flight: usize, queued: usize, wall_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), MindError>;
    fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration) -> Result<(), MindError>;
}

#[derive(Clone, Debug)]
pub struct InferenceResult {
    pub text: String,
    pub intent: Intent,
    pub model_identifier: String,
    pub provider_kind: String,
    pub latency_ms: u64,
    pub correlation_id: Option<String>,
    pub receipt_root: String,
}
#[derive(Clone, Debug, Default)]
pub struct IntentStats {
    pub total: u64, pub success: u64, pub cancelled: u64, pub failed: u64,
    pub mean_latency_ms: f64, pub latency_samples: u64,
}
#[derive(Clone, Debug)]
pub struct RouterStatus {
    pub component: &'static str, pub version: &'static str, pub provider_kind: String,
    pub healthy: bool, pub shutting_down: bool, pub in_flight: usize,
    pub queued: usize, pub receipt_root: String, pub per_intent: BTreeMap<Intent, IntentStats>,
    pub uptime_ms: u64, pub wall_ms: u64,
}

struct State {
    in_flight: usize,
    queued: VecDeque<InferenceRequest>,
    stats: BTreeMap<Intent, IntentStats>,
    receipt_root: String,
    receipts: VecDeque<u64>,
    emergency: VecDeque<JournalEvent>,
    consecutive_failures: u32,
    circuit_open_until: Option<Instant>,
    healthy: bool,
    shutting_down: bool,
    flushed: bool,
}

pub struct MindRouter<P: InferenceProvider, H: CryptographicHasher, J: Journal> {
    provider: Arc<P>, hasher: Arc<H>, journal: Arc<J>, config: RouterConfig,
    state: Mutex<State>, cv: Condvar, started: Instant,
}
impl<P: InferenceProvider, H: CryptographicHasher, J: Journal> MindRouter<P, H, J> {
    pub fn new(provider: Arc<P>, hasher: Arc<H>, journal: Arc<J>,
        config: RouterConfig) -> Result<Self, MindError> {
        let config = config.validate()?;
        let mut stats = BTreeMap::new();
        for intent in config.policies.keys() { stats.insert(intent.clone(), IntentStats::default()); }
        let router = Self { provider, hasher, journal, config,
            state: Mutex::new(State { in_flight: 0, queued: VecDeque::new(), stats,
                receipt_root: "0".repeat(64), receipts: VecDeque::new(),
                emergency: VecDeque::new(), consecutive_failures: 0,
                circuit_open_until: None, healthy: true, shutting_down: false, flushed: false }),
            cv: Condvar::new(), started: Instant::now() };
        router.provider.ready(router.config.journal_timeout)?;
        router.journal_first(JournalEvent::RouterInitialized {
            provider_kind: router.provider.provider_kind().to_owned(), wall_ms: unix_ms() })?;
        Ok(router)
    }

    pub fn call(&self, intent: Intent, prompt: String, correlation_id: Option<String>,
        cancellation: CancellationToken) -> Result<InferenceResult, MindError> {
        if prompt.is_empty() || prompt.len() > self.config.max_prompt_bytes {
            return Err(MindError::invalid("prompt size is invalid"));
        }
        let policy = self.config.policies.get(&intent).cloned()
            .ok_or_else(|| MindError::invalid("intent has no configured policy"))?;
        let correlation_id = correlation_id.map(|value| validated(value, self.config.max_identifier_len)).transpose()?;
        let request = InferenceRequest { intent: intent.clone(), model_identifier: policy.model_identifier.clone(),
            prompt, temperature_milli: policy.temperature_milli,
            max_output_tokens: policy.max_output_tokens, correlation_id: correlation_id.clone() };
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.shutting_down { return Err(MindError::new(ErrorKind::ShuttingDown, "router is shut down", false)); }
            if state.circuit_open_until.map(|until| until > Instant::now()).unwrap_or(false) {
                return Err(MindError::new(ErrorKind::CircuitOpen, "inference circuit is open", true));
            }
            while state.in_flight >= self.config.max_in_flight {
                if state.queued.len() >= self.config.max_queue {
                    return Err(MindError::new(ErrorKind::Capacity, "inference queue is full", true));
                }
                state.queued.push_back(request.clone());
                state = self.cv.wait(state).map_err(poison)?;
                if cancellation.is_cancelled() {
                    state.stats.entry(intent.clone()).or_default().cancelled += 1;
                    return Err(MindError::new(ErrorKind::Cancelled, "request cancelled while queued", true));
                }
            }
            state.in_flight += 1;
            state.stats.entry(intent.clone()).or_default().total += 1;
        }
        let started = Instant::now();
        let generated = self.provider.generate(&request, policy.timeout, &cancellation);
        let latency = millis(started.elapsed());
        let mut state = self.state.lock().map_err(poison)?;
        state.in_flight = state.in_flight.saturating_sub(1);
        state.queued.pop_front();
        self.cv.notify_all();
        match generated {
            Ok(response) => {
                if response.text.len() > self.config.max_response_bytes {
                    return Err(MindError::new(ErrorKind::Capacity, "provider response is too large", false));
                }
                let root = fold_receipt(&*self.hasher, &state.receipt_root, &intent,
                    &policy.model_identifier, &response.text, correlation_id.as_deref())?;
                state.receipt_root = root.clone();
                if state.receipts.len() == self.config.receipt_capacity { state.receipts.pop_front(); }
                state.receipts.push_back(latency);
                let stats = state.stats.entry(intent.clone()).or_default();
                stats.success += 1; stats.latency_samples += 1;
                stats.mean_latency_ms += (latency as f64 - stats.mean_latency_ms) / stats.latency_samples as f64;
                state.consecutive_failures = 0; state.healthy = true;
                drop(state);
                self.journal_first(JournalEvent::InferenceCompleted { intent: intent.clone(),
                    model_identifier: policy.model_identifier.clone(), latency_ms: latency,
                    correlation_id: correlation_id.clone(), receipt_root: root.clone(), wall_ms: unix_ms() })?;
                Ok(InferenceResult { text: response.text, intent,
                    model_identifier: policy.model_identifier,
                    provider_kind: self.provider.provider_kind().to_owned(), latency_ms: latency,
                    correlation_id, receipt_root: root })
            }
            Err(error) => {
                state.stats.entry(intent.clone()).or_default().failed += 1;
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                if state.consecutive_failures >= 4 {
                    state.circuit_open_until = Some(Instant::now() + Duration::from_secs(60));
                    state.healthy = false;
                }
                drop(state);
                let _ = self.journal_first(JournalEvent::InferenceFailed { intent,
                    model_identifier: policy.model_identifier, error_kind: error.kind,
                    correlation_id, wall_ms: unix_ms() });
                Err(error)
            }
        }
    }

    pub fn status(&self) -> RouterStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RouterStatus { component: "MindRouter", version: VERSION,
            provider_kind: self.provider.provider_kind().to_owned(),
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, in_flight: state.in_flight,
            queued: state.queued.len(), receipt_root: state.receipt_root.clone(),
            per_intent: state.stats.clone(), uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), MindError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.flushed { return Ok(()); }
        state.shutting_down = true;
        while state.in_flight > 0 { state = self.cv.wait(state).map_err(poison)?; }
        let batch: Vec<_> = state.emergency.iter().cloned().collect();
        let queued = state.queued.len();
        drop(state);
        if !batch.is_empty() { self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?; }
        self.journal.log(&JournalEvent::Flushed { in_flight: 0, queued, wall_ms: unix_ms() },
            self.config.journal_timeout)?;
        let mut state = self.state.lock().map_err(poison)?;
        state.emergency.clear(); state.flushed = true; Ok(())
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), MindError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(MindError::new(ErrorKind::Capacity, "emergency journal full", false));
                }
                state.emergency.push_back(event); Err(error)
            }
        }
    }
}

fn fold_receipt<H: CryptographicHasher>(hasher: &H, root: &str, intent: &Intent,
    model: &str, text: &str, correlation: Option<&str>) -> Result<String, MindError> {
    let mut payload = Vec::new();
    append(&mut payload, root.as_bytes())?;
    append(&mut payload, format!("{intent:?}").as_bytes())?;
    append(&mut payload, model.as_bytes())?;
    append(&mut payload, text.as_bytes())?;
    append(&mut payload, correlation.unwrap_or("").as_bytes())?;
    hasher.digest_hex(&payload)
}
fn append(out: &mut Vec<u8>, value: &[u8]) -> Result<(), MindError> {
    let len = u32::try_from(value.len()).map_err(|_| MindError::new(ErrorKind::Capacity, "receipt field too large", false))?;
    out.extend_from_slice(&len.to_le_bytes()); out.extend_from_slice(value); Ok(())
}
fn validate_identifier(value: &str, max: usize) -> Result<(), MindError> { validated(value.to_owned(), max).map(|_| ()) }
fn validated(value: String, max: usize) -> Result<String, MindError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(MindError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize { let mut n=max.min(value.len()); while !value.is_char_boundary(n){n-=1;} n }
fn poison<T>(_e: std::sync::PoisonError<T>) -> MindError { MindError::new(ErrorKind::Poisoned, "mind-router lock poisoned", false) }
fn millis(d: Duration) -> u64 { u64::try_from(d.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod halt_tests {
    use super::*;
    use port_model::{CancellationToken, InferenceProvider, InferenceRequest, Intent, MindError, ProviderResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Provider(AtomicUsize);
    impl InferenceProvider for Provider {
        fn provider_kind(&self) -> &'static str { "test" }
        fn ready(&self, _timeout: Duration) -> Result<(), MindError> { Ok(()) }
        fn generate(&self, _request: &InferenceRequest, _timeout: Duration, _cancellation: &CancellationToken)
            -> Result<ProviderResponse, MindError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(MindError::invalid("must not generate"))
        }
    }
    struct Hash;
    impl CryptographicHasher for Hash {
        fn digest_hex(&self, _payload: &[u8]) -> Result<String, MindError> { Ok("ab".repeat(32)) }
    }
    struct Quiet;
    impl Journal for Quiet {
        fn log(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), MindError> { Ok(()) }
        fn persist_emergency_atomic(&self, _events: &[JournalEvent], _timeout: Duration) -> Result<(), MindError> { Ok(()) }
    }

    #[test]
    fn an_empty_prompt_does_not_call_the_provider() {
        let provider = Arc::new(Provider(AtomicUsize::new(0)));
        let mut policies = BTreeMap::new();
        policies.insert(Intent::Assess, IntentPolicy {
            model_identifier: "observer".into(),
            timeout: Duration::from_secs(1),
            temperature_milli: 0,
            max_output_tokens: 16,
        });
        let router = match MindRouter::new(
            Arc::clone(&provider), Arc::new(Hash), Arc::new(Quiet),
            RouterConfig {
                policies, max_in_flight: 1, max_queue: 1, receipt_capacity: 4,
                emergency_capacity: 4, journal_timeout: Duration::from_secs(1),
                max_prompt_bytes: 1024, max_response_bytes: 1024, max_identifier_len: 64,
            },
        ) {
            Ok(router) => router,
            Err(_) => unreachable!("router must construct"),
        };
        assert!(router.call(Intent::Assess, String::new(), None, CancellationToken::default()).is_err());
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    }
}
