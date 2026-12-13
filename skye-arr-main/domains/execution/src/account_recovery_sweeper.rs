//! Chain-neutral empty-account recovery sweeper.
//!
//! Scans configured account programs for recoverable zero-balance accounts, records
//! recovery intent before execution, submits bounded batches through an injected
//! executor, confirms results, and persists completed account identities.
//!
//! Scheduling belongs to the application runtime. Call `sweep_once()` periodically.
//!
//! Posture: Plans recovery of an empty account. skye does not call it. A plan is not a submitted transaction.

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";

#[derive(Clone, Debug)]
#[doc = "Recovery Policy."] pub struct RecoveryPolicy {
    #[doc = "Batch size."] pub batch_size: usize,
    #[doc = "Maximum accounts per sweep."] pub maximum_accounts_per_sweep: usize,
    #[doc = "Completed capacity."] pub completed_capacity: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Scan timeout."] pub scan_timeout: Duration,
    #[doc = "Execution timeout."] pub execution_timeout: Duration,
    #[doc = "Confirmation timeout."] pub confirmation_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Inter batch delay."] pub inter_batch_delay: Duration,
    #[doc = "Priority fee atomic."] pub priority_fee_atomic: u128,
    #[doc = "Compute limit."] pub compute_limit: u64,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self {
            batch_size: 8,
            maximum_accounts_per_sweep: 512,
            completed_capacity: 4_096,
            emergency_capacity: 512,
            scan_timeout: Duration::from_secs(10),
            execution_timeout: Duration::from_secs(20),
            confirmation_timeout: Duration::from_secs(30),
            journal_timeout: Duration::from_secs(2),
            persistence_timeout: Duration::from_secs(5),
            inter_batch_delay: Duration::from_secs(2),
            priority_fee_atomic: 50_000,
            compute_limit: 300_000,
            max_identifier_len: 256,
        }
    }
}
impl RecoveryPolicy {
    fn validate(mut self) -> Result<Self, RecoveryError> {
        if self.batch_size == 0 || self.maximum_accounts_per_sweep == 0
            || self.scan_timeout.is_zero() || self.execution_timeout.is_zero()
            || self.confirmation_timeout.is_zero() || self.journal_timeout.is_zero()
            || self.persistence_timeout.is_zero() || self.compute_limit == 0
        {
            return Err(RecoveryError::invalid("invalid account-recovery policy"));
        }
        self.batch_size = self.batch_size.clamp(1, 256);
        self.maximum_accounts_per_sweep = self.maximum_accounts_per_sweep.clamp(1, 100_000);
        self.completed_capacity = self.completed_capacity.clamp(1, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Scan."] Scan,
    #[doc = "Signing."] Signing,
    #[doc = "Broadcast."] Broadcast,
    #[doc = "Confirmation."] Confirmation,
    #[doc = "Persistence."] Persistence,
    #[doc = "Capacity."] Capacity,
    #[doc = "Arithmetic."] Arithmetic,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Recovery Error."] pub struct RecoveryError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl RecoveryError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for RecoveryError {}

#[derive(Clone, Debug)]
#[doc = "Recoverable Account."] pub struct RecoverableAccount {
    #[doc = "Account id."] pub account_id: String,
    #[doc = "Program id."] pub program_id: String,
    #[doc = "Owner id."] pub owner_id: String,
    #[doc = "Balance atomic."] pub balance_atomic: u128,
    #[doc = "Recoverable reserve atomic."] pub recoverable_reserve_atomic: u128,
}
impl RecoverableAccount {
    fn validate(&self, policy: &RecoveryPolicy, expected_owner: &str)
        -> Result<(), RecoveryError> {
        validated(&self.account_id, policy.max_identifier_len)?;
        validated(&self.program_id, policy.max_identifier_len)?;
        validated(&self.owner_id, policy.max_identifier_len)?;
        if self.owner_id != expected_owner {
            return Err(RecoveryError::invalid("recoverable account owner does not match wallet"));
        }
        if self.balance_atomic != 0 {
            return Err(RecoveryError::invalid("only zero-balance accounts are recoverable"));
        }
        Ok(())
    }
}

#[doc = "Contract for account scanner."] pub trait AccountScanner: Send + Sync + 'static {
    #[doc = "Scan zero balance accounts."] fn scan_zero_balance_accounts(&self, owner_id: &str, program_id: &str,
        limit: usize, timeout: Duration) -> Result<Vec<RecoverableAccount>, RecoveryError>;
}
#[derive(Clone, Debug)]
#[doc = "Recovery Batch Intent."] pub struct RecoveryBatchIntent {
    #[doc = "Operation id."] pub operation_id: String,
    #[doc = "Owner id."] pub owner_id: String,
    #[doc = "Accounts."] pub accounts: Vec<RecoverableAccount>,
    #[doc = "Expected recovery atomic."] pub expected_recovery_atomic: u128,
    #[doc = "Priority fee atomic."] pub priority_fee_atomic: u128,
    #[doc = "Compute limit."] pub compute_limit: u64,
}
#[derive(Clone, Debug)]
#[doc = "Broadcast Receipt."] pub struct BroadcastReceipt {
    #[doc = "Transaction id."] pub transaction_id: String,
}
#[derive(Clone, Debug)]
#[doc = "Confirmation Receipt."] pub struct ConfirmationReceipt {
    #[doc = "Confirmed."] pub confirmed: bool,
    #[doc = "Failure reason."] pub failure_reason: Option<String>,
}
#[doc = "Contract for recovery executor."] pub trait RecoveryExecutor: Send + Sync + 'static {
    #[doc = "Broadcast."] fn broadcast(&self, intent: &RecoveryBatchIntent, timeout: Duration)
        -> Result<BroadcastReceipt, RecoveryError>;
    #[doc = "Confirm."] fn confirm(&self, receipt: &BroadcastReceipt, timeout: Duration)
        -> Result<ConfirmationReceipt, RecoveryError>;
}
#[doc = "Contract for sleeper."] pub trait Sleeper: Send + Sync + 'static {
    #[doc = "Sleep."] fn sleep(&self, duration: Duration);
}

#[derive(Clone, Debug)]
#[doc = "Stored Recovery State."] pub struct StoredRecoveryState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Completed accounts."] pub completed_accounts: Vec<String>,
    #[doc = "Saved wall ms."] pub saved_wall_ms: u64,
}
#[doc = "Contract for recovery state store."] pub trait RecoveryStateStore: Send + Sync + 'static {
    #[doc = "Load."] fn load(&self, timeout: Duration) -> Result<Option<StoredRecoveryState>, RecoveryError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredRecoveryState, timeout: Duration)
        -> Result<(), RecoveryError>;
}

#[derive(Clone, Debug, Default)]
#[doc = "Recovery Stats."] pub struct RecoveryStats {
    #[doc = "Total sweeps."] pub total_sweeps: u64,
    #[doc = "Total scanned."] pub total_scanned: u64,
    #[doc = "Total closed."] pub total_closed: u64,
    #[doc = "Total recovered atomic."] pub total_recovered_atomic: u128,
    #[doc = "Total batches."] pub total_batches: u64,
    #[doc = "Total failed."] pub total_failed: u64,
    #[doc = "Last sweep wall ms."] pub last_sweep_wall_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Owner id."] owner_id: String, #[doc = "Programs."] programs: usize, #[doc = "Completed."] completed: usize,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Sweep Started."] SweepStarted { #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Scan Failed."] ScanFailed { #[doc = "Program id."] program_id: String, #[doc = "Error kind."] error_kind: ErrorKind,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Batch Intent."] BatchIntent { #[doc = "Batch Intent."] intent: RecoveryBatchIntent, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Batch Completed."] BatchCompleted { #[doc = "Operation id."] operation_id: String, #[doc = "Transaction id."] transaction_id: String,
        #[doc = "Closed count."] closed_count: usize, #[doc = "Recovered atomic."] recovered_atomic: u128, #[doc = "Latency ms."] latency_ms: u64,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Batch Failed."] BatchFailed { #[doc = "Operation id."] operation_id: String, #[doc = "Transaction id."] transaction_id: Option<String>,
        #[doc = "Error kind."] error_kind: ErrorKind, #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: RecoveryStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), RecoveryError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), RecoveryError>;
}

#[derive(Clone, Debug, Default)]
#[doc = "Sweep Outcome."] pub struct SweepOutcome {
    #[doc = "Scanned."] pub scanned: usize,
    #[doc = "Eligible."] pub eligible: usize,
    #[doc = "Closed."] pub closed: usize,
    #[doc = "Recovered atomic."] pub recovered_atomic: u128,
    #[doc = "Failed batches."] pub failed_batches: usize,
}
#[derive(Clone, Debug)]
#[doc = "Recovery Status."] pub struct RecoveryStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Sweep running."] pub sweep_running: bool,
    #[doc = "Owner id."] pub owner_id: String,
    #[doc = "Programs."] pub programs: usize,
    #[doc = "Completed accounts."] pub completed_accounts: usize,
    #[doc = "Stats."] pub stats: RecoveryStats,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    completed: HashSet<String>,
    completed_order: VecDeque<String>,
    stats: RecoveryStats,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    sweep_running: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), RecoveryError>>,
}

#[doc = "Account Recovery Sweeper."] pub struct AccountRecoverySweeper {
    owner_id: String,
    program_ids: Vec<String>,
    scanner: Arc<dyn AccountScanner>,
    executor: Arc<dyn RecoveryExecutor>,
    sleeper: Arc<dyn Sleeper>,
    store: Arc<dyn RecoveryStateStore>,
    journal: Arc<dyn Journal>,
    policy: RecoveryPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl AccountRecoverySweeper {
    #[allow(clippy::too_many_arguments)]
    #[doc = "New."] pub fn new(owner_id: impl Into<String>, program_ids: Vec<String>,
        scanner: Arc<dyn AccountScanner>, executor: Arc<dyn RecoveryExecutor>,
        sleeper: Arc<dyn Sleeper>, store: Arc<dyn RecoveryStateStore>,
        journal: Arc<dyn Journal>, policy: RecoveryPolicy)
        -> Result<Self, RecoveryError> {
        let policy = policy.validate()?;
        let owner_id = validated(&owner_id.into(), policy.max_identifier_len)?;
        if program_ids.is_empty() {
            return Err(RecoveryError::invalid("at least one account program is required"));
        }
        let mut unique = HashSet::new();
        let mut programs = Vec::new();
        for program in program_ids {
            let program = validated(&program, policy.max_identifier_len)?;
            if unique.insert(program.clone()) { programs.push(program); }
        }
        let mut completed = HashSet::new();
        let mut completed_order = VecDeque::new();
        if let Some(saved) = store.load(policy.persistence_timeout)? {
            for id in saved.completed_accounts.into_iter().take(policy.completed_capacity) {
                let id = validated(&id, policy.max_identifier_len)?;
                if completed.insert(id.clone()) { completed_order.push_back(id); }
            }
        }
        let engine = Self { owner_id: owner_id.clone(), program_ids: programs,
            scanner, executor, sleeper, store, journal, policy,
            state: Mutex::new(State { completed, completed_order,
                stats: RecoveryStats::default(), emergency: VecDeque::new(),
                healthy: true, shutting_down: false, sweep_running: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() };
        let completed = engine.state.lock().map_err(poison)?.completed.len();
        engine.journal_or_buffer(JournalEvent::Initialized { owner_id,
            programs: engine.program_ids.len(), completed,
            wall_ms: unix_ms(), mono_ms: millis(engine.started.elapsed()) })?;
        Ok(engine)
    }

    #[doc = "Sweep once."] pub fn sweep_once(&self) -> Result<SweepOutcome, RecoveryError> {
        self.ensure_running()?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.sweep_running {
                return Err(RecoveryError::new(ErrorKind::Capacity,
                    "account-recovery sweep is already running", true));
            }
            state.sweep_running = true;
            state.stats.total_sweeps = state.stats.total_sweeps.saturating_add(1);
            state.stats.last_sweep_wall_ms = unix_ms();
        }
        let guard = SweepGuard { state: &self.state, cv: &self.state_cv };
        self.journal_or_buffer(JournalEvent::SweepStarted {
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        let result = self.perform_sweep();
        drop(guard);
        result
    }

    fn perform_sweep(&self) -> Result<SweepOutcome, RecoveryError> {
        let mut outcome = SweepOutcome::default();
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for program_id in &self.program_ids {
            if self.state.lock().map_err(poison)?.shutting_down { break; }
            match self.scanner.scan_zero_balance_accounts(&self.owner_id, program_id,
                self.policy.maximum_accounts_per_sweep, self.policy.scan_timeout) {
                Ok(accounts) => {
                    outcome.scanned = outcome.scanned.saturating_add(accounts.len());
                    for account in accounts {
                        if candidates.len() >= self.policy.maximum_accounts_per_sweep { break; }
                        match account.validate(&self.policy, &self.owner_id) {
                            Ok(()) => {
                                let completed = self.state.lock().map_err(poison)?
                                    .completed.contains(&account.account_id);
                                if !completed && seen.insert(account.account_id.clone()) {
                                    candidates.push(account);
                                }
                            }
                            Err(_) => {
                                let mut state = self.state.lock().map_err(poison)?;
                                state.stats.total_failed = state.stats.total_failed.saturating_add(1);
                            }
                        }
                    }
                }
                Err(error) => {
                    {
                        let mut state = self.state.lock().map_err(poison)?;
                        state.stats.total_failed = state.stats.total_failed.saturating_add(1);
                    }
                    self.journal_or_buffer(JournalEvent::ScanFailed {
                        program_id: program_id.clone(), error_kind: error.kind,
                        wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
                }
            }
        }
        outcome.eligible = candidates.len();
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.total_scanned = state.stats.total_scanned
                .saturating_add(u64::try_from(outcome.scanned).unwrap_or(u64::MAX));
        }
        for (index, batch) in candidates.chunks(self.policy.batch_size).enumerate() {
            if self.state.lock().map_err(poison)?.shutting_down { break; }
            match self.close_batch(batch.to_vec()) {
                Ok((closed, recovered)) => {
                    outcome.closed = outcome.closed.saturating_add(closed);
                    outcome.recovered_atomic = outcome.recovered_atomic.checked_add(recovered)
                        .ok_or_else(|| RecoveryError::new(ErrorKind::Arithmetic,
                            "sweep recovery total overflow", false))?;
                }
                Err(_) => outcome.failed_batches = outcome.failed_batches.saturating_add(1),
            }
            if index + 1 < candidates.len().div_ceil(self.policy.batch_size)
                && !self.policy.inter_batch_delay.is_zero() {
                self.sleeper.sleep(self.policy.inter_batch_delay);
            }
        }
        self.persist()?;
        Ok(outcome)
    }

    fn close_batch(&self, accounts: Vec<RecoverableAccount>)
        -> Result<(usize, u128), RecoveryError> {
        let expected = accounts.iter().try_fold(0u128, |sum, account|
            sum.checked_add(account.recoverable_reserve_atomic).ok_or_else(||
                RecoveryError::new(ErrorKind::Arithmetic,
                    "batch recovery amount overflow", false)))?;
        let operation_id = format!("recovery-{}-{}", unix_ms(), accounts.len());
        let intent = RecoveryBatchIntent { operation_id: operation_id.clone(),
            owner_id: self.owner_id.clone(), accounts: accounts.clone(),
            expected_recovery_atomic: expected,
            priority_fee_atomic: self.policy.priority_fee_atomic,
            compute_limit: self.policy.compute_limit };
        self.journal_or_buffer(JournalEvent::BatchIntent { intent: intent.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        let started = Instant::now();
        let broadcast = match self.executor.broadcast(&intent, self.policy.execution_timeout) {
            Ok(value) => value,
            Err(error) => {
                self.record_batch_failure(&operation_id, None, error.kind, started.elapsed())?;
                return Err(error);
            }
        };
        let confirmation = match self.executor.confirm(&broadcast, self.policy.confirmation_timeout) {
            Ok(value) => value,
            Err(error) => {
                self.record_batch_failure(&operation_id,
                    Some(broadcast.transaction_id.clone()), error.kind, started.elapsed())?;
                return Err(error);
            }
        };
        if !confirmation.confirmed {
            let error = RecoveryError::new(ErrorKind::Confirmation,
                confirmation.failure_reason.unwrap_or_else(|| "recovery transaction not confirmed".into()),
                true);
            self.record_batch_failure(&operation_id,
                Some(broadcast.transaction_id.clone()), error.kind, started.elapsed())?;
            return Err(error);
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            for account in &accounts {
                insert_completed(&mut state, account.account_id.clone(),
                    self.policy.completed_capacity);
            }
            state.stats.total_closed = state.stats.total_closed
                .saturating_add(u64::try_from(accounts.len()).unwrap_or(u64::MAX));
            state.stats.total_recovered_atomic = state.stats.total_recovered_atomic
                .checked_add(expected).ok_or_else(|| RecoveryError::new(
                    ErrorKind::Arithmetic, "lifetime recovery amount overflow", false))?;
            state.stats.total_batches = state.stats.total_batches.saturating_add(1);
        }
        self.journal_or_buffer(JournalEvent::BatchCompleted { operation_id,
            transaction_id: broadcast.transaction_id,
            closed_count: accounts.len(), recovered_atomic: expected,
            latency_ms: millis(started.elapsed()), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })?;
        self.persist()?;
        Ok((accounts.len(), expected))
    }

    fn record_batch_failure(&self, operation_id: &str, transaction_id: Option<String>,
        error_kind: ErrorKind, elapsed: Duration) -> Result<(), RecoveryError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.total_failed = state.stats.total_failed.saturating_add(1);
        }
        self.journal_or_buffer(JournalEvent::BatchFailed {
            operation_id: operation_id.to_owned(), transaction_id, error_kind,
            latency_ms: millis(elapsed), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })
    }

    #[doc = "Status."] pub fn status(&self) -> RecoveryStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RecoveryStatus { component: "AccountRecoverySweeper", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, sweep_running: state.sweep_running,
            owner_id: self.owner_id.clone(), programs: self.program_ids.len(),
            completed_accounts: state.completed.len(), stats: state.stats.clone(),
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), RecoveryError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.sweep_running { state = self.state_cv.wait(state).map_err(poison)?; }
        drop(state);
        let result = self.persist().and_then(|_| self.persist_emergency()).and_then(|_| {
            self.journal.log(&JournalEvent::Flushed { stats: self.status().stats,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
                self.policy.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn persist(&self) -> Result<(), RecoveryError> {
        let snapshot = {
            let state = self.state.lock().map_err(poison)?;
            StoredRecoveryState { version: VERSION,
                completed_accounts: state.completed_order.iter().cloned().collect(),
                saved_wall_ms: unix_ms() }
        };
        self.store.save_atomic(&snapshot, self.policy.persistence_timeout)
    }
    fn persist_emergency(&self) -> Result<(), RecoveryError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.policy.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }
    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), RecoveryError> {
        match self.journal.log(&event, self.policy.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.policy.emergency_capacity {
                    state.healthy = false;
                    return Err(RecoveryError::new(ErrorKind::Capacity,
                        "emergency journal full; recovery blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), RecoveryError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(RecoveryError::new(ErrorKind::ShuttingDown,
                "account-recovery sweeper is shut down", false))
        } else { Ok(()) }
    }
}

struct SweepGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for SweepGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.sweep_running = false;
            self.cv.notify_all();
        }
    }
}
fn insert_completed(state: &mut State, account_id: String, capacity: usize) {
    if state.completed.insert(account_id.clone()) {
        state.completed_order.push_back(account_id);
        while state.completed_order.len() > capacity {
            if let Some(oldest) = state.completed_order.pop_front() {
                state.completed.remove(&oldest);
            }
        }
    }
}
fn validated(value: &str, max: usize) -> Result<String, RecoveryError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(RecoveryError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> RecoveryError {
    RecoveryError::new(ErrorKind::Poisoned, "account-recovery lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Down;
    impl AccountScanner for Down {
        fn scan_zero_balance_accounts(&self, _owner_id: &str, _program_id: &str, _limit: usize, _timeout: Duration)
            -> Result<Vec<RecoverableAccount>, RecoveryError> {
            Err(RecoveryError::new(ErrorKind::Scan, "source down", true))
        }
    }
    struct Broadcasts(AtomicUsize);
    impl RecoveryExecutor for Broadcasts {
        fn broadcast(&self, _intent: &RecoveryBatchIntent, _timeout: Duration) -> Result<BroadcastReceipt, RecoveryError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(RecoveryError::new(ErrorKind::Broadcast, "must not broadcast", false))
        }
        fn confirm(&self, _receipt: &BroadcastReceipt, _timeout: Duration) -> Result<ConfirmationReceipt, RecoveryError> {
            Err(RecoveryError::new(ErrorKind::Confirmation, "must not confirm", false))
        }
    }
    struct NoSleep;
    impl Sleeper for NoSleep { fn sleep(&self, _duration: Duration) {} }
    struct Store;
    impl RecoveryStateStore for Store {
        fn load(&self, _timeout: Duration) -> Result<Option<StoredRecoveryState>, RecoveryError> { Ok(None) }
        fn save_atomic(&self, _state: &StoredRecoveryState, _timeout: Duration) -> Result<(), RecoveryError> { Ok(()) }
    }
    struct Quiet;
    impl Journal for Quiet {
        fn log(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), RecoveryError> { Ok(()) }
        fn persist_emergency_atomic(&self, _events: &[JournalEvent], _timeout: Duration) -> Result<(), RecoveryError> { Ok(()) }
    }

    #[test]
    fn a_failed_scan_does_not_broadcast() {
        let broadcasts = Arc::new(Broadcasts(AtomicUsize::new(0)));
        let sweeper = match AccountRecoverySweeper::new(
            "owner", vec!["program".into()], Arc::new(Down), Arc::clone(&broadcasts) as Arc<dyn RecoveryExecutor>,
            Arc::new(NoSleep), Arc::new(Store), Arc::new(Quiet), RecoveryPolicy::default(),
        ) {
            Ok(sweeper) => sweeper,
            Err(_) => unreachable!("sweeper must construct"),
        };
        let outcome = match sweeper.sweep_once() {
            Ok(outcome) => outcome,
            Err(_) => unreachable!("a failed scan is recorded, not fatal"),
        };
        assert_eq!(outcome.eligible, 0);
        assert_eq!(broadcasts.0.load(Ordering::SeqCst), 0);
    }
}
