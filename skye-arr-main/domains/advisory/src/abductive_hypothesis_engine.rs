//! Advisory-only abductive hypothesis engine.
//!
//! Generates bounded causal explanations through an injected inference router.
//! Hypotheses are journaled before becoming visible. The engine never authorizes
//! execution and returns no hypotheses when inference, parsing, or journaling fails.
//!
//! Posture: Untrusted prompt text returns HypothesisError::invalid and does not call the model. A hypothesis is not a stored edge and not a send. skye does not call this engine.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: u32 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Hypothesis Policy."] pub struct HypothesisPolicy {
    #[doc = "Maximum hypotheses."] pub maximum_hypotheses: usize,
    #[doc = "Maximum hypotheses per response."] pub maximum_hypotheses_per_response: usize,
    #[doc = "Maximum evidence items."] pub maximum_evidence_items: usize,
    #[doc = "Maximum prompt bytes."] pub maximum_prompt_bytes: usize,
    #[doc = "Maximum response bytes."] pub maximum_response_bytes: usize,
    #[doc = "Maximum output tokens."] pub maximum_output_tokens: u32,
    #[doc = "Temperature ppm."] pub temperature_ppm: u32,
    #[doc = "Inference timeout."] pub inference_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
    #[doc = "Max text len."] pub max_text_len: usize,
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
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Inference."] Inference, #[doc = "Parse."] Parse, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Hypothesis Error."] pub struct HypothesisError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl HypothesisError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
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
#[doc = "Trigger Event."] pub struct TriggerEvent {
    #[doc = "Event type."] pub event_type: String,
    #[doc = "Correlation id."] pub correlation_id: Option<String>,
    #[doc = "Details."] pub details: BTreeMap<String, String>,
}
#[derive(Clone, Debug)]
#[doc = "Regime Context."] pub struct RegimeContext {
    #[doc = "Regime."] pub regime: String,
    #[doc = "Pressure ppm."] pub pressure_ppm: u32,
}
#[doc = "Contract for regime context source."] pub trait RegimeContextSource: Send + Sync + 'static {
    #[doc = "Context."] fn context(&self) -> Result<RegimeContext, HypothesisError>;
}
#[derive(Clone, Debug)]
#[doc = "Inference Request."] pub struct InferenceRequest {
    #[doc = "Route."] pub route: String,
    #[doc = "Prompt."] pub prompt: String,
    #[doc = "Temperature ppm."] pub temperature_ppm: u32,
    #[doc = "Maximum output tokens."] pub maximum_output_tokens: u32,
    #[doc = "Correlation id."] pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
#[doc = "Inference Response."] pub struct InferenceResponse { #[doc = "Text."] pub text: String }
#[doc = "Contract for inference router."] pub trait InferenceRouter: Send + Sync + 'static {
    #[doc = "Invoke."] fn invoke(&self, request: &InferenceRequest, timeout: Duration)
        -> Result<InferenceResponse, HypothesisError>;
}
#[derive(Clone, Debug)]
#[doc = "Parsed Hypothesis."] pub struct ParsedHypothesis {
    #[doc = "Cause."] pub cause: String,
    #[doc = "Confidence ppm."] pub confidence_ppm: u32,
    #[doc = "Evidence."] pub evidence: Vec<String>,
}
#[doc = "Contract for hypothesis parser."] pub trait HypothesisParser: Send + Sync + 'static {
    #[doc = "Parse."] fn parse(&self, text: &str, maximum_items: usize)
        -> Result<Vec<ParsedHypothesis>, HypothesisError>;
}

#[derive(Clone, Debug)]
#[doc = "Hypothesis."] pub struct Hypothesis {
    #[doc = "Id."] pub id: String,
    #[doc = "Cause."] pub cause: String,
    #[doc = "Confidence ppm."] pub confidence_ppm: u32,
    #[doc = "Evidence."] pub evidence: Vec<String>,
    #[doc = "Trigger."] pub trigger: String,
    #[doc = "Wall ms."] pub wall_ms: u64,
    #[doc = "Mono ms."] pub mono_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Hypotheses Generated."] HypothesesGenerated { #[doc = "Trigger."] trigger: String, #[doc = "Hypotheses Generated."] hypotheses: Vec<Hypothesis>,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Generation Failed."] GenerationFailed { #[doc = "Trigger."] trigger: String, #[doc = "Stage."] stage: String, #[doc = "Detail."] detail: String,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Hypotheses stored."] hypotheses_stored: usize, #[doc = "Total generated."] total_generated: u64,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), HypothesisError>;
}
#[derive(Clone, Debug)]
#[doc = "Engine Status."] pub struct EngineStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Advisory only."] pub advisory_only: bool,
    #[doc = "Busy."] pub busy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Hypotheses stored."] pub hypotheses_stored: usize,
    #[doc = "Total generated."] pub total_generated: u64,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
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

#[doc = "Abductive Hypothesis Engine."] pub struct AbductiveHypothesisEngine {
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
    #[doc = "New."] pub fn new(router: Arc<dyn InferenceRouter>, parser: Arc<dyn HypothesisParser>,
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
        if port_model::untrusted_reason(&prompt).is_some() {
            return Err(HypothesisError::invalid("untrusted prompt refused"));
        }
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

    #[doc = "Recent hypotheses."] pub fn recent_hypotheses(&self, limit: usize) -> Vec<Hypothesis> {
        self.state.lock().map(|state| state.hypotheses.iter().rev()
            .take(limit).cloned().collect()).unwrap_or_default()
    }
    #[doc = "Hypotheses by trigger."] pub fn hypotheses_by_trigger(&self, trigger: &str) -> Vec<Hypothesis> {
        self.state.lock().map(|state| state.hypotheses.iter()
            .filter(|value| value.trigger == trigger).cloned().collect()).unwrap_or_default()
    }
    #[doc = "Status."] pub fn status(&self) -> EngineStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        EngineStatus { component: "AbductiveHypothesisEngine", version: VERSION,
            healthy: !state.shutting_down, advisory_only: true, busy: state.busy,
            shutting_down: state.shutting_down,
            hypotheses_stored: state.hypotheses.len(), total_generated: state.total_generated,
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    #[doc = "Flush."] pub fn flush(&self) -> Result<(), HypothesisError> {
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
