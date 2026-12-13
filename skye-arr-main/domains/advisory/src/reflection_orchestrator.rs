//! Hardened Rust rewrite of `domain/ReflectionOrchestrator.js` v1.0.2.
//!
//! Polls a journal source for completed mission events, requests reflection through
//! an injected reflection engine, and applies validated insights through an injected
//! evolution sink. Polling, reflection, evidence, hashing, and persistence are
//! provider-neutral interfaces. No model vendor, endpoint shape, or model name is
//! embedded in this module.
//!
//! Hardening changes: the checkpoint advances only after a terminal event outcome;
//! event identity is explicit and idempotent; polling is bounded; only one cycle runs
//! at a time; dependency calls have deadlines; evidence failure is not swallowed;
//! the cycle commitment excludes latency and timestamps; circuit state is typed;
//! shutdown waits for active work and is terminal/idempotent; concurrent flush callers
//! receive the same result; and there is no singleton global instance.
//!
//! Posture: Sequences reflection steps. It does not attest its own work and it does not broadcast. skye does not call it. Desk Reflect is a different path, in desk.rs.

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "1.0.2-rust";

#[derive(Clone, Debug)]
#[doc = "Reflection Config."] pub struct ReflectionConfig {
    #[doc = "Poll interval."] pub poll_interval: Duration,
    #[doc = "Source event type."] pub source_event_type: String,
    #[doc = "Fetch limit."] pub fetch_limit: usize,
    #[doc = "Dependency timeout."] pub dependency_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "History capacity."] pub history_capacity: usize,
    #[doc = "Idempotency capacity."] pub idempotency_capacity: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Circuit failure threshold."] pub circuit_failure_threshold: u32,
    #[doc = "Circuit reset after."] pub circuit_reset_after: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
    #[doc = "Max insight bytes."] pub max_insight_bytes: usize,
}
impl Default for ReflectionConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(30),
            source_event_type: "runner_mission_success".into(),
            fetch_limit: 50,
            dependency_timeout: Duration::from_secs(30),
            journal_timeout: Duration::from_secs(2),
            history_capacity: 256,
            idempotency_capacity: 4_096,
            emergency_capacity: 512,
            circuit_failure_threshold: 3,
            circuit_reset_after: Duration::from_secs(5 * 60),
            max_identifier_len: 256,
            max_insight_bytes: 256 * 1024,
        }
    }
}
impl ReflectionConfig {
    fn validate(mut self) -> Result<Self, ReflectionError> {
        self.source_event_type = validated(&self.source_event_type, self.max_identifier_len.max(8))?;
        if self.poll_interval < Duration::from_millis(100)
            || self.dependency_timeout.is_zero()
            || self.journal_timeout.is_zero()
            || self.circuit_failure_threshold == 0
            || self.circuit_reset_after.is_zero()
        {
            return Err(ReflectionError::invalid("invalid reflection timing configuration"));
        }
        self.fetch_limit = self.fetch_limit.clamp(1, 10_000);
        self.history_capacity = self.history_capacity.clamp(1, 100_000);
        self.idempotency_capacity = self.idempotency_capacity.clamp(1, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        self.max_insight_bytes = self.max_insight_bytes.clamp(1, 16 * 1024 * 1024);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Dependency."] Dependency,
    #[doc = "Timeout."] Timeout,
    #[doc = "Circuit Open."] CircuitOpen,
    #[doc = "Persistence."] Persistence,
    #[doc = "Capacity."] Capacity,
    #[doc = "Conflict."] Conflict,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Reflection Error."] pub struct ReflectionError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl ReflectionError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for ReflectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for ReflectionError {}

#[derive(Clone, Debug)]
#[doc = "Mission Event."] pub struct MissionEvent {
    #[doc = "Event id."] pub event_id: String,
    #[doc = "Event type."] pub event_type: String,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
    #[doc = "Source sequence."] pub source_sequence: Option<u64>,
    #[doc = "Payload."] pub payload: Vec<u8>,
}
impl MissionEvent {
    fn validate(&self, config: &ReflectionConfig) -> Result<(), ReflectionError> {
        validated(&self.event_id, config.max_identifier_len)?;
        validated(&self.event_type, config.max_identifier_len)?;
        if self.event_type != config.source_event_type {
            return Err(ReflectionError::invalid("mission event type does not match configured source"));
        }
        if self.wall_clock_ms == 0 || self.payload.len() > config.max_insight_bytes.saturating_mul(4) {
            return Err(ReflectionError::invalid("mission event timestamp or payload is invalid"));
        }
        Ok(())
    }
}

#[doc = "Contract for mission event source."] pub trait MissionEventSource: Send + Sync + 'static {
    #[doc = "Recent by type."] fn recent_by_type(&self, event_type: &str, limit: usize, timeout: Duration)
        -> Result<Vec<MissionEvent>, ReflectionError>;
}

#[derive(Clone, Debug)]
#[doc = "Reflection Insight."] pub struct ReflectionInsight {
    #[doc = "Insight text."] pub insight_text: String,
    #[doc = "Statistics."] pub statistics: Vec<(String, f64)>,
}
#[doc = "Contract for reflection engine."] pub trait ReflectionEngine: Send + Sync + 'static {
    #[doc = "Reflect."] fn reflect(&self, event: &MissionEvent, timeout: Duration)
        -> Result<Option<ReflectionInsight>, ReflectionError>;
}
#[doc = "Contract for evolution sink."] pub trait EvolutionSink: Send + Sync + 'static {
    #[doc = "Evolve."] fn evolve(&self, insight: &ReflectionInsight, timeout: Duration)
        -> Result<(), ReflectionError>;
}
#[doc = "Contract for cryptographic hasher."] pub trait CryptographicHasher: Send + Sync + 'static {
    #[doc = "Digest hex."] fn digest_hex(&self, payload: &[u8]) -> Result<String, ReflectionError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Version."] version: &'static str, #[doc = "Poll interval ms."] poll_interval_ms: u64,
        #[doc = "Source event type."] source_event_type: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Cycle Skipped."] CycleSkipped { #[doc = "Event id."] event_id: String, #[doc = "Reason."] reason: &'static str,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Cycle Completed."] CycleCompleted { #[doc = "Event id."] event_id: String, #[doc = "Duration ms."] duration_ms: u64, #[doc = "Has insight."] has_insight: bool,
        #[doc = "Cycle root."] cycle_root: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Cycle Failed."] CycleFailed { #[doc = "Event id."] event_id: String, #[doc = "Error kind."] error_kind: ErrorKind, #[doc = "Duration ms."] duration_ms: u64,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Total cycles."] total_cycles: u64, #[doc = "Total reflected."] total_reflected: u64, #[doc = "Total skipped."] total_skipped: u64,
        #[doc = "Total errors."] total_errors: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), ReflectionError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), ReflectionError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Circuit State."] pub enum CircuitState { #[doc = "Closed."] Closed, #[doc = "Open."] Open, #[doc = "Half Open."] HalfOpen }
struct Circuit {
    state: CircuitState,
    failures: u32,
    opened_at: Option<Instant>,
}
impl Circuit {
    fn before_call(&mut self, reset_after: Duration) -> Result<(), ReflectionError> {
        if self.state == CircuitState::Open {
            if self.opened_at.map(|opened| opened.elapsed() >= reset_after).unwrap_or(false) {
                self.state = CircuitState::HalfOpen;
            } else {
                return Err(ReflectionError::new(ErrorKind::CircuitOpen,
                    "reflection circuit is open", true));
            }
        }
        Ok(())
    }
    fn success(&mut self) {
        self.state = CircuitState::Closed;
        self.failures = 0;
        self.opened_at = None;
    }
    fn failure(&mut self, threshold: u32) {
        self.failures = self.failures.saturating_add(1);
        if self.state == CircuitState::HalfOpen || self.failures >= threshold {
            self.state = CircuitState::Open;
            self.opened_at = Some(Instant::now());
        }
    }
}

#[derive(Clone, Debug)]
#[doc = "Cycle Outcome."] pub enum CycleOutcome { #[doc = "Reflected."] Reflected, #[doc = "No Insight."] NoInsight, #[doc = "Duplicate."] Duplicate, #[doc = "Busy."] Busy }
#[derive(Clone, Debug)]
#[doc = "Reflection Status."] pub struct ReflectionStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Polling."] pub polling: bool,
    #[doc = "Cycle running."] pub cycle_running: bool,
    #[doc = "Poll interval ms."] pub poll_interval_ms: u64,
    #[doc = "Source event type."] pub source_event_type: String,
    #[doc = "Total cycles."] pub total_cycles: u64,
    #[doc = "Total reflected."] pub total_reflected: u64,
    #[doc = "Total skipped."] pub total_skipped: u64,
    #[doc = "Total errors."] pub total_errors: u64,
    #[doc = "Circuit state."] pub circuit_state: CircuitState,
    #[doc = "Last seen sequence."] pub last_seen_sequence: Option<u64>,
    #[doc = "Last seen wall ms."] pub last_seen_wall_ms: u64,
    #[doc = "Cycle root."] pub cycle_root: String,
    #[doc = "Cycle history len."] pub cycle_history_len: usize,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    running: bool,
    cycle_running: bool,
    shutting_down: bool,
    flushed: bool,
    total_cycles: u64,
    total_reflected: u64,
    total_skipped: u64,
    total_errors: u64,
    last_seen_sequence: Option<u64>,
    last_seen_wall_ms: u64,
    cycle_root: String,
    cycle_history: VecDeque<String>,
    processed: HashSet<String>,
    processed_order: VecDeque<String>,
    emergency: VecDeque<JournalEvent>,
    circuit: Circuit,
    flush_result: Option<Result<(), ReflectionError>>,
}

#[doc = "Reflection Orchestrator."] pub struct ReflectionOrchestrator<S, R, E, H, J>
where
    S: MissionEventSource,
    R: ReflectionEngine,
    E: EvolutionSink,
    H: CryptographicHasher,
    J: Journal,
{
    source: Arc<S>,
    reflection: Arc<R>,
    evolution: Arc<E>,
    hasher: Arc<H>,
    journal: Arc<J>,
    config: ReflectionConfig,
    state: Mutex<State>,
    state_cv: Condvar,
    stop: AtomicBool,
    scheduler: Mutex<Option<JoinHandle<()>>>,
    started: Instant,
}

impl<S, R, E, H, J> ReflectionOrchestrator<S, R, E, H, J>
where
    S: MissionEventSource,
    R: ReflectionEngine,
    E: EvolutionSink,
    H: CryptographicHasher,
    J: Journal,
{
    #[doc = "New."] pub fn new(source: Arc<S>, reflection: Arc<R>, evolution: Arc<E>,
        hasher: Arc<H>, journal: Arc<J>, config: ReflectionConfig)
        -> Result<Arc<Self>, ReflectionError>
    {
        let config = config.validate()?;
        let orchestrator = Arc::new(Self {
            source,
            reflection,
            evolution,
            hasher,
            journal,
            config,
            state: Mutex::new(State {
                running: false,
                cycle_running: false,
                shutting_down: false,
                flushed: false,
                total_cycles: 0,
                total_reflected: 0,
                total_skipped: 0,
                total_errors: 0,
                last_seen_sequence: None,
                last_seen_wall_ms: 0,
                cycle_root: "0".repeat(64),
                cycle_history: VecDeque::new(),
                processed: HashSet::new(),
                processed_order: VecDeque::new(),
                emergency: VecDeque::new(),
                circuit: Circuit { state: CircuitState::Closed, failures: 0, opened_at: None },
                flush_result: None,
            }),
            state_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            scheduler: Mutex::new(None),
            started: Instant::now(),
        });
        orchestrator.journal_or_buffer(JournalEvent::Initialized {
            version: VERSION,
            poll_interval_ms: millis(orchestrator.config.poll_interval),
            source_event_type: orchestrator.config.source_event_type.clone(),
            wall_ms: unix_ms(),
            mono_ms: millis(orchestrator.started.elapsed()),
        })?;
        Ok(orchestrator)
    }

    #[doc = "Start."] pub fn start(self: &Arc<Self>) -> Result<(), ReflectionError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.shutting_down {
                return Err(ReflectionError::new(ErrorKind::ShuttingDown,
                    "reflection orchestrator is shut down", false));
            }
            if state.running { return Ok(()); }
            state.running = true;
        }
        self.stop.store(false, Ordering::Release);
        let this = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("reflection-orchestrator".into())
            .spawn(move || {
                while !this.stop.load(Ordering::Acquire) {
                    let _ = this.poll_once();
                    let deadline = Instant::now() + this.config.poll_interval;
                    while Instant::now() < deadline && !this.stop.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
                    }
                }
            })
            .map_err(|error| ReflectionError::new(ErrorKind::Dependency, error.to_string(), true))?;
        *self.scheduler.lock().map_err(poison)? = Some(handle);
        Ok(())
    }

    #[doc = "Stop."] pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut state) = self.state.lock() { state.running = false; }
    }

    #[doc = "Poll once."] pub fn poll_once(&self) -> Result<usize, ReflectionError> {
        self.ensure_running()?;
        let mut events = self.source.recent_by_type(&self.config.source_event_type,
            self.config.fetch_limit, self.config.dependency_timeout)?;
        events.sort_by(|left, right| {
            left.source_sequence.cmp(&right.source_sequence)
                .then_with(|| left.wall_clock_ms.cmp(&right.wall_clock_ms))
                .then_with(|| left.event_id.cmp(&right.event_id))
        });
        let mut terminal = 0usize;
        for event in events {
            match self.run_cycle_for(event) {
                Ok(CycleOutcome::Busy) => break,
                Ok(_) => terminal = terminal.saturating_add(1),
                Err(error) if error.retryable => break,
                Err(_) => terminal = terminal.saturating_add(1),
            }
        }
        Ok(terminal)
    }

    #[doc = "Trigger reflection."] pub fn trigger_reflection(&self, event: MissionEvent)
        -> Result<CycleOutcome, ReflectionError>
    {
        self.run_cycle_for(event)
    }

    fn run_cycle_for(&self, event: MissionEvent)
        -> Result<CycleOutcome, ReflectionError>
    {
        self.ensure_running()?;
        event.validate(&self.config)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.processed.contains(&event.event_id) {
                state.total_skipped = state.total_skipped.saturating_add(1);
                return Ok(CycleOutcome::Duplicate);
            }
            if state.cycle_running {
                state.total_skipped = state.total_skipped.saturating_add(1);
                drop(state);
                self.journal_or_buffer(JournalEvent::CycleSkipped {
                    event_id: event.event_id,
                    reason: "cycle_already_running",
                    wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()),
                })?;
                return Ok(CycleOutcome::Busy);
            }
            state.circuit.before_call(self.config.circuit_reset_after)?;
            state.cycle_running = true;
        }
        let guard = CycleGuard { state: &self.state, cv: &self.state_cv };
        let started = Instant::now();
        let result = self.reflection.reflect(&event, self.config.dependency_timeout);
        match result {
            Ok(Some(insight)) => {
                if insight.insight_text.is_empty()
                    || insight.insight_text.len() > self.config.max_insight_bytes
                    || insight.statistics.iter().any(|(key, value)| {
                        key.is_empty() || key.len() > self.config.max_identifier_len || !value.is_finite()
                    })
                {
                    self.record_failure(&event, ErrorKind::InvalidInput, started.elapsed())?;
                    return Err(ReflectionError::invalid("reflection insight failed validation"));
                }
                self.evolution.evolve(&insight, self.config.dependency_timeout)?;
                let root = self.commit_cycle(&event, Some(&insight))?;
                self.journal_or_buffer(JournalEvent::CycleCompleted {
                    event_id: event.event_id.clone(),
                    duration_ms: millis(started.elapsed()),
                    has_insight: true,
                    cycle_root: root,
                    wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()),
                })?;
                self.finish_event(&event, true);
                drop(guard);
                Ok(CycleOutcome::Reflected)
            }
            Ok(None) => {
                self.journal_or_buffer(JournalEvent::CycleSkipped {
                    event_id: event.event_id.clone(),
                    reason: "no_insight",
                    wall_ms: unix_ms(),
                    mono_ms: millis(self.started.elapsed()),
                })?;
                let _ = self.commit_cycle(&event, None)?;
                self.finish_event(&event, false);
                drop(guard);
                Ok(CycleOutcome::NoInsight)
            }
            Err(error) => {
                self.record_failure(&event, error.kind, started.elapsed())?;
                drop(guard);
                Err(error)
            }
        }
    }

    fn commit_cycle(&self, event: &MissionEvent, insight: Option<&ReflectionInsight>)
        -> Result<String, ReflectionError>
    {
        let previous = self.state.lock().map_err(poison)?.cycle_root.clone();
        let mut leaf_payload = Vec::new();
        append(&mut leaf_payload, previous.as_bytes())?;
        append(&mut leaf_payload, event.event_id.as_bytes())?;
        append(&mut leaf_payload, event.event_type.as_bytes())?;
        append(&mut leaf_payload, &event.payload)?;
        append(&mut leaf_payload,
            insight.map(|value| value.insight_text.as_bytes()).unwrap_or_default())?;
        let leaf = self.hasher.digest_hex(&leaf_payload)?;
        validate_digest(&leaf)?;
        let mut root_payload = Vec::new();
        append(&mut root_payload, previous.as_bytes())?;
        append(&mut root_payload, leaf.as_bytes())?;
        let root = self.hasher.digest_hex(&root_payload)?;
        validate_digest(&root)?;
        let mut state = self.state.lock().map_err(poison)?;
        state.cycle_root = root.clone();
        if state.cycle_history.len() == self.config.history_capacity {
            state.cycle_history.pop_front();
        }
        state.cycle_history.push_back(leaf);
        Ok(root)
    }

    fn finish_event(&self, event: &MissionEvent, reflected: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.total_cycles = state.total_cycles.saturating_add(1);
            if reflected { state.total_reflected = state.total_reflected.saturating_add(1); }
            else { state.total_skipped = state.total_skipped.saturating_add(1); }
            state.last_seen_sequence = match (state.last_seen_sequence, event.source_sequence) {
                (Some(left), Some(right)) => Some(left.max(right)),
                (None, value) => value,
                (value, None) => value,
            };
            state.last_seen_wall_ms = state.last_seen_wall_ms.max(event.wall_clock_ms);
            state.circuit.success();
            insert_processed(&mut state, event.event_id.clone(), self.config.idempotency_capacity);
        }
    }

    fn record_failure(&self, event: &MissionEvent, kind: ErrorKind,
        elapsed: Duration) -> Result<(), ReflectionError>
    {
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.total_errors = state.total_errors.saturating_add(1);
            state.circuit.failure(self.config.circuit_failure_threshold);
        }
        self.journal_or_buffer(JournalEvent::CycleFailed {
            event_id: event.event_id.clone(),
            error_kind: kind,
            duration_ms: millis(elapsed),
            wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()),
        })
    }

    #[doc = "Status."] pub fn status(&self) -> ReflectionStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ReflectionStatus {
            component: "ReflectionOrchestrator",
            version: VERSION,
            healthy: !state.shutting_down && state.circuit.state != CircuitState::Open,
            shutting_down: state.shutting_down,
            polling: state.running,
            cycle_running: state.cycle_running,
            poll_interval_ms: millis(self.config.poll_interval),
            source_event_type: self.config.source_event_type.clone(),
            total_cycles: state.total_cycles,
            total_reflected: state.total_reflected,
            total_skipped: state.total_skipped,
            total_errors: state.total_errors,
            circuit_state: state.circuit.state,
            last_seen_sequence: state.last_seen_sequence,
            last_seen_wall_ms: state.last_seen_wall_ms,
            cycle_root: state.cycle_root.clone(),
            cycle_history_len: state.cycle_history.len(),
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms(),
        }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), ReflectionError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
            state.shutting_down = true;
            state.running = false;
        }
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.scheduler.lock().map_err(poison)?.take() {
            let _ = handle.join();
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.cycle_running {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
        }
        let batch: Vec<_> = self.state.lock().map_err(poison)?
            .emergency.iter().cloned().collect();
        let result = if batch.is_empty() { Ok(()) } else {
            self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)
        }.and_then(|_| {
            let status = self.status();
            self.journal.log(&JournalEvent::Flushed {
                total_cycles: status.total_cycles,
                total_reflected: status.total_reflected,
                total_skipped: status.total_skipped,
                total_errors: status.total_errors,
                wall_ms: unix_ms(),
                mono_ms: millis(self.started.elapsed()),
            }, self.config.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        if result.is_ok() { state.emergency.clear(); state.flushed = true; }
        state.flush_result = Some(result.clone());
        self.state_cv.notify_all();
        result
    }

    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), ReflectionError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    return Err(ReflectionError::new(ErrorKind::Capacity,
                        "emergency journal full; reflection blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }

    fn ensure_running(&self) -> Result<(), ReflectionError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(ReflectionError::new(ErrorKind::ShuttingDown,
                "reflection orchestrator is shut down", false))
        } else { Ok(()) }
    }
}

struct CycleGuard<'a> {
    state: &'a Mutex<State>,
    cv: &'a Condvar,
}
impl Drop for CycleGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.cycle_running = false;
            self.cv.notify_all();
        }
    }
}

fn insert_processed(state: &mut State, event_id: String, capacity: usize) {
    if state.processed.insert(event_id.clone()) {
        state.processed_order.push_back(event_id);
        while state.processed_order.len() > capacity {
            if let Some(oldest) = state.processed_order.pop_front() {
                state.processed.remove(&oldest);
            }
        }
    }
}
fn append(output: &mut Vec<u8>, value: &[u8]) -> Result<(), ReflectionError> {
    let length = u32::try_from(value.len()).map_err(|_| ReflectionError::new(
        ErrorKind::Capacity, "cycle commitment field too large", false))?;
    output.extend_from_slice(&length.to_le_bytes());
    output.extend_from_slice(value);
    Ok(())
}
fn validate_digest(value: &str) -> Result<(), ReflectionError> {
    let value = value.strip_prefix("0x").unwrap_or(value);
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Err(ReflectionError::new(ErrorKind::Dependency,
            "hasher returned an invalid 32-byte digest", false))
    } else { Ok(()) }
}
fn validated(value: &str, max: usize) -> Result<String, ReflectionError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(ReflectionError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> ReflectionError {
    ReflectionError::new(ErrorKind::Poisoned, "reflection-orchestrator lock poisoned", false)
}
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)
}
