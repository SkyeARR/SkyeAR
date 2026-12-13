//! Hardened, model-agnostic Rust rewrite of `domain/prompt_evolution.js` v2.0.
//!
//! Maintains a bounded, evolving assessment context built from a stable base prompt
//! and validated reflection insights. This module has no dependency on a model vendor,
//! endpoint, runtime, or model family. Consumers receive the current context through
//! `prompt()` and decide how to use it.
//!
//! Hardening changes: state persistence is injected and atomic; loaded state is
//! validated; insight extraction is deterministic and Unicode-safe; duplicates are
//! suppressed; dates come from an injected calendar; evidence failures are retained
//! in a bounded queue; mutation and persistence are serialized; no singleton is
//! exported; and shutdown is terminal/idempotent with one shared result.
//!
//! Posture: Rewrites prompt text under a bound. It does not call a model by itself and it does not send. skye does not call it. Untrusted text is not a grant.

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";

#[doc = "UNIVERSAL BASE PROMPT."] pub const UNIVERSAL_BASE_PROMPT: &str = "You are a decision-support assessment system. Evaluate whether an opportunity is worth acting on now using the supplied evidence and context. Key principles: timing matters; adverse behavior by originators or controlling parties is a strong exit signal; participation breadth and demand acceleration strengthen entry evidence; weak regimes require tighter filters and smaller exposure; and low-liquidity periods carry higher manipulation risk. Be concise and decisive. Return one verdict from the caller-defined verdict set.";

#[derive(Clone, Debug)]
#[doc = "Prompt Evolution Config."] pub struct PromptEvolutionConfig {
    #[doc = "Base prompt."] pub base_prompt: String,
    #[doc = "Max prompt chars."] pub max_prompt_chars: usize,
    #[doc = "Max insights."] pub max_insights: usize,
    #[doc = "Max bullets per evolution."] pub max_bullets_per_evolution: usize,
    #[doc = "Min sentence chars."] pub min_sentence_chars: usize,
    #[doc = "Max sentence chars."] pub max_sentence_chars: usize,
    #[doc = "Max input chars."] pub max_input_chars: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
}
impl Default for PromptEvolutionConfig {
    fn default() -> Self {
        Self {
            base_prompt: UNIVERSAL_BASE_PROMPT.into(),
            max_prompt_chars: 3_200,
            max_insights: 15,
            max_bullets_per_evolution: 3,
            min_sentence_chars: 20,
            max_sentence_chars: 200,
            max_input_chars: 64 * 1024,
            emergency_capacity: 512,
            persistence_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
        }
    }
}
impl PromptEvolutionConfig {
    fn validate(mut self) -> Result<Self, PromptEvolutionError> {
        self.base_prompt = self.base_prompt.trim().to_owned();
        if self.base_prompt.is_empty()
            || self.max_prompt_chars < self.base_prompt.chars().count()
            || self.max_insights == 0
            || self.max_bullets_per_evolution == 0
            || self.min_sentence_chars == 0
            || self.max_sentence_chars < self.min_sentence_chars
            || self.max_input_chars < self.max_sentence_chars
            || self.persistence_timeout.is_zero()
            || self.journal_timeout.is_zero()
        {
            return Err(PromptEvolutionError::invalid("invalid prompt-evolution configuration"));
        }
        self.max_prompt_chars = self.max_prompt_chars.clamp(1, 1_000_000);
        self.max_insights = self.max_insights.clamp(1, 100_000);
        self.max_bullets_per_evolution = self.max_bullets_per_evolution.clamp(1, 1_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Persistence."] Persistence,
    #[doc = "Capacity."] Capacity,
    #[doc = "Calendar."] Calendar,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Prompt Evolution Error."] pub struct PromptEvolutionError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl PromptEvolutionError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for PromptEvolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for PromptEvolutionError {}

#[derive(Clone, Debug, Eq, PartialEq)]
#[doc = "Insight."] pub struct Insight {
    #[doc = "Day."] pub day: String,
    #[doc = "Text."] pub text: String,
}
#[derive(Clone, Debug)]
#[doc = "Stored Prompt State."] pub struct StoredPromptState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Insights."] pub insights: Vec<Insight>,
    #[doc = "Updated wall ms."] pub updated_wall_ms: u64,
}
#[doc = "Contract for prompt state store."] pub trait PromptStateStore: Send + Sync + 'static {
    #[doc = "Load primary or backup."] fn load_primary_or_backup(&self, timeout: Duration)
        -> Result<Option<StoredPromptState>, PromptEvolutionError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredPromptState, timeout: Duration)
        -> Result<(), PromptEvolutionError>;
}
#[doc = "Contract for calendar."] pub trait Calendar: Send + Sync + 'static {
    #[doc = "Current day."] fn current_day(&self) -> Result<String, PromptEvolutionError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Insights."] insights: usize, #[doc = "Prompt chars."] prompt_chars: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Evolved."] Evolved { #[doc = "New bullets."] new_bullets: usize, #[doc = "Total insights."] total_insights: usize,
        #[doc = "Prompt chars."] prompt_chars: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Insights."] insights: usize, #[doc = "Prompt chars."] prompt_chars: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), PromptEvolutionError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), PromptEvolutionError>;
}

#[derive(Clone, Debug)]
#[doc = "Evolution Outcome."] pub struct EvolutionOutcome {
    #[doc = "Added."] pub added: usize,
    #[doc = "Duplicates."] pub duplicates: usize,
    #[doc = "Total insights."] pub total_insights: usize,
    #[doc = "Prompt chars."] pub prompt_chars: usize,
}
#[derive(Clone, Debug)]
#[doc = "Prompt Evolution Status."] pub struct PromptEvolutionStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Insights."] pub insights: usize,
    #[doc = "Prompt chars."] pub prompt_chars: usize,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    insights: VecDeque<Insight>,
    dedupe: HashSet<String>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    flush_result: Option<Result<(), PromptEvolutionError>>,
}

#[doc = "Prompt Evolution."] pub struct PromptEvolution<S, C, J>
where S: PromptStateStore, C: Calendar, J: Journal
{
    store: Arc<S>,
    calendar: Arc<C>,
    journal: Arc<J>,
    config: PromptEvolutionConfig,
    current_prompt: RwLock<String>,
    state: Mutex<State>,
    flush_cv: Condvar,
    started: Instant,
}

impl<S, C, J> PromptEvolution<S, C, J>
where S: PromptStateStore, C: Calendar, J: Journal
{
    #[doc = "New."] pub fn new(store: Arc<S>, calendar: Arc<C>, journal: Arc<J>,
        config: PromptEvolutionConfig) -> Result<Self, PromptEvolutionError>
    {
        let config = config.validate()?;
        let mut insights = VecDeque::new();
        let mut dedupe = HashSet::new();
        if let Some(saved) = store.load_primary_or_backup(config.persistence_timeout)? {
            for insight in saved.insights.into_iter().rev().take(config.max_insights).collect::<Vec<_>>().into_iter().rev() {
                validate_insight(&insight, &config)?;
                if dedupe.insert(normalized_key(&insight.text)) { insights.push_back(insight); }
            }
        }
        let prompt = rebuild(&config.base_prompt, &mut insights, &mut dedupe,
            config.max_prompt_chars);
        let engine = Self {
            store,
            calendar,
            journal,
            config,
            current_prompt: RwLock::new(prompt.clone()),
            state: Mutex::new(State { insights, dedupe, emergency: VecDeque::new(),
                healthy: true, shutting_down: false, flush_in_progress: false,
                flushed: false, flush_result: None }),
            flush_cv: Condvar::new(),
            started: Instant::now(),
        };
        engine.journal_or_buffer(JournalEvent::Initialized {
            insights: engine.state.lock().map_err(poison)?.insights.len(),
            prompt_chars: prompt.chars().count(),
            wall_ms: unix_ms(),
            mono_ms: millis(engine.started.elapsed()),
        })?;
        Ok(engine)
    }

    #[doc = "Prompt."] pub fn prompt(&self) -> String {
        self.current_prompt.read()
            .map(|value| value.clone())
            .unwrap_or_else(|_| self.config.base_prompt.clone())
    }

    #[doc = "Insights."] pub fn insights(&self) -> Vec<Insight> {
        self.state.lock()
            .map(|state| state.insights.iter().cloned().collect())
            .unwrap_or_default()
    }

    #[doc = "Evolve."] pub fn evolve(&self, insight_text: &str)
        -> Result<EvolutionOutcome, PromptEvolutionError>
    {
        self.ensure_running()?;
        if insight_text.is_empty() || insight_text.chars().count() > self.config.max_input_chars {
            return Err(PromptEvolutionError::invalid("insight text is empty or oversized"));
        }
        let day = validated_day(&self.calendar.current_day()?)?;
        let bullets = extract_sentences(insight_text, &self.config);
        if bullets.is_empty() {
            let state = self.state.lock().map_err(poison)?;
            return Ok(EvolutionOutcome { added: 0, duplicates: 0,
                total_insights: state.insights.len(),
                prompt_chars: self.prompt().chars().count() });
        }

        let mut state = self.state.lock().map_err(poison)?;
        let mut added = 0usize;
        let mut duplicates = 0usize;
        for text in bullets {
            let key = normalized_key(&text);
            if !state.dedupe.insert(key) {
                duplicates = duplicates.saturating_add(1);
                continue;
            }
            state.insights.push_back(Insight { day: day.clone(), text });
            added = added.saturating_add(1);
        }
        while state.insights.len() > self.config.max_insights {
            if let Some(oldest) = state.insights.pop_front() {
                state.dedupe.remove(&normalized_key(&oldest.text));
            }
        }
        let state_ref = &mut *state;
        let prompt = rebuild(&self.config.base_prompt, &mut state_ref.insights,
            &mut state_ref.dedupe, self.config.max_prompt_chars);
        let snapshot = StoredPromptState { version: VERSION,
            insights: state.insights.iter().cloned().collect(),
            updated_wall_ms: unix_ms() };
        let total = state.insights.len();
        drop(state);

        // Persist before publishing the new prompt, so a failed write cannot expose
        // state that would disappear after restart.
        self.store.save_atomic(&snapshot, self.config.persistence_timeout)?;
        *self.current_prompt.write().map_err(poison)? = prompt.clone();
        self.journal_or_buffer(JournalEvent::Evolved {
            new_bullets: added,
            total_insights: total,
            prompt_chars: prompt.chars().count(),
            wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()),
        })?;
        Ok(EvolutionOutcome { added, duplicates, total_insights: total,
            prompt_chars: prompt.chars().count() })
    }

    #[doc = "Status."] pub fn status(&self) -> PromptEvolutionStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        PromptEvolutionStatus {
            component: "PromptEvolution",
            version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            insights: state.insights.len(),
            prompt_chars: self.prompt().chars().count(),
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms(),
        }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), PromptEvolutionError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
            while state.flush_in_progress {
                state = self.flush_cv.wait(state).map_err(poison)?;
                if let Some(result) = &state.flush_result { return result.clone(); }
            }
            state.shutting_down = true;
            state.flush_in_progress = true;
        }
        let snapshot = {
            let state = self.state.lock().map_err(poison)?;
            StoredPromptState { version: VERSION,
                insights: state.insights.iter().cloned().collect(),
                updated_wall_ms: unix_ms() }
        };
        let result = self.store.save_atomic(&snapshot, self.config.persistence_timeout)
            .and_then(|_| self.persist_emergency())
            .and_then(|_| {
                let status = self.status();
                self.journal.log(&JournalEvent::Flushed {
                    insights: status.insights,
                    prompt_chars: status.prompt_chars,
                    wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()),
                }, self.config.journal_timeout)
            });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        state.flushed = result.is_ok();
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn persist_emergency(&self) -> Result<(), PromptEvolutionError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?
            .emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }

    fn journal_or_buffer(&self, event: JournalEvent)
        -> Result<(), PromptEvolutionError>
    {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(PromptEvolutionError::new(ErrorKind::Capacity,
                        "emergency journal full; evolution blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }

    fn ensure_running(&self) -> Result<(), PromptEvolutionError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(PromptEvolutionError::new(ErrorKind::ShuttingDown,
                "prompt evolution is shut down", false))
        } else { Ok(()) }
    }
}

fn extract_sentences(input: &str, config: &PromptEvolutionConfig) -> Vec<String> {
    let normalized = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut output = Vec::new();
    let mut current = String::new();
    for character in normalized.chars() {
        current.push(character);
        if matches!(character, '.' | '!' | '?') {
            push_sentence(&mut output, &mut current, config);
            if output.len() == config.max_bullets_per_evolution { break; }
        }
    }
    if output.len() < config.max_bullets_per_evolution {
        push_sentence(&mut output, &mut current, config);
    }
    output
}
fn push_sentence(output: &mut Vec<String>, current: &mut String,
    config: &PromptEvolutionConfig) {
    let sentence = current.trim();
    let length = sentence.chars().count();
    if length >= config.min_sentence_chars && length <= config.max_sentence_chars
        && !output.iter().any(|existing| normalized_key(existing) == normalized_key(sentence))
    {
        output.push(sentence.to_owned());
    }
    current.clear();
}
fn rebuild(base: &str, insights: &mut VecDeque<Insight>, dedupe: &mut HashSet<String>,
    max_chars: usize) -> String {
    loop {
        let candidate = if insights.is_empty() {
            base.to_owned()
        } else {
            let bullets = insights.iter()
                .map(|insight| format!("• [{}] {}", insight.day, insight.text))
                .collect::<Vec<_>>().join("\n");
            format!("{base}\n\nLearned insights from prior outcomes:\n{bullets}")
        };
        if candidate.chars().count() <= max_chars || insights.is_empty() {
            return truncate_chars(candidate, max_chars);
        }
        if let Some(oldest) = insights.pop_front() {
            dedupe.remove(&normalized_key(&oldest.text));
        }
    }
}
fn validate_insight(insight: &Insight, config: &PromptEvolutionConfig)
    -> Result<(), PromptEvolutionError> {
    validated_day(&insight.day)?;
    let length = insight.text.chars().count();
    if length < config.min_sentence_chars || length > config.max_sentence_chars
        || insight.text.chars().any(|character| character.is_control())
    {
        return Err(PromptEvolutionError::new(ErrorKind::Persistence,
            "stored insight failed validation", false));
    }
    Ok(())
}
fn validated_day(value: &str) -> Result<String, PromptEvolutionError> {
    if value.len() != 10 {
        return Err(PromptEvolutionError::new(ErrorKind::Calendar,
            "calendar must return YYYY-MM-DD", false));
    }
    let bytes = value.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-'
        || bytes.iter().enumerate().any(|(index, value)| {
            index != 4 && index != 7 && !value.is_ascii_digit()
        })
    {
        return Err(PromptEvolutionError::new(ErrorKind::Calendar,
            "calendar must return YYYY-MM-DD", false));
    }
    Ok(value.to_owned())
}
fn normalized_key(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}
fn truncate_chars(value: String, max: usize) -> String {
    if value.chars().count() <= max { value } else { value.chars().take(max).collect() }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> PromptEvolutionError {
    PromptEvolutionError::new(ErrorKind::Poisoned, "prompt-evolution lock poisoned", false)
}
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)
}
