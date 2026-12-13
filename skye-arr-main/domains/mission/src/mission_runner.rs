//! Runtime-neutral mission runner.
//!
//! Validates a mission request and integrity manifest, checks an operator lock before
//! bootstrap, requires configured executor and observer providers, invokes bootstrap,
//! records a canonical transcript commitment, optionally performs a dry run, executes
//! the mission, and returns a typed exit disposition. The application binary owns CLI
//! parsing, signal handlers, stderr/stdout, and process termination.
//!
//! Posture: Validates a request and a manifest, checks the operator lock, and invokes bootstrap only when that lock passes. skye does not call this runner. It does not broadcast.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

#[doc = "VERSION."] pub const VERSION: &str = "3.0-rust";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
#[doc = "Exit Disposition."] pub enum ExitDisposition {
    #[doc = "Success."] Success = 0,
    #[doc = "Runtime Crash."] RuntimeCrash = 1,
    #[doc = "Configuration Error."] ConfigurationError = 2,
    #[doc = "Integrity Failure."] IntegrityFailure = 3,
    #[doc = "Drift Exhaustion."] DriftExhaustion = 4,
    #[doc = "Operator Lockout."] OperatorLockout = 5,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Failure Class."] pub enum FailureClass {
    #[doc = "Configuration."] Configuration,
    #[doc = "Integrity."] Integrity,
    #[doc = "Drift."] Drift,
    #[doc = "Operator Lock."] OperatorLock,
    #[doc = "Sandbox."] Sandbox,
    #[doc = "Runtime."] Runtime,
    #[doc = "Shutting Down."] ShuttingDown,
}
#[derive(Clone, Debug)]
#[doc = "Runner Error."] pub struct RunnerError {
    #[doc = "Class."] pub class: FailureClass,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl RunnerError {
    #[doc = "New."] pub fn new(class: FailureClass, message: impl Into<String>, retryable: bool) -> Self {
        Self { class, message: bounded(message.into(), 512), retryable }
    }
    #[doc = "Disposition."] pub fn disposition(&self) -> ExitDisposition {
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
#[doc = "Runner Policy."] pub struct RunnerPolicy {
    #[doc = "Maximum turns."] pub maximum_turns: u32,
    #[doc = "Allow same provider."] pub allow_same_provider: bool,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Shutdown timeout."] pub shutdown_timeout: Duration,
    #[doc = "Transcript history capacity."] pub transcript_history_capacity: usize,
    #[doc = "Transcript mismatch threshold."] pub transcript_mismatch_threshold: u32,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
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
#[doc = "Mission Request."] pub struct MissionRequest {
    #[doc = "Mission id."] pub mission_id: String,
    #[doc = "Objective."] pub objective: String,
    #[doc = "Environment."] pub environment: String,
    #[doc = "Executor provider id."] pub executor_provider_id: String,
    #[doc = "Observer provider id."] pub observer_provider_id: String,
    #[doc = "Maximum turns."] pub maximum_turns: Option<u32>,
    #[doc = "Dry run."] pub dry_run: bool,
}
#[derive(Clone, Debug)]
#[doc = "Integrity Manifest."] pub struct IntegrityManifest {
    #[doc = "Entries."] pub entries: BTreeMap<String, String>,
    /// Ed25519 signature over the canonical manifest, hex-encoded.
    pub ed25519_signature: String,
    /// ML-DSA-65 signature over the canonical manifest, hex-encoded.
    pub ml_dsa_65_signature: String,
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
        // A SHA-256-only manifest is not accepted: both signatures of the
        // dual-signed baseline must be present and hex-encoded.
        for (name, signature) in [("ed25519", &self.ed25519_signature),
            ("ml-dsa-65", &self.ml_dsa_65_signature)] {
            if signature.is_empty()
                || signature.len() % 2 != 0
                || !signature.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(RunnerError::new(FailureClass::Integrity,
                    format!("manifest is missing a valid {name} signature"), false));
            }
        }
        Ok(())
    }
}

#[doc = "Contract for operator lock source."] pub trait OperatorLockSource: Send + Sync + 'static {
    #[doc = "Lock reason."] fn lock_reason(&self) -> Result<Option<String>, RunnerError>;
}
#[doc = "Contract for manifest verifier."] pub trait ManifestVerifier: Send + Sync + 'static {
    #[doc = "Verify."] fn verify(&self, manifest: &IntegrityManifest) -> Result<ManifestReceipt, RunnerError>;
    /// Whether this verifier checks the dual-signed Ed25519 + ML-DSA-65
    /// baseline produced by the integrity adapter. A verifier that does not
    /// is refused before bootstrap.
    fn verifies_dual_signed_baseline(&self) -> bool;
}
#[derive(Clone, Debug)]
#[doc = "Manifest Receipt."] pub struct ManifestReceipt { #[doc = "Manifest digest."] pub manifest_digest: [u8; 32], #[doc = "Dual signed."] pub dual_signed: bool }

#[doc = "Contract for mission agent."] pub trait MissionAgent: Send + Sync + 'static {
    #[doc = "Execute."] fn execute(&self, objective: &str, maximum_turns: u32)
        -> Result<MissionExecution, RunnerError>;
}
#[derive(Clone, Debug)]
#[doc = "Mission Execution."] pub struct MissionExecution {
    #[doc = "Turns used."] pub turns_used: u32,
    #[doc = "Summary."] pub summary: String,
}
#[derive(Clone)]
#[doc = "Bootstrap Services."] pub struct BootstrapServices {
    #[doc = "Agent."] pub agent: Arc<dyn MissionAgent>,
    #[doc = "Boot seal."] pub boot_seal: Option<[u8; 32]>,
}
#[doc = "Contract for bootstrap."] pub trait Bootstrap: Send + Sync + 'static {
    #[doc = "Initialize."] fn initialize(&self, manifest: &IntegrityManifest, request: &MissionRequest)
        -> Result<BootstrapServices, RunnerError>;
    #[doc = "Shutdown."] fn shutdown(&self, timeout: Duration) -> Result<(), RunnerError>;
}

#[doc = "Contract for digest provider."] pub trait DigestProvider: Send + Sync + 'static {
    #[doc = "Digest."] fn digest(&self, domain: &'static str, fields: &[&[u8]]) -> [u8; 32];
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Runner Started."] RunnerStarted { #[doc = "Mission id."] mission_id: String, #[doc = "Environment."] environment: String, #[doc = "Dry run."] dry_run: bool,
        #[doc = "Maximum turns."] maximum_turns: u32, #[doc = "Manifest digest."] manifest_digest: [u8; 32],
        #[doc = "Transcript root."] transcript_root: [u8; 32], #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Mission Succeeded."] MissionSucceeded { #[doc = "Mission id."] mission_id: String, #[doc = "Turns used."] turns_used: u32,
        #[doc = "Elapsed ms."] elapsed_ms: u64, #[doc = "Transcript root."] transcript_root: [u8; 32], #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Mission Aborted."] MissionAborted { #[doc = "Mission id."] mission_id: String, #[doc = "Class."] class: FailureClass,
        #[doc = "Disposition."] disposition: ExitDisposition, #[doc = "Elapsed ms."] elapsed_ms: u64,
        #[doc = "Transcript root."] transcript_root: Option<[u8; 32]>, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Dry Run Completed."] DryRunCompleted { #[doc = "Mission id."] mission_id: String, #[doc = "Transcript root."] transcript_root: [u8; 32],
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Runner Flushed."] RunnerFlushed { #[doc = "Mission id."] mission_id: Option<String>, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), RunnerError>;
    #[doc = "Flush."] fn flush(&self, timeout: Duration) -> Result<(), RunnerError>;
}

#[derive(Clone, Debug)]
#[doc = "Run Report."] pub struct RunReport {
    #[doc = "Disposition."] pub disposition: ExitDisposition,
    #[doc = "Mission id."] pub mission_id: String,
    #[doc = "Dry run."] pub dry_run: bool,
    #[doc = "Turns used."] pub turns_used: Option<u32>,
    #[doc = "Elapsed ms."] pub elapsed_ms: u64,
    #[doc = "Transcript root."] pub transcript_root: [u8; 32],
}
#[derive(Clone, Debug)]
#[doc = "Transcript Verification."] pub struct TranscriptVerification {
    #[doc = "Ok."] pub ok: bool,
    #[doc = "Recoverable."] pub recoverable: bool,
    #[doc = "Mismatches."] pub mismatches: u32,
    #[doc = "Threshold."] pub threshold: u32,
}
#[derive(Clone, Debug)]
#[doc = "Runner Status."] pub struct RunnerStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Running."] pub running: bool,
    #[doc = "Mission id."] pub mission_id: Option<String>,
    #[doc = "Transcript root."] pub transcript_root: Option<[u8; 32]>,
    #[doc = "Transcript history len."] pub transcript_history_len: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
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

#[doc = "Mission Runner."] pub struct MissionRunner {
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
    #[doc = "New."] pub fn new(operator_lock: Arc<dyn OperatorLockSource>,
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

    #[doc = "Run."] pub fn run(&self, request: MissionRequest, manifest: IntegrityManifest)
        -> Result<RunReport, RunnerError> {
        self.ensure_running()?;
        validate_request(&request, &self.policy)?;
        manifest.validate(self.policy.max_identifier_len)?;
        if !self.manifest_verifier.verifies_dual_signed_baseline() {
            return Err(RunnerError::new(FailureClass::Integrity,
                "manifest verifier is not checking the dual-signed baseline", false));
        }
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
        if !manifest_receipt.dual_signed {
            return Err(RunnerError::new(FailureClass::Integrity,
                "manifest receipt is not from the dual-signed baseline", false));
        }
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

    #[doc = "Verify transcript."] pub fn verify_transcript(&self, expected: [u8; 32])
        -> TranscriptVerification {
        let mut state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        let matches = state.transcript_root
            .map(|root| bool::from(root.ct_eq(&expected)))
            .unwrap_or(false);
        if matches {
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

    #[doc = "Transcript root value."] pub fn transcript_root_value(&self) -> Option<[u8; 32]> {
        self.state.lock().ok().and_then(|state| state.transcript_root)
    }

    #[doc = "Status."] pub fn status(&self) -> RunnerStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RunnerStatus { component: "MissionRunner", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, running: state.running,
            mission_id: state.mission_id.clone(), transcript_root: state.transcript_root,
            transcript_history_len: state.transcript_history.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Shutdown."] pub fn shutdown(&self) -> Result<(), RunnerError> {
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

#[cfg(test)]
mod tests {
    use super::*;

    struct NoLock;
    impl OperatorLockSource for NoLock {
        fn lock_reason(&self) -> Result<Option<String>, RunnerError> { Ok(None) }
    }

    struct Verifier { reports_dual: bool, receipt_dual: bool }
    impl ManifestVerifier for Verifier {
        fn verify(&self, _manifest: &IntegrityManifest) -> Result<ManifestReceipt, RunnerError> {
            Ok(ManifestReceipt { manifest_digest: [7; 32], dual_signed: self.receipt_dual })
        }
        fn verifies_dual_signed_baseline(&self) -> bool { self.reports_dual }
    }

    struct NoopAgent;
    impl MissionAgent for NoopAgent {
        fn execute(&self, _objective: &str, _maximum_turns: u32)
            -> Result<MissionExecution, RunnerError> {
            Ok(MissionExecution { turns_used: 1, summary: "ok".into() })
        }
    }

    struct NoopBootstrap;
    impl Bootstrap for NoopBootstrap {
        fn initialize(&self, _manifest: &IntegrityManifest, _request: &MissionRequest)
            -> Result<BootstrapServices, RunnerError> {
            Ok(BootstrapServices { agent: Arc::new(NoopAgent), boot_seal: None })
        }
        fn shutdown(&self, _timeout: Duration) -> Result<(), RunnerError> { Ok(()) }
    }

    struct FixedDigest;
    impl DigestProvider for FixedDigest {
        fn digest(&self, _domain: &'static str, _fields: &[&[u8]]) -> [u8; 32] { [1; 32] }
    }

    struct NoopJournal;
    impl Journal for NoopJournal {
        fn append(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), RunnerError> { Ok(()) }
        fn flush(&self, _timeout: Duration) -> Result<(), RunnerError> { Ok(()) }
    }

    fn manifest() -> IntegrityManifest {
        IntegrityManifest {
            entries: BTreeMap::from([("src/lib.rs".into(), "ab".repeat(32))]),
            ed25519_signature: "cd".repeat(64),
            ml_dsa_65_signature: "ef".repeat(64),
        }
    }

    fn request() -> MissionRequest {
        MissionRequest { mission_id: "m1".into(), objective: "observe".into(),
            environment: "operator".into(), executor_provider_id: "exec".into(),
            observer_provider_id: "watch".into(), maximum_turns: Some(1), dry_run: true }
    }

    fn runner(verifier: Verifier) -> MissionRunner {
        match MissionRunner::new(Arc::new(NoLock), Arc::new(verifier),
            Arc::new(NoopBootstrap), Arc::new(FixedDigest), Arc::new(NoopJournal),
            RunnerPolicy::default()) {
            Ok(runner) => runner,
            Err(_) => unreachable!("test runner must construct"),
        }
    }

    #[test]
    fn sha256_only_manifest_is_rejected() {
        let runner = runner(Verifier { reports_dual: true, receipt_dual: true });
        let bare = IntegrityManifest { ed25519_signature: String::new(),
            ml_dsa_65_signature: String::new(), ..manifest() };
        let error = match runner.run(request(), bare) {
            Err(error) => error,
            Ok(_) => unreachable!("unsigned manifest must not run"),
        };
        assert_eq!(error.class, FailureClass::Integrity);
        let one_signed = IntegrityManifest { ml_dsa_65_signature: String::new(),
            ..manifest() };
        assert!(runner.run(request(), one_signed).is_err());
    }

    #[test]
    fn verifier_not_checking_dual_signed_baseline_is_refused() {
        let runner = runner(Verifier { reports_dual: false, receipt_dual: true });
        let error = match runner.run(request(), manifest()) {
            Err(error) => error,
            Ok(_) => unreachable!("non-dual verifier must be refused"),
        };
        assert_eq!(error.class, FailureClass::Integrity);
        assert_eq!(error.disposition(), ExitDisposition::IntegrityFailure);
    }

    #[test]
    fn receipt_without_dual_signed_proof_is_refused() {
        let runner = runner(Verifier { reports_dual: true, receipt_dual: false });
        let error = match runner.run(request(), manifest()) {
            Err(error) => error,
            Ok(_) => unreachable!("non-dual receipt must be refused"),
        };
        assert_eq!(error.class, FailureClass::Integrity);
    }

    #[test]
    fn dual_signed_baseline_mission_runs() {
        let runner = runner(Verifier { reports_dual: true, receipt_dual: true });
        match runner.run(request(), manifest()) {
            Ok(report) => {
                assert_eq!(report.disposition, ExitDisposition::Success);
                assert!(report.dry_run);
            }
            Err(error) => unreachable!("dual-signed mission must run: {error}"),
        }
    }
}
