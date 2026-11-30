//! Advisory-only abductive hypothesis engine.
//!
//! Generates bounded causal explanations through an injected inference router.
//! Hypotheses are journaled before becoming visible. The engine never authorizes
//! execution and returns no hypotheses when inference, parsing, or journaling fails.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.0-rust";
pub const PPM_SCALE: u32 = 1_000_000;

#[derive(Clone, Debug)]
pub struct HypothesisPolicy {
    pub maximum_hypotheses: usize,
    pub maximum_hypotheses_per_response: usize,
    pub maximum_evidence_items: usize,
    pub maximum_prompt_bytes: usize,
    pub maximum_response_bytes: usize,
    pub maximum_output_tokens: u32,
    pub temperature_ppm: u32,
    pub inference_timeout: Duration,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
    pub max_text_len: usize,
}
impl Default for HypothesisPolicy {
    fn default() -> Self {
        Self { maximum_hypotheses: 10, maximum_hypotheses_per_response: 3,
            maximum_evidence_items: 5, maximum_prompt_bytes: 32_768,
            maximum_response_bytes: 64_000, maximum_output_tokens: 400,
            temperature_ppm: 200_000, inference_timeout: Duration::from_secs(30),
            journal_timeout: Duration::from_secs(2), max_identifier_len: 256,
            max_text_len: 2_048 }
    }
}
impl HypothesisPolicy {
    fn validate(mut self) -> Result<Self, HypothesisError> {
        if self.maximum_hypotheses == 0 || self.maximum_hypotheses_per_response == 0
            || self.maximum_evidence_items == 0 || self.maximum_prompt_bytes == 0
            || self.maximum_response_bytes == 0 || self.maximum_output_tokens == 0
            || self.temperature_ppm > PPM_SCALE || self.inference_timeout.is_zero()
            || self.journal_timeout.is_zero() {
            return Err(HypothesisError::invalid("invalid abductive-engine policy"));
        }
        self.maximum_hypotheses = self.maximum_hypotheses.clamp(1, 100_000);
        self.maximum_hypotheses_per_response = self.maximum_hypotheses_per_response.clamp(1, 100);
        self.maximum_evidence_items = self.maximum_evidence_items.clamp(1, 100);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        self.max_text_len = self.max_text_len.clamp(16, 64_000);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, Inference, Parse, Persistence, Capacity, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct HypothesisError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl HypothesisError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for HypothesisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for HypothesisError {}

#[derive(Clone, Debug)]
pub struct TriggerEvent {
    pub event_type: String,
    pub correlation_id: Option<String>,
    pub details: BTreeMap<String, String>,
}
#[derive(Clone, Debug)]
pub struct RegimeContext {
    pub regime: String,
    pub pressure_ppm: u32,
}
pub trait RegimeContextSource: Send + Sync + 'static {
    fn context(&self) -> Result<RegimeContext, HypothesisError>;
}
#[derive(Clone, Debug)]
pub struct InferenceRequest {
    pub route: String,
    pub prompt: String,
    pub temperature_ppm: u32,
    pub maximum_output_tokens: u32,
    pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct InferenceResponse { pub text: String }
pub trait InferenceRouter: Send + Sync + 'static {
    fn invoke(&self, request: &InferenceRequest, timeout: Duration)
        -> Result<InferenceResponse, HypothesisError>;
}
#[derive(Clone, Debug)]
pub struct ParsedHypothesis {
    pub cause: String,
    pub confidence_ppm: u32,
    pub evidence: Vec<String>,
}
pub trait HypothesisParser: Send + Sync + 'static {
    fn parse(&self, text: &str, maximum_items: usize)
        -> Result<Vec<ParsedHypothesis>, HypothesisError>;
}

#[derive(Clone, Debug)]
pub struct Hypothesis {
    pub id: String,
    pub cause: String,
    pub confidence_ppm: u32,
    pub evidence: Vec<String>,
    pub trigger: String,
    pub wall_ms: u64,
    pub mono_ms: u64,
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { wall_ms: u64, mono_ms: u64 },
    HypothesesGenerated { trigger: String, hypotheses: Vec<Hypothesis>,
        wall_ms: u64, mono_ms: u64 },
    GenerationFailed { trigger: String, stage: String, detail: String,
        wall_ms: u64, mono_ms: u64 },
    Flushed { hypotheses_stored: usize, total_generated: u64,
        wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), HypothesisError>;
}
#[derive(Clone, Debug)]
pub struct EngineStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub advisory_only: bool,
    pub busy: bool,
    pub shutting_down: bool,
    pub hypotheses_stored: usize,
    pub total_generated: u64,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    hypotheses: VecDeque<Hypothesis>,
    next_id: u64,
    total_generated: u64,
    busy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), HypothesisError>>,
}

pub struct AbductiveHypothesisEngine {
    router: Arc<dyn InferenceRouter>,
    parser: Arc<dyn HypothesisParser>,
    regime: Option<Arc<dyn RegimeContextSource>>,
    journal: Arc<dyn Journal>,
    policy: HypothesisPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl AbductiveHypothesisEngine {
    pub fn new(router: Arc<dyn InferenceRouter>, parser: Arc<dyn HypothesisParser>,
        regime: Option<Arc<dyn RegimeContextSource>>, journal: Arc<dyn Journal>,
        policy: HypothesisPolicy) -> Result<Self, HypothesisError> {
        let policy = policy.validate()?;
        let engine = Self { router, parser, regime, journal, policy: policy.clone(),
            state: Mutex::new(State { hypotheses: VecDeque::with_capacity(policy.maximum_hypotheses),
                next_id: 0, total_generated: 0, busy: false, shutting_down: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() };
        engine.journal.append(&JournalEvent::Initialized { wall_ms: unix_ms(),
            mono_ms: millis(engine.started.elapsed()) }, engine.policy.journal_timeout)?;
        Ok(engine)
    }

    /// Advisory only. Callers must still pass every action through the safety gate.
    pub fn generate_hypotheses(&self, trigger: &TriggerEvent,
        extra_context: &BTreeMap<String,String>) -> Vec<Hypothesis> {
        if validate_trigger(trigger, &self.policy).is_err() { return Vec::new(); }
        {
            let mut state = match self.state.lock() { Ok(value) => value, Err(_) => return Vec::new() };
            if state.shutting_down || state.busy { return Vec::new(); }
            state.busy = true;
        }
        let _guard = BusyGuard { state: &self.state, cv: &self.state_cv };
        match self.generate_inner(trigger, extra_context) {
            Ok(value) => value,
            Err(error) => {
                let _ = self.journal.append(&JournalEvent::GenerationFailed {
                    trigger: trigger.event_type.clone(), stage: format!("{:?}", error.kind),
                    detail: error.message, wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
                Vec::new()
            }
        }
    }

    fn generate_inner(&self, trigger: &TriggerEvent,
        extra_context: &BTreeMap<String,String>) -> Result<Vec<Hypothesis>, HypothesisError> {
        let regime = self.regime.as_ref().and_then(|source| source.context().ok())
            .unwrap_or(RegimeContext { regime: "NEUTRAL".into(), pressure_ppm: 500_000 });
        let prompt = build_prompt(trigger, extra_context, &regime, self.policy.maximum_prompt_bytes)?;
        let response = self.router.invoke(&InferenceRequest { route: "ADAPTIVE".into(),
            prompt, temperature_ppm: self.policy.temperature_ppm,
            maximum_output_tokens: self.policy.maximum_output_tokens,
            correlation_id: trigger.correlation_id.clone() }, self.policy.inference_timeout)?;
        if response.text.len() > self.policy.maximum_response_bytes {
            return Err(HypothesisError::new(ErrorKind::Parse,
                "inference response exceeds configured size", false));
        }
        let parsed = self.parser.parse(&response.text,
            self.policy.maximum_hypotheses_per_response)?;
        if parsed.is_empty() { return Ok(Vec::new()); }
        let now = unix_ms();
        let mono = millis(self.started.elapsed());
        let mut state = self.state.lock().map_err(poison)?;
        let mut hypotheses = Vec::new();
        for item in parsed.into_iter().take(self.policy.maximum_hypotheses_per_response) {
            let cause = validated_text(&item.cause, self.policy.max_text_len)?;
            let evidence = item.evidence.into_iter().take(self.policy.maximum_evidence_items)
                .filter_map(|value| validated_text(&value, self.policy.max_text_len).ok()).collect();
            let id = format!("hypo_{}", state.next_id);
            state.next_id = state.next_id.saturating_add(1);
            hypotheses.push(Hypothesis { id, cause,
                confidence_ppm: item.confidence_ppm.min(PPM_SCALE), evidence,
                trigger: trigger.event_type.clone(), wall_ms: now, mono_ms: mono });
        }
        drop(state);
        // Journal first: hypotheses become visible only after durable evidence succeeds.
        self.journal.append(&JournalEvent::HypothesesGenerated {
            trigger: trigger.event_type.clone(), hypotheses: hypotheses.clone(),
            wall_ms: now, mono_ms: mono }, self.policy.journal_timeout)?;
        let mut state = self.state.lock().map_err(poison)?;
        for hypothesis in &hypotheses {
            state.hypotheses.push_back(hypothesis.clone());
            while state.hypotheses.len() > self.policy.maximum_hypotheses {
                state.hypotheses.pop_front();
            }
        }
        state.total_generated = state.total_generated
            .saturating_add(u64::try_from(hypotheses.len()).unwrap_or(u64::MAX));
        Ok(hypotheses)
    }

    pub fn recent_hypotheses(&self, limit: usize) -> Vec<Hypothesis> {
        self.state.lock().map(|state| state.hypotheses.iter().rev()
            .take(limit).cloned().collect()).unwrap_or_default()
    }
    pub fn hypotheses_by_trigger(&self, trigger: &str) -> Vec<Hypothesis> {
        self.state.lock().map(|state| state.hypotheses.iter()
            .filter(|value| value.trigger == trigger).cloned().collect()).unwrap_or_default()
    }
    pub fn status(&self) -> EngineStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        EngineStatus { component: "AbductiveHypothesisEngine", version: VERSION,
            healthy: !state.shutting_down, advisory_only: true, busy: state.busy,
            shutting_down: state.shutting_down,
            hypotheses_stored: state.hypotheses.len(), total_generated: state.total_generated,
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    pub fn flush(&self) -> Result<(), HypothesisError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true; state.flush_in_progress = true;
        while state.busy { state = self.state_cv.wait(state).map_err(poison)?; }
        let count = state.hypotheses.len(); let total = state.total_generated; drop(state);
        let result = self.journal.append(&JournalEvent::Flushed {
            hypotheses_stored: count, total_generated: total,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout);
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false; state.flush_result = Some(result.clone());
        self.flush_cv.notify_all(); result
    }
}

struct BusyGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() { state.busy = false; self.cv.notify_all(); }
    }
}
fn build_prompt(trigger: &TriggerEvent, extra: &BTreeMap<String,String>, regime: &RegimeContext,
    maximum_bytes: usize) -> Result<String, HypothesisError> {
    let mut prompt = format!("Explain the market anomaly event '{}'. Regime: {}. Pressure PPM: {}. Event fields:",
        trigger.event_type, regime.regime, regime.pressure_ppm.min(PPM_SCALE));
    for (key,value) in &trigger.details { prompt.push_str(&format!("\n{key}: {value}")); }
    prompt.push_str("\nAdditional context:");
    for (key,value) in extra { prompt.push_str(&format!("\n{key}: {value}")); }
    prompt.push_str("\nReturn 1 to 3 JSON objects with cause, confidence, and evidence. Return only a JSON array.");
    if prompt.len() > maximum_bytes {
        return Err(HypothesisError::new(ErrorKind::Capacity, "prompt exceeds configured size", false));
    }
    Ok(prompt)
}
fn validate_trigger(trigger: &TriggerEvent, policy: &HypothesisPolicy) -> Result<(), HypothesisError> {
    validated_text(&trigger.event_type, policy.max_identifier_len)?;
    if let Some(id) = &trigger.correlation_id { validated_text(id, policy.max_identifier_len)?; }
    Ok(())
}
fn validated_text(value: &str, max: usize) -> Result<String, HypothesisError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control() && b != b'\n' && b != b'\t') {
        Err(HypothesisError::invalid("text is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end=max; while !value.is_char_boundary(end){end=end.saturating_sub(1);} value.truncate(end); value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> HypothesisError {
    HypothesisError::new(ErrorKind::Poisoned, "abductive-engine lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
