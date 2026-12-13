//! Runtime-neutral global halt coordinator.
//!
//! Once triggered, the coordinator atomically blocks new work, journals the halt
//! before cleanup, runs every registered cleanup handler, records failures, and
//! returns a typed report. The application runtime owns process termination.
//!
//! Posture: Once triggered, new work is blocked and the halt is journaled before cleanup. skye does not construct it. The desk kill switch is desk.rs, which also cannot send.

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";

#[derive(Clone, Debug)]
#[doc = "Halt Policy."] pub struct HaltPolicy {
    #[doc = "Cleanup timeout."] pub cleanup_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Maximum handlers."] pub maximum_handlers: usize,
    #[doc = "History capacity."] pub history_capacity: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for HaltPolicy {
    fn default() -> Self {
        Self { cleanup_timeout: Duration::from_secs(10),
            journal_timeout: Duration::from_secs(2), maximum_handlers: 128,
            history_capacity: 256, max_identifier_len: 256 }
    }
}
impl HaltPolicy {
    fn validate(mut self) -> Result<Self, HaltError> {
        if self.cleanup_timeout.is_zero() || self.journal_timeout.is_zero()
            || self.maximum_handlers == 0 {
            return Err(HaltError::invalid("invalid global-halt policy"));
        }
        self.maximum_handlers = self.maximum_handlers.clamp(1, 10_000);
        self.history_capacity = self.history_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Capacity."] Capacity, #[doc = "Persistence."] Persistence, #[doc = "Cleanup."] Cleanup, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Halt Error."] pub struct HaltError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl HaltError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for HaltError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for HaltError {}

#[derive(Clone, Debug)]
#[doc = "Halt Request."] pub struct HaltRequest {
    #[doc = "Reason."] pub reason: String,
    #[doc = "Cumulative pnl atomic."] pub cumulative_pnl_atomic: i128,
    #[doc = "Context."] pub context: Vec<(String, String)>,
}
#[derive(Clone, Debug)]
#[doc = "Cleanup Result."] pub struct CleanupResult {
    #[doc = "Name."] pub name: String,
    #[doc = "Succeeded."] pub succeeded: bool,
    #[doc = "Detail."] pub detail: String,
    #[doc = "Elapsed ms."] pub elapsed_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Halt Report."] pub struct HaltReport {
    #[doc = "Reason."] pub reason: String,
    #[doc = "First trigger."] pub first_trigger: bool,
    #[doc = "Cleanup total."] pub cleanup_total: usize,
    #[doc = "Cleanup failures."] pub cleanup_failures: usize,
    #[doc = "Cleanup results."] pub cleanup_results: Vec<CleanupResult>,
    #[doc = "Halted wall ms."] pub halted_wall_ms: u64,
    #[doc = "Elapsed ms."] pub elapsed_ms: u64,
}

#[doc = "Contract for cleanup handler."] pub trait CleanupHandler: Send + Sync + 'static {
    #[doc = "Name."] fn name(&self) -> &'static str;
    #[doc = "Cleanup."] fn cleanup(&self, timeout: Duration) -> Result<(), HaltError>;
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Halt Triggered."] HaltTriggered { #[doc = "Reason."] reason: String, #[doc = "Cumulative pnl atomic."] cumulative_pnl_atomic: i128,
        #[doc = "Context."] context: Vec<(String, String)>, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Cleanup Completed."] CleanupCompleted { #[doc = "Result."] result: CleanupResult, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Halt Completed."] HaltCompleted { #[doc = "Report."] report: HaltReport, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Halted."] halted: bool, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), HaltError>;
    #[doc = "Flush."] fn flush(&self, timeout: Duration) -> Result<(), HaltError>;
}

#[derive(Clone, Debug)]
#[doc = "Halt Status."] pub struct HaltStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Ready."] pub ready: bool,
    #[doc = "Halted."] pub halted: bool,
    #[doc = "Halt reason."] pub halt_reason: Option<String>,
    #[doc = "Halted wall ms."] pub halted_wall_ms: Option<u64>,
    #[doc = "Cleanup handlers."] pub cleanup_handlers: usize,
    #[doc = "Cleanup running."] pub cleanup_running: bool,
    #[doc = "Cleanup failures."] pub cleanup_failures: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    handlers: Vec<Arc<dyn CleanupHandler>>,
    names: HashSet<String>,
    halted: bool,
    halt_reason: Option<String>,
    halted_wall_ms: Option<u64>,
    cleanup_running: bool,
    cleanup_failures: usize,
    history: VecDeque<CleanupResult>,
    report: Option<HaltReport>,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), HaltError>>,
}

#[doc = "System Halt."] pub struct SystemHalt {
    journal: Arc<dyn Journal>,
    policy: HaltPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl SystemHalt {
    #[doc = "New."] pub fn new(journal: Arc<dyn Journal>, policy: HaltPolicy)
        -> Result<Self, HaltError> {
        let policy = policy.validate()?;
        Ok(Self { journal, policy: policy.clone(), state: Mutex::new(State {
            handlers: Vec::with_capacity(policy.maximum_handlers),
            names: HashSet::with_capacity(policy.maximum_handlers), halted: false,
            halt_reason: None, halted_wall_ms: None, cleanup_running: false,
            cleanup_failures: 0,
            history: VecDeque::with_capacity(policy.history_capacity),
            report: None, shutting_down: false, flush_in_progress: false,
            flush_result: None }), state_cv: Condvar::new(),
            flush_cv: Condvar::new(), started: Instant::now() })
    }

    #[doc = "Register cleanup."] pub fn register_cleanup(&self, handler: Arc<dyn CleanupHandler>)
        -> Result<(), HaltError> {
        let name = validated(handler.name(), self.policy.max_identifier_len)?;
        let mut state = self.state.lock().map_err(poison)?;
        if state.halted || state.shutting_down {
            return Err(HaltError::new(ErrorKind::ShuttingDown,
                "cannot register cleanup after halt", false));
        }
        if state.handlers.len() >= self.policy.maximum_handlers {
            return Err(HaltError::new(ErrorKind::Capacity,
                "cleanup handler capacity exceeded", false));
        }
        if !state.names.insert(name) {
            return Err(HaltError::invalid("duplicate cleanup handler name"));
        }
        state.handlers.push(handler);
        Ok(())
    }

    #[doc = "Trigger."] pub fn trigger(&self, request: HaltRequest) -> Result<HaltReport, HaltError> {
        let reason = validated(&request.reason, self.policy.max_identifier_len)?;
        let (handlers, halted_wall_ms) = {
            let mut state = self.state.lock().map_err(poison)?;
            if state.halted {
                while state.cleanup_running {
                    state = self.state_cv.wait(state).map_err(poison)?;
                }
                return state.report.clone().ok_or_else(|| HaltError::new(
                    ErrorKind::Cleanup, "halt completed without report", false));
            }
            state.halted = true;
            state.shutting_down = true;
            state.cleanup_running = true;
            state.halt_reason = Some(reason.clone());
            let wall = unix_ms();
            state.halted_wall_ms = Some(wall);
            (state.handlers.clone(), wall)
        };
        let started = Instant::now();
        if let Err(error) = self.journal.append(&JournalEvent::HaltTriggered {
            reason: reason.clone(), cumulative_pnl_atomic: request.cumulative_pnl_atomic,
            context: request.context, wall_ms: halted_wall_ms,
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout) {
            self.abort_uncommitted_halt();
            return Err(error);
        }

        let mut joins = Vec::with_capacity(handlers.len());
        for handler in handlers {
            let timeout = self.policy.cleanup_timeout;
            joins.push(thread::spawn(move || {
                let name = handler.name().to_owned();
                let started = Instant::now();
                let outcome = handler.cleanup(timeout);
                CleanupResult { name, succeeded: outcome.is_ok(),
                    detail: outcome.err().map(|error| error.to_string()).unwrap_or_default(),
                    elapsed_ms: millis(started.elapsed()) }
            }));
        }
        let mut results = Vec::with_capacity(joins.len());
        for join in joins {
            results.push(join.join().unwrap_or_else(|_| CleanupResult {
                name: "unknown".into(), succeeded: false,
                detail: "cleanup handler panicked".into(), elapsed_ms: 0 }));
        }
        for result in &results {
            let _ = self.journal.append(&JournalEvent::CleanupCompleted {
                result: result.clone(), wall_ms: unix_ms(),
                mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout);
        }
        let failures = results.iter().filter(|result| !result.succeeded).count();
        let report = HaltReport { reason, first_trigger: true,
            cleanup_total: results.len(), cleanup_failures: failures,
            cleanup_results: results.clone(), halted_wall_ms,
            elapsed_ms: millis(started.elapsed()) };
        if let Err(error) = self.journal.append(&JournalEvent::HaltCompleted { report: report.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)
            .and_then(|_| self.journal.flush(self.policy.journal_timeout)) {
            self.record_halt(failures, results, report);
            return Err(error);
        }
        self.record_halt(failures, results, report.clone());
        Ok(report)
    }

    /// Journal failed before cleanup. Drop the claim so a later trigger can retry,
    /// and wake anyone waiting on `cleanup_running`.
    fn abort_uncommitted_halt(&self) {
        let mut state = match self.state.lock() {
            Ok(value) => value,
            Err(error) => error.into_inner(),
        };
        state.halted = false;
        state.shutting_down = false;
        state.cleanup_running = false;
        state.halt_reason = None;
        state.halted_wall_ms = None;
        self.state_cv.notify_all();
    }

    fn record_halt(&self, failures: usize, results: Vec<CleanupResult>, report: HaltReport) {
        let mut state = match self.state.lock() {
            Ok(value) => value,
            Err(error) => error.into_inner(),
        };
        state.cleanup_running = false;
        state.cleanup_failures = failures;
        for result in results {
            if state.history.len() == self.policy.history_capacity { state.history.pop_front(); }
            state.history.push_back(result);
        }
        state.report = Some(report);
        self.state_cv.notify_all();
    }

    #[doc = "Is halted."] pub fn is_halted(&self) -> bool {
        self.state.lock().map(|state| state.halted).unwrap_or(true)
    }
    #[doc = "Halt reason."] pub fn halt_reason(&self) -> Option<String> {
        self.state.lock().ok().and_then(|state| state.halt_reason.clone())
    }
    #[doc = "Status."] pub fn status(&self) -> HaltStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        HaltStatus { component: "SystemHalt", version: VERSION,
            ready: !state.shutting_down, halted: state.halted,
            halt_reason: state.halt_reason.clone(), halted_wall_ms: state.halted_wall_ms,
            cleanup_handlers: state.handlers.len(), cleanup_running: state.cleanup_running,
            cleanup_failures: state.cleanup_failures,
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), HaltError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.cleanup_running { state = self.state_cv.wait(state).map_err(poison)?; }
        let halted = state.halted;
        drop(state);
        let result = self.journal.append(&JournalEvent::Flushed { halted,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)
            .and_then(|_| self.journal.flush(self.policy.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }
}

fn validated(value: &str, max: usize) -> Result<String, HaltError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(HaltError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> HaltError {
    HaltError::new(ErrorKind::Poisoned, "global-halt lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SeqJournal { fail_first: AtomicUsize }
    impl Journal for SeqJournal {
        fn append(&self, event: &JournalEvent, _: Duration) -> Result<(), HaltError> {
            if matches!(event, JournalEvent::HaltTriggered { .. })
                && self.fail_first.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(HaltError::new(ErrorKind::Persistence, "journal down", true));
            }
            Ok(())
        }
        fn flush(&self, _: Duration) -> Result<(), HaltError> { Ok(()) }
    }

    #[test]
    fn journal_failure_releases_the_halt_claim() {
        let halt = SystemHalt::new(Arc::new(SeqJournal { fail_first: AtomicUsize::new(0) }),
            HaltPolicy::default()).expect("halt");
        let request = HaltRequest { reason: "drawdown".into(), cumulative_pnl_atomic: 0, context: vec![] };
        assert!(halt.trigger(request.clone()).is_err());
        assert!(!halt.is_halted());
        assert!(!halt.status().cleanup_running);
        let report = halt.trigger(request).expect("retry");
        assert!(report.first_trigger);
        assert!(halt.is_halted());
        assert!(!halt.status().cleanup_running);
    }
}
