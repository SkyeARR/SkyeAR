//! Idempotent cross-module integration manager.
//!
//! `lineage` wires the hybrid self-test through this file. A skipped or
//! failed `hybrid-pqc` step fails boot. This manager does not broadcast.
//!
//! Posture: lineage requires the hybrid-pqc step to wire. A skip or a failure fails boot. This manager does not broadcast.
#![allow(dead_code)]
//!
//! Runs named integration steps after bootstrap. Each step is isolated, recorded,
//! and allowed to fail without aborting unrelated wiring. The manager does not know
//! concrete model providers, price engines, risk conductors, or event transports.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const VERSION: &str = "2.0-rust";

#[derive(Clone, Debug)]
pub(crate) struct IntegrationPolicy {
    pub journal_timeout: Duration,
    pub maximum_steps: usize,
    pub record_capacity: usize,
    pub emergency_capacity: usize,
    pub max_identifier_len: usize,
}
impl Default for IntegrationPolicy {
    fn default() -> Self {
        Self { journal_timeout: Duration::from_secs(2), maximum_steps: 128,
            record_capacity: 256, emergency_capacity: 512, max_identifier_len: 256 }
    }
}
impl IntegrationPolicy {
    fn validate(mut self) -> Result<Self, IntegrationError> {
        if self.journal_timeout.is_zero() || self.maximum_steps == 0 {
            return Err(IntegrationError::invalid("invalid integration policy"));
        }
        self.maximum_steps = self.maximum_steps.clamp(1, 10_000);
        self.record_capacity = self.record_capacity.clamp(1, 100_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ErrorKind {
    InvalidInput, Dependency, Capacity, Persistence, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub(crate) struct IntegrationError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl IntegrationError {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for IntegrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for IntegrationError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IntegrationOutcome { Wired, Skipped, Failed }
#[derive(Clone, Debug)]
pub(crate) struct IntegrationRecord {
    pub name: String,
    pub outcome: IntegrationOutcome,
    pub detail: String,
    pub wall_ms: u64,
    pub elapsed_ms: u64,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct IntegrationsReport {
    pub status: String,
    pub wired: usize,
    pub skipped: usize,
    pub failed: usize,
    pub total: usize,
    pub records: Vec<IntegrationRecord>,
}

pub(crate) struct IntegrationContext<'a> {
    pub services: &'a ServiceRegistry,
}
pub(crate) trait IntegrationStep: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn dependencies(&self) -> &'static [&'static str] { &[] }
    fn wire(&self, context: &IntegrationContext<'_>) -> Result<StepResult, IntegrationError>;
}
#[derive(Clone, Debug)]
pub(crate) enum StepResult {
    Wired { detail: String },
    Skipped { detail: String },
}

/// Type-erased service catalog used only at the composition boundary.
/// Domain crates should still depend on typed ports rather than querying this registry.
pub(crate) struct ServiceRegistry {
    services: HashMap<String, Arc<dyn std::any::Any + Send + Sync>>,
}
impl ServiceRegistry {
    pub(crate) fn new() -> Self { Self { services: HashMap::new() } }
    pub(crate) fn register<T: Send + Sync + 'static>(&mut self, name: impl Into<String>, service: Arc<T>)
        -> Result<(), IntegrationError> {
        let name = validated(&name.into(), 256)?;
        if self.services.insert(name.clone(), service).is_some() {
            return Err(IntegrationError::new(ErrorKind::InvalidInput,
                format!("service already registered: {name}"), false));
        }
        Ok(())
    }
    pub(crate) fn get<T: Send + Sync + 'static>(&self, name: &str) -> Option<Arc<T>> {
        self.services.get(name)?.clone().downcast::<T>().ok()
    }
    pub(crate) fn contains(&self, name: &str) -> bool { self.services.contains_key(name) }
    pub(crate) fn len(&self) -> usize { self.services.len() }
    pub(crate) fn is_empty(&self) -> bool { self.services.is_empty() }
}
impl Default for ServiceRegistry { fn default() -> Self { Self::new() } }

#[derive(Clone, Debug)]
pub(crate) enum JournalEvent {
    WiringStarted { step_count: usize, wall_ms: u64, mono_ms: u64 },
    StepRecorded { record: IntegrationRecord, wall_ms: u64, mono_ms: u64 },
    WiringCompleted { report: IntegrationsReport, wall_ms: u64, mono_ms: u64 },
    Flushed { wired: bool, wall_ms: u64, mono_ms: u64 },
}
pub(crate) trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), IntegrationError>;
    fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), IntegrationError>;
}

#[derive(Clone, Debug)]
pub(crate) struct IntegrationsStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub wired: bool,
    pub wiring: bool,
    pub successful: usize,
    pub skipped: usize,
    pub failed: Vec<String>,
    pub total: usize,
    pub emergency_depth: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    wired: bool,
    wiring: bool,
    records: VecDeque<IntegrationRecord>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), IntegrationError>>,
}

pub(crate) struct IntegrationManager {
    steps: Vec<Arc<dyn IntegrationStep>>,
    journal: Arc<dyn Journal>,
    policy: IntegrationPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl IntegrationManager {
    pub(crate) fn new(steps: Vec<Arc<dyn IntegrationStep>>, journal: Arc<dyn Journal>,
        policy: IntegrationPolicy) -> Result<Self, IntegrationError> {
        let policy = policy.validate()?;
        if steps.len() > policy.maximum_steps {
            return Err(IntegrationError::new(ErrorKind::Capacity,
                "integration step capacity exceeded", false));
        }
        let mut names = HashSet::new();
        for step in &steps {
            let name = validated(step.name(), policy.max_identifier_len)?;
            if !names.insert(name) {
                return Err(IntegrationError::invalid("duplicate integration step name"));
            }
        }
        Ok(Self { steps, journal, policy: policy.clone(),
            state: Mutex::new(State { wired: false, wiring: false,
                records: VecDeque::with_capacity(policy.record_capacity),
                emergency: VecDeque::new(), healthy: true, shutting_down: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() })
    }

    pub(crate) fn wire(&self, services: &ServiceRegistry)
        -> Result<IntegrationsReport, IntegrationError> {
        self.ensure_running()?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.wiring && !state.shutting_down {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
            if state.wired { return Ok(report_from(&state.records, "already_wired")); }
            if state.shutting_down {
                return Err(IntegrationError::new(ErrorKind::ShuttingDown,
                    "integration manager is shutting down", false));
            }
            state.wiring = true;
        }
        let _guard = WiringGuard { state: &self.state, cv: &self.state_cv };
        self.journal_or_buffer(JournalEvent::WiringStarted { step_count: self.steps.len(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        let context = IntegrationContext { services };
        for step in &self.steps {
            let started = Instant::now();
            let missing: Vec<_> = step.dependencies().iter()
                .filter(|name| !services.contains(name)).copied().collect();
            let record = if !missing.is_empty() {
                IntegrationRecord { name: step.name().into(),
                    outcome: IntegrationOutcome::Skipped,
                    detail: format!("missing dependencies: {}", missing.join(", ")),
                    wall_ms: unix_ms(), elapsed_ms: millis(started.elapsed()) }
            } else {
                match step.wire(&context) {
                    Ok(StepResult::Wired { detail }) => IntegrationRecord {
                        name: step.name().into(), outcome: IntegrationOutcome::Wired,
                        detail: bounded(detail, 512), wall_ms: unix_ms(),
                        elapsed_ms: millis(started.elapsed()) },
                    Ok(StepResult::Skipped { detail }) => IntegrationRecord {
                        name: step.name().into(), outcome: IntegrationOutcome::Skipped,
                        detail: bounded(detail, 512), wall_ms: unix_ms(),
                        elapsed_ms: millis(started.elapsed()) },
                    Err(error) => IntegrationRecord { name: step.name().into(),
                        outcome: IntegrationOutcome::Failed,
                        detail: bounded(error.to_string(), 512), wall_ms: unix_ms(),
                        elapsed_ms: millis(started.elapsed()) },
                }
            };
            self.journal_or_buffer(JournalEvent::StepRecorded { record: record.clone(),
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
            let mut state = self.state.lock().map_err(poison)?;
            if state.records.len() == self.policy.record_capacity { state.records.pop_front(); }
            state.records.push_back(record);
        }
        let report = {
            let mut state = self.state.lock().map_err(poison)?;
            state.wired = true;
            report_from(&state.records, "ok")
        };
        self.journal_or_buffer(JournalEvent::WiringCompleted { report: report.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        Ok(report)
    }

    pub(crate) fn status(&self) -> IntegrationsStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        let successful = state.records.iter().filter(|r| r.outcome == IntegrationOutcome::Wired).count();
        let skipped = state.records.iter().filter(|r| r.outcome == IntegrationOutcome::Skipped).count();
        let failed: Vec<_> = state.records.iter()
            .filter(|r| r.outcome == IntegrationOutcome::Failed)
            .map(|r| r.name.clone()).collect();
        IntegrationsStatus { component: "IntegrationManager", version: VERSION,
            healthy: state.healthy && state.wired && !state.shutting_down,
            shutting_down: state.shutting_down, wired: state.wired,
            wiring: state.wiring, successful, skipped, failed,
            total: state.records.len(), emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    pub(crate) fn flush(&self) -> Result<(), IntegrationError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.wiring { state = self.state_cv.wait(state).map_err(poison)?; }
        let wired = state.wired;
        let batch: Vec<_> = state.emergency.iter().cloned().collect();
        drop(state);
        let result = if batch.is_empty() { Ok(()) } else {
            self.journal.persist_emergency_atomic(&batch, self.policy.journal_timeout)
        }.and_then(|_| self.journal.append(&JournalEvent::Flushed { wired,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.emergency.clear(); } else { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), IntegrationError> {
        match self.journal.append(&event, self.policy.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.policy.emergency_capacity {
                    state.healthy = false;
                    return Err(IntegrationError::new(ErrorKind::Capacity,
                        "emergency journal full; wiring blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), IntegrationError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(IntegrationError::new(ErrorKind::ShuttingDown,
                "integration manager is shut down", false))
        } else { Ok(()) }
    }
}

struct WiringGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for WiringGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.wiring = false;
            self.cv.notify_all();
        }
    }
}
fn report_from(records: &VecDeque<IntegrationRecord>, status: &str) -> IntegrationsReport {
    IntegrationsReport { status: status.into(),
        wired: records.iter().filter(|r| r.outcome == IntegrationOutcome::Wired).count(),
        skipped: records.iter().filter(|r| r.outcome == IntegrationOutcome::Skipped).count(),
        failed: records.iter().filter(|r| r.outcome == IntegrationOutcome::Failed).count(),
        total: records.len(), records: records.iter().cloned().collect() }
}
fn validated(value: &str, max: usize) -> Result<String, IntegrationError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(IntegrationError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> IntegrationError {
    IntegrationError::new(ErrorKind::Poisoned, "integration-manager lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
