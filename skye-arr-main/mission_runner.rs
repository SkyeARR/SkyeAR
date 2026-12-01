//! Runtime-neutral mission runner.
//!
//! Validates a mission request and integrity manifest, checks an operator lock before
//! bootstrap, requires configured executor and observer providers, invokes bootstrap,
//! records a canonical transcript commitment, optionally performs a dry run, executes
//! the mission, and returns a typed exit disposition. The application binary owns CLI
//! parsing, signal handlers, stderr/stdout, and process termination.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "3.0-rust";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ExitDisposition {
    Success = 0,
    RuntimeCrash = 1,
    ConfigurationError = 2,
    IntegrityFailure = 3,
    DriftExhaustion = 4,
    OperatorLockout = 5,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureClass {
    Configuration,
    Integrity,
    Drift,
    OperatorLock,
    Sandbox,
    Runtime,
    ShuttingDown,
}
#[derive(Clone, Debug)]
pub struct RunnerError {
    pub class: FailureClass,
    pub message: String,
    pub retryable: bool,
}
impl RunnerError {
    pub fn new(class: FailureClass, message: impl Into<String>, retryable: bool) -> Self {
        Self { class, message: bounded(message.into(), 512), retryable }
    }
    pub fn disposition(&self) -> ExitDisposition {
        match self.class {
            FailureClass::Configuration => ExitDisposition::ConfigurationError,
            FailureClass::Integrity => ExitDisposition::IntegrityFailure,
            FailureClass::Drift => ExitDisposition::DriftExhaustion,
            FailureClass::OperatorLock => ExitDisposition::OperatorLockout,
            FailureClass::Sandbox | FailureClass::Runtime | FailureClass::ShuttingDown =>
                ExitDisposition::RuntimeCrash,
        }
    }
}
impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.class, self.message)
    }
}
impl Error for RunnerError {}

#[derive(Clone, Debug)]
pub struct RunnerPolicy {
    pub maximum_turns: u32,
    pub allow_same_provider: bool,
    pub journal_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub transcript_history_capacity: usize,
    pub transcript_mismatch_threshold: u32,
    pub max_identifier_len: usize,
}
impl Default for RunnerPolicy {
    fn default() -> Self {
        Self { maximum_turns: 20, allow_same_provider: false,
            journal_timeout: Duration::from_secs(2),
            shutdown_timeout: Duration::from_secs(3),
            transcript_history_capacity: 1_024,
            transcript_mismatch_threshold: 3,
            max_identifier_len: 1_024 }
    }
}
impl RunnerPolicy {
    fn validate(mut self) -> Result<Self, RunnerError> {
        if self.maximum_turns == 0 || self.journal_timeout.is_zero()
            || self.shutdown_timeout.is_zero() || self.transcript_mismatch_threshold == 0 {
            return Err(RunnerError::new(FailureClass::Configuration,
                "invalid mission-runner policy", false));
        }
        self.transcript_history_capacity = self.transcript_history_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 8_192);
        Ok(self)
    }
}

#[derive(Clone, Debug)]
pub struct MissionRequest {
    pub mission_id: String,
    pub objective: String,
    pub environment: String,
    pub executor_provider_id: String,
    pub observer_provider_id: String,
    pub maximum_turns: Option<u32>,
    pub dry_run: bool,
}
#[derive(Clone, Debug)]
pub struct IntegrityManifest {
    pub entries: BTreeMap<String, String>,
}
impl IntegrityManifest {
    fn validate(&self, max: usize) -> Result<(), RunnerError> {
        if self.entries.is_empty() {
            return Err(RunnerError::new(FailureClass::Configuration,
                "integrity manifest must not be empty", false));
        }
        for (path, digest) in &self.entries {
            validated(path, max)?;
            if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(RunnerError::new(FailureClass::Integrity,
                    "manifest contains a non-SHA-256 digest", false));
            }
        }
        Ok(())
    }
}

pub trait OperatorLockSource: Send + Sync + 'static {
    fn lock_reason(&self) -> Result<Option<String>, RunnerError>;
}
pub trait ManifestVerifier: Send + Sync + 'static {
    fn verify(&self, manifest: &IntegrityManifest) -> Result<ManifestReceipt, RunnerError>;
}
#[derive(Clone, Debug)]
pub struct ManifestReceipt { pub manifest_digest: [u8; 32] }

pub trait MissionAgent: Send + Sync + 'static {
    fn execute(&self, objective: &str, maximum_turns: u32)
        -> Result<MissionExecution, RunnerError>;
}
#[derive(Clone, Debug)]
pub struct MissionExecution {
    pub turns_used: u32,
    pub summary: String,
}
#[derive(Clone)]
pub struct BootstrapServices {
    pub agent: Arc<dyn MissionAgent>,
    pub boot_seal: Option<[u8; 32]>,
}
pub trait Bootstrap: Send + Sync + 'static {
    fn initialize(&self, manifest: &IntegrityManifest, request: &MissionRequest)
        -> Result<BootstrapServices, RunnerError>;
    fn shutdown(&self, timeout: Duration) -> Result<(), RunnerError>;
}

pub trait DigestProvider: Send + Sync + 'static {
    fn digest(&self, domain: &'static str, fields: &[&[u8]]) -> [u8; 32];
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    RunnerStarted { mission_id: String, environment: String, dry_run: bool,
        maximum_turns: u32, manifest_digest: [u8; 32],
        transcript_root: [u8; 32], wall_ms: u64, mono_ms: u64 },
    MissionSucceeded { mission_id: String, turns_used: u32,
        elapsed_ms: u64, transcript_root: [u8; 32], wall_ms: u64, mono_ms: u64 },
    MissionAborted { mission_id: String, class: FailureClass,
        disposition: ExitDisposition, elapsed_ms: u64,
        transcript_root: Option<[u8; 32]>, wall_ms: u64, mono_ms: u64 },
    DryRunCompleted { mission_id: String, transcript_root: [u8; 32],
        wall_ms: u64, mono_ms: u64 },
    RunnerFlushed { mission_id: Option<String>, wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), RunnerError>;
    fn flush(&self, timeout: Duration) -> Result<(), RunnerError>;
}

#[derive(Clone, Debug)]
pub struct RunReport {
    pub disposition: ExitDisposition,
    pub mission_id: String,
    pub dry_run: bool,
    pub turns_used: Option<u32>,
    pub elapsed_ms: u64,
    pub transcript_root: [u8; 32],
}
#[derive(Clone, Debug)]
pub struct TranscriptVerification {
    pub ok: bool,
    pub recoverable: bool,
    pub mismatches: u32,
    pub threshold: u32,
}
#[derive(Clone, Debug)]
pub struct RunnerStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub running: bool,
    pub mission_id: Option<String>,
    pub transcript_root: Option<[u8; 32]>,
    pub transcript_history_len: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    mission_id: Option<String>,
    transcript_root: Option<[u8; 32]>,
    transcript_history: VecDeque<[u8; 32]>,
    mismatch_count: u32,
    healthy: bool,
    shutting_down: bool,
    running: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), RunnerError>>,
}

pub struct MissionRunner {
    operator_lock: Arc<dyn OperatorLockSource>,
    manifest_verifier: Arc<dyn ManifestVerifier>,
    bootstrap: Arc<dyn Bootstrap>,
    digest: Arc<dyn DigestProvider>,
    journal: Arc<dyn Journal>,
    policy: RunnerPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl MissionRunner {
    pub fn new(operator_lock: Arc<dyn OperatorLockSource>,
        manifest_verifier: Arc<dyn ManifestVerifier>, bootstrap: Arc<dyn Bootstrap>,
        digest: Arc<dyn DigestProvider>, journal: Arc<dyn Journal>,
        policy: RunnerPolicy) -> Result<Self, RunnerError> {
        let policy = policy.validate()?;
        Ok(Self { operator_lock, manifest_verifier, bootstrap, digest, journal,
            policy: policy.clone(), state: Mutex::new(State {
                mission_id: None, transcript_root: None,
                transcript_history: VecDeque::with_capacity(policy.transcript_history_capacity),
                mismatch_count: 0, healthy: true, shutting_down: false,
                running: false, flush_in_progress: false, flush_result: None,
            }), state_cv: Condvar::new(), flush_cv: Condvar::new(),
            started: Instant::now() })
    }

    pub fn run(&self, request: MissionRequest, manifest: IntegrityManifest)
        -> Result<RunReport, RunnerError> {
        self.ensure_running()?;
        validate_request(&request, &self.policy)?;
        manifest.validate(self.policy.max_identifier_len)?;
        if let Some(reason) = self.operator_lock.lock_reason()? {
            return Err(RunnerError::new(FailureClass::OperatorLock,
                format!("operator lock is active: {}", bounded(reason, 256)), false));
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.running {
                return Err(RunnerError::new(FailureClass::Runtime,
                    "a mission is already running", true));
            }
            state.running = true;
            state.mission_id = Some(request.mission_id.clone());
        }
        let _guard = RunGuard { state: &self.state, cv: &self.state_cv };
        let started = Instant::now();
        let result = self.run_inner(&request, &manifest, started);
        if let Err(error) = &result {
            let root = self.state.lock().map_err(poison)?.transcript_root;
            let _ = self.journal.append(&JournalEvent::MissionAborted {
                mission_id: request.mission_id.clone(), class: error.class,
                disposition: error.disposition(), elapsed_ms: millis(started.elapsed()),
                transcript_root: root, wall_ms: unix_ms(),
                mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
        }
        result
    }

    fn run_inner(&self, request: &MissionRequest, manifest: &IntegrityManifest,
        started: Instant) -> Result<RunReport, RunnerError> {
        let manifest_receipt = self.manifest_verifier.verify(manifest)?;
        let services = self.bootstrap.initialize(manifest, request)?;
        let maximum_turns = request.maximum_turns.unwrap_or(self.policy.maximum_turns);
        let transcript_root = self.transcript_root(request, &manifest_receipt, &services,
            maximum_turns)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.transcript_root = Some(transcript_root);
            if state.transcript_history.len() == self.policy.transcript_history_capacity {
                state.transcript_history.pop_front();
            }
            state.transcript_history.push_back(transcript_root);
        }
        self.journal.append(&JournalEvent::RunnerStarted {
            mission_id: request.mission_id.clone(), environment: request.environment.clone(),
            dry_run: request.dry_run, maximum_turns,
            manifest_digest: manifest_receipt.manifest_digest,
            transcript_root, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed())
        }, self.policy.journal_timeout)?;
        if request.dry_run {
            self.journal.append(&JournalEvent::DryRunCompleted {
                mission_id: request.mission_id.clone(), transcript_root,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed())
            }, self.policy.journal_timeout)?;
            self.journal.flush(self.policy.journal_timeout)?;
            self.bootstrap.shutdown(self.policy.shutdown_timeout)?;
            return Ok(RunReport { disposition: ExitDisposition::Success,
                mission_id: request.mission_id.clone(), dry_run: true,
                turns_used: None, elapsed_ms: millis(started.elapsed()), transcript_root });
        }
        let execution = services.agent.execute(&request.objective, maximum_turns)?;
        self.journal.append(&JournalEvent::MissionSucceeded {
            mission_id: request.mission_id.clone(), turns_used: execution.turns_used,
            elapsed_ms: millis(started.elapsed()), transcript_root,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed())
        }, self.policy.journal_timeout)?;
        self.journal.flush(self.policy.journal_timeout)?;
        self.bootstrap.shutdown(self.policy.shutdown_timeout)?;
        Ok(RunReport { disposition: ExitDisposition::Success,
            mission_id: request.mission_id.clone(), dry_run: false,
            turns_used: Some(execution.turns_used),
            elapsed_ms: millis(started.elapsed()), transcript_root })
    }

    fn transcript_root(&self, request: &MissionRequest, manifest: &ManifestReceipt,
        services: &BootstrapServices, maximum_turns: u32)
        -> Result<[u8; 32], RunnerError> {
        let turns = maximum_turns.to_be_bytes();
        let dry_run = [u8::from(request.dry_run)];
        let same_provider = [u8::from(
            request.executor_provider_id == request.observer_provider_id)];
        let seal = services.boot_seal.unwrap_or([0; 32]);
        Ok(self.digest.digest("mission-runner-transcript-v1", &[
            request.mission_id.as_bytes(), request.objective.as_bytes(),
            request.environment.as_bytes(), request.executor_provider_id.as_bytes(),
            request.observer_provider_id.as_bytes(), &turns, &dry_run,
            &same_provider, &manifest.manifest_digest, &seal,
        ]))
    }

    pub fn verify_transcript(&self, expected: [u8; 32])
        -> TranscriptVerification {
        let mut state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        if state.transcript_root == Some(expected) {
            state.mismatch_count = 0;
            return TranscriptVerification { ok: true, recoverable: false,
                mismatches: 0, threshold: self.policy.transcript_mismatch_threshold };
        }
        state.mismatch_count = state.mismatch_count.saturating_add(1);
        let recoverable = state.mismatch_count <= self.policy.transcript_mismatch_threshold;
        if !recoverable { state.healthy = false; }
        TranscriptVerification { ok: false, recoverable,
            mismatches: state.mismatch_count,
            threshold: self.policy.transcript_mismatch_threshold }
    }

    pub fn transcript_root_value(&self) -> Option<[u8; 32]> {
        self.state.lock().ok().and_then(|state| state.transcript_root)
    }

    pub fn status(&self) -> RunnerStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RunnerStatus { component: "MissionRunner", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, running: state.running,
            mission_id: state.mission_id.clone(), transcript_root: state.transcript_root,
            transcript_history_len: state.transcript_history.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    pub fn shutdown(&self) -> Result<(), RunnerError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.running { state = self.state_cv.wait(state).map_err(poison)?; }
        let mission_id = state.mission_id.clone();
        drop(state);
        let result = self.journal.append(&JournalEvent::RunnerFlushed {
            mission_id, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed())
        }, self.policy.journal_timeout)
            .and_then(|_| self.journal.flush(self.policy.journal_timeout))
            .and_then(|_| self.bootstrap.shutdown(self.policy.shutdown_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn ensure_running(&self) -> Result<(), RunnerError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(RunnerError::new(FailureClass::ShuttingDown,
                "mission runner is shut down", false))
        } else { Ok(()) }
    }
}

struct RunGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.running = false;
            self.cv.notify_all();
        }
    }
}
fn validate_request(request: &MissionRequest, policy: &RunnerPolicy)
    -> Result<(), RunnerError> {
    validated(&request.mission_id, policy.max_identifier_len)?;
    validated(&request.objective, policy.max_identifier_len * 8)?;
    validated(&request.environment, policy.max_identifier_len)?;
    validated(&request.executor_provider_id, policy.max_identifier_len)?;
    validated(&request.observer_provider_id, policy.max_identifier_len)?;
    if request.maximum_turns == Some(0) {
        return Err(RunnerError::new(FailureClass::Configuration,
            "maximum turns must be greater than zero", false));
    }
    if request.executor_provider_id == request.observer_provider_id
        && !policy.allow_same_provider {
        return Err(RunnerError::new(FailureClass::Configuration,
            "executor and observer providers must be independent", false));
    }
    Ok(())
}
fn validated(value: &str, max: usize) -> Result<String, RunnerError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(RunnerError::new(FailureClass::Configuration,
            "identifier is empty, oversized, or contains controls", false))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> RunnerError {
    RunnerError::new(FailureClass::Runtime, "mission-runner lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
