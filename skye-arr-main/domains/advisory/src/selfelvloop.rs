//! Hardened Rust rewrite of `domain/SelfEvolutionLoop.js` v1.0.
//!
//! `lineage` calls `run_cycle` once. It does not call `start`, so no scheduler
//! thread is spawned at boot. The boot harness returns Sharpe 0 and the
//! proposal agent refuses, so the disposition is `ProposalUnavailable`.
//! `compare_and_set` is frozen. A cycle that applies a parameter fails boot.
//!
//! Intended behavior
//! -----------------
//! Periodically reviews recent completed trades, runs a baseline backtest, asks an
//! injected proposal agent for one allow-listed parameter adjustment, backtests the
//! candidate, journals the complete decision, and applies the change only when the
//! candidate improves the Sharpe ratio by the configured minimum. Configuration is
//! changed through a transactional `ConfigStore`, never by editing source files or
//! performing an unvalidated regex replacement in `.env`.
//!
//! Runtime characteristics
//! -----------------------
//! For T bounded trade outcomes, each cycle performs O(T) local filtering and win-
//! rate calculation. Backtest and proposal latency are dependency-dependent and
//! bounded by configured deadlines. The scheduler uses O(1) local memory; each cycle
//! uses O(T) memory for its bounded trade snapshot.
//!
//! Hardening corrections
//! ---------------------
//! The source labeled a 30-day interval as "15 minutes". This rewrite keeps the
//! documented 30-day default while validating custom cadence. It prevents overlapping
//! cycles, validates proposal syntax and values, requires a parameter allow-list,
//! checks the proposal's OLD value against the authoritative current value, rejects
//! non-finite Sharpe results, journals before application, applies changes atomically
//! with compare-and-set semantics, records application failure explicitly, advances
//! the evaluation window on all terminal cycle outcomes, bounds dependency latency,
//! uses monotonic scheduling, and makes shutdown terminal and idempotent.
//!
//! Posture: lineage calls run_cycle once and does not call start. Boot expects ProposalUnavailable. compare_and_set is frozen. An Applied disposition fails boot.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "1.0-rust";

#[derive(Clone, Debug)]
#[doc = "Evolution Config."] pub struct EvolutionConfig {
    #[doc = "Interval."] pub interval: Duration,
    #[doc = "Dependency timeout."] pub dependency_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Min trades."] pub min_trades: usize,
    #[doc = "Max trades."] pub max_trades: usize,
    #[doc = "Min sharpe improvement."] pub min_sharpe_improvement: f64,
    #[doc = "Start equity microusd."] pub start_equity_microusd: u128,
    #[doc = "Max proposal bytes."] pub max_proposal_bytes: usize,
    #[doc = "Max parameter len."] pub max_parameter_len: usize,
}
impl Default for EvolutionConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(30 * 24 * 60 * 60),
            dependency_timeout: Duration::from_secs(30),
            journal_timeout: Duration::from_secs(2),
            min_trades: 10,
            max_trades: 200,
            min_sharpe_improvement: 0.05,
            start_equity_microusd: 1_000_000_000,
            max_proposal_bytes: 2_048,
            max_parameter_len: 128,
        }
    }
}
impl EvolutionConfig {
    fn validate(mut self) -> Result<Self, EvolutionError> {
        if self.interval < Duration::from_secs(60)
            || self.dependency_timeout.is_zero()
            || self.journal_timeout.is_zero()
        {
            return Err(EvolutionError::invalid("invalid evolution timing configuration"));
        }
        self.min_trades = self.min_trades.clamp(2, 100_000);
        self.max_trades = self.max_trades.clamp(self.min_trades, 1_000_000);
        self.max_proposal_bytes = self.max_proposal_bytes.clamp(64, 64 * 1024);
        self.max_parameter_len = self.max_parameter_len.clamp(8, 1_024);
        if !self.min_sharpe_improvement.is_finite()
            || self.min_sharpe_improvement <= 0.0
            || self.start_equity_microusd == 0
        {
            return Err(EvolutionError::invalid("invalid evolution thresholds"));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Timeout."] Timeout,
    #[doc = "Dependency."] Dependency,
    #[doc = "Proposal."] Proposal,
    #[doc = "Persistence."] Persistence,
    #[doc = "Conflict."] Conflict,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Evolution Error."] pub struct EvolutionError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl EvolutionError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for EvolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for EvolutionError {}

#[derive(Clone, Debug)]
#[doc = "Trade Outcome."] pub struct TradeOutcome {
    #[doc = "Timestamp ms."] pub timestamp_ms: u64,
    #[doc = "Won."] pub won: bool,
    #[doc = "Pnl."] pub pnl: f64,
}
impl TradeOutcome {
    fn valid(&self, now_ms: u64) -> bool {
        self.timestamp_ms > 0 && self.timestamp_ms <= now_ms && self.pnl.is_finite()
    }
}

#[doc = "Contract for trade journal."] pub trait TradeJournal: Send + Sync + 'static {
    #[doc = "Recent trade outcomes."] fn recent_trade_outcomes(&self, limit: usize, timeout: Duration)
        -> Result<Vec<TradeOutcome>, EvolutionError>;
    #[doc = "Log."] fn log(&self, event: &EvolutionEvent, timeout: Duration)
        -> Result<(), EvolutionError>;
}

#[derive(Clone, Debug)]
#[doc = "Backtest Request."] pub struct BacktestRequest {
    #[doc = "From ms."] pub from_ms: u64,
    #[doc = "To ms."] pub to_ms: u64,
    #[doc = "Start equity microusd."] pub start_equity_microusd: u128,
    #[doc = "Label."] pub label: &'static str,
    #[doc = "Overrides."] pub overrides: BTreeMap<String, f64>,
}
#[derive(Clone, Debug)]
#[doc = "Backtest Result."] pub struct BacktestResult {
    #[doc = "Sharpe ratio."] pub sharpe_ratio: f64,
}
#[doc = "Contract for backtest harness."] pub trait BacktestHarness: Send + Sync + 'static {
    #[doc = "Run."] fn run(&self, request: BacktestRequest, timeout: Duration)
        -> Result<BacktestResult, EvolutionError>;
}

#[derive(Clone, Debug)]
#[doc = "Proposal Request."] pub struct ProposalRequest {
    #[doc = "Trade count."] pub trade_count: usize,
    #[doc = "Wins."] pub wins: usize,
    #[doc = "Baseline sharpe."] pub baseline_sharpe: f64,
}
#[doc = "Contract for proposal agent."] pub trait ProposalAgent: Send + Sync + 'static {
    #[doc = "Propose."] fn propose(&self, request: ProposalRequest, timeout: Duration)
        -> Result<String, EvolutionError>;
}

#[derive(Clone, Debug)]
#[doc = "Parameter Policy."] pub struct ParameterPolicy {
    #[doc = "Min."] pub min: f64,
    #[doc = "Max."] pub max: f64,
    #[doc = "Max relative change."] pub max_relative_change: f64,
}
#[doc = "Contract for config store."] pub trait ConfigStore: Send + Sync + 'static {
    #[doc = "Parameter policies."] fn parameter_policies(&self) -> Result<HashMap<String, ParameterPolicy>, EvolutionError>;
    #[doc = "Current value."] fn current_value(&self, key: &str) -> Result<f64, EvolutionError>;
    /// Atomically changes `key` only when its current value still equals `expected`.
    /// Implementations must durably persist the new configuration before returning.
    fn compare_and_set(&self, key: &str, expected: f64, next: f64)
        -> Result<(), EvolutionError>;
}

#[derive(Clone, Debug)]
#[doc = "Proposal."] pub struct Proposal {
    #[doc = "Key."] pub key: String,
    #[doc = "Old value."] pub old_value: f64,
    #[doc = "New value."] pub new_value: f64,
    #[doc = "Reason."] pub reason: String,
}

#[derive(Clone, Debug)]
#[doc = "Cycle Disposition."] pub enum CycleDisposition {
    #[doc = "Insufficient Trades."] InsufficientTrades,
    #[doc = "Proposal Unavailable."] ProposalUnavailable,
    #[doc = "Proposal Rejected."] ProposalRejected,
    #[doc = "No Improvement."] NoImprovement,
    #[doc = "Applied."] Applied,
    #[doc = "Apply Failed."] ApplyFailed,
}

#[derive(Clone, Debug)]
#[doc = "Evolution Event."] pub enum EvolutionEvent {
    #[doc = "Cycle Evaluated."] CycleEvaluated {
        #[doc = "Version."] version: &'static str,
        #[doc = "Cycle id."] cycle_id: u64,
        #[doc = "From ms."] from_ms: u64,
        #[doc = "To ms."] to_ms: u64,
        #[doc = "Trade count."] trade_count: usize,
        #[doc = "Parameter."] parameter: Option<String>,
        #[doc = "Old value."] old_value: Option<f64>,
        #[doc = "New value."] new_value: Option<f64>,
        #[doc = "Baseline sharpe."] baseline_sharpe: Option<f64>,
        #[doc = "Test sharpe."] test_sharpe: Option<f64>,
        #[doc = "Improvement."] improvement: Option<f64>,
        #[doc = "Disposition."] disposition: CycleDisposition,
        #[doc = "Wall clock ms."] wall_clock_ms: u64,
        #[doc = "Monotonic ms."] monotonic_ms: u64,
    },
    #[doc = "Configuration Applied."] ConfigurationApplied {
        #[doc = "Version."] version: &'static str,
        #[doc = "Cycle id."] cycle_id: u64,
        #[doc = "Parameter."] parameter: String,
        #[doc = "Old value."] old_value: f64,
        #[doc = "New value."] new_value: f64,
        #[doc = "Improvement."] improvement: f64,
        #[doc = "Wall clock ms."] wall_clock_ms: u64,
        #[doc = "Monotonic ms."] monotonic_ms: u64,
    },
    #[doc = "Flush."] Flush {
        #[doc = "Version."] version: &'static str,
        #[doc = "Total cycles."] total_cycles: u64,
        #[doc = "Total applied."] total_applied: u64,
        #[doc = "Total rejected."] total_rejected: u64,
        #[doc = "Total failures."] total_failures: u64,
        #[doc = "Wall clock ms."] wall_clock_ms: u64,
        #[doc = "Monotonic ms."] monotonic_ms: u64,
    },
}

#[derive(Clone, Debug)]
#[doc = "Evolution Status."] pub struct EvolutionStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Running."] pub running: bool,
    #[doc = "Cycle in progress."] pub cycle_in_progress: bool,
    #[doc = "Total cycles."] pub total_cycles: u64,
    #[doc = "Total applied."] pub total_applied: u64,
    #[doc = "Total rejected."] pub total_rejected: u64,
    #[doc = "Total failures."] pub total_failures: u64,
    #[doc = "Interval ms."] pub interval_ms: u64,
    #[doc = "Last evolution ms."] pub last_evolution_ms: Option<u64>,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

struct State {
    running: bool,
    cycle_in_progress: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    healthy: bool,
    last_evolution_ms: Option<u64>,
    total_cycles: u64,
    total_applied: u64,
    total_rejected: u64,
    total_failures: u64,
    next_cycle_id: u64,
}

#[doc = "Self Evolution Loop."] pub struct SelfEvolutionLoop<A, B, J, C>
where
    A: ProposalAgent,
    B: BacktestHarness,
    J: TradeJournal,
    C: ConfigStore,
{
    agent: Arc<A>,
    backtest: Arc<B>,
    journal: Arc<J>,
    config_store: Arc<C>,
    config: EvolutionConfig,
    state: Mutex<State>,
    state_cv: Condvar,
    stop: AtomicBool,
    scheduler: Mutex<Option<JoinHandle<()>>>,
    started: Instant,
}

impl<A, B, J, C> SelfEvolutionLoop<A, B, J, C>
where
    A: ProposalAgent,
    B: BacktestHarness,
    J: TradeJournal,
    C: ConfigStore,
{
    #[doc = "New."] pub fn new(
        agent: Arc<A>,
        backtest: Arc<B>,
        journal: Arc<J>,
        config_store: Arc<C>,
        config: EvolutionConfig,
    ) -> Result<Arc<Self>, EvolutionError> {
        let config = config.validate()?;
        Ok(Arc::new(Self {
            agent,
            backtest,
            journal,
            config_store,
            config,
            state: Mutex::new(State {
                running: false,
                cycle_in_progress: false,
                shutting_down: false,
                flush_in_progress: false,
                flushed: false,
                healthy: true,
                last_evolution_ms: None,
                total_cycles: 0,
                total_applied: 0,
                total_rejected: 0,
                total_failures: 0,
                next_cycle_id: 0,
            }),
            state_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            scheduler: Mutex::new(None),
            started: Instant::now(),
        }))
    }

    #[doc = "Start."] pub fn start(self: &Arc<Self>) -> Result<(), EvolutionError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.shutting_down {
                return Err(EvolutionError::new(ErrorKind::ShuttingDown, "loop is shut down", false));
            }
            if state.running { return Ok(()); }
            state.running = true;
        }
        self.stop.store(false, Ordering::Release);
        let this = Arc::clone(self);
        let interval = self.config.interval;
        let handle = thread::Builder::new()
            .name("self-evolution-loop".to_owned())
            .spawn(move || {
                let mut next = Instant::now() + interval;
                while !this.stop.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if next > now { thread::sleep((next - now).min(Duration::from_secs(1))); continue; }
                    let _ = this.run_cycle();
                    next += interval;
                    if next <= Instant::now() { next = Instant::now() + interval; }
                }
            })
            .map_err(|error| EvolutionError::new(ErrorKind::Dependency, error.to_string(), true))?;
        *self.scheduler.lock().map_err(poison)? = Some(handle);
        Ok(())
    }

    #[doc = "Stop."] pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut state) = self.state.lock() { state.running = false; }
    }

    #[doc = "Run cycle."] pub fn run_cycle(&self) -> Result<CycleDisposition, EvolutionError> {
        let (cycle_id, from_ms, to_ms) = {
            let mut state = self.state.lock().map_err(poison)?;
            if state.shutting_down {
                return Err(EvolutionError::new(ErrorKind::ShuttingDown, "loop is shut down", false));
            }
            if state.cycle_in_progress {
                return Err(EvolutionError::new(ErrorKind::Dependency, "cycle already in progress", true));
            }
            state.cycle_in_progress = true;
            state.next_cycle_id = state.next_cycle_id.saturating_add(1);
            let now = unix_ms();
            let from = state.last_evolution_ms.unwrap_or_else(|| now.saturating_sub(millis(self.config.interval)));
            (state.next_cycle_id, from, now)
        };
        let guard = CycleGuard { state: &self.state, cv: &self.state_cv, to_ms };
        let result = self.run_cycle_inner(cycle_id, from_ms, to_ms);
        if result.is_err() {
            if let Ok(mut state) = self.state.lock() {
                state.total_failures = state.total_failures.saturating_add(1);
                state.healthy = false;
            }
        }
        drop(guard);
        result
    }

    fn run_cycle_inner(
        &self,
        cycle_id: u64,
        from_ms: u64,
        to_ms: u64,
    ) -> Result<CycleDisposition, EvolutionError> {
        let mut trades = self.journal.recent_trade_outcomes(
            self.config.max_trades,
            self.config.dependency_timeout,
        )?;
        trades.retain(|trade| trade.valid(to_ms) && trade.timestamp_ms >= from_ms);
        trades.truncate(self.config.max_trades);

        if trades.len() < self.config.min_trades {
            self.record_cycle(cycle_id, from_ms, to_ms, trades.len(), None, None, None,
                None, CycleDisposition::InsufficientTrades)?;
            self.bump_cycle(false, false);
            return Ok(CycleDisposition::InsufficientTrades);
        }

        let baseline = self.backtest.run(BacktestRequest {
            from_ms,
            to_ms,
            start_equity_microusd: self.config.start_equity_microusd,
            label: "evolution_baseline",
            overrides: BTreeMap::new(),
        }, self.config.dependency_timeout)?;
        validate_sharpe(baseline.sharpe_ratio)?;

        let wins = trades.iter().filter(|trade| trade.won).count();
        let response = match self.agent.propose(ProposalRequest {
            trade_count: trades.len(),
            wins,
            baseline_sharpe: baseline.sharpe_ratio,
        }, self.config.dependency_timeout) {
            Ok(value) => value,
            Err(_) => {
                self.record_cycle(cycle_id, from_ms, to_ms, trades.len(), None,
                    Some(baseline.sharpe_ratio), None, None,
                    CycleDisposition::ProposalUnavailable)?;
                self.bump_cycle(false, true);
                return Ok(CycleDisposition::ProposalUnavailable);
            }
        };

        let proposal = match parse_proposal(
            &response,
            self.config.max_proposal_bytes,
            self.config.max_parameter_len,
        ) {
            Ok(value) => value,
            Err(_) => {
                self.record_cycle(cycle_id, from_ms, to_ms, trades.len(), None,
                    Some(baseline.sharpe_ratio), None, None,
                    CycleDisposition::ProposalRejected)?;
                self.bump_cycle(false, true);
                return Ok(CycleDisposition::ProposalRejected);
            }
        };

        let policies = self.config_store.parameter_policies()?;
        let policy = policies.get(&proposal.key).ok_or_else(|| {
            EvolutionError::new(ErrorKind::Proposal, "parameter is not allow-listed", false)
        })?;
        validate_candidate(&proposal, policy)?;
        let current = self.config_store.current_value(&proposal.key)?;
        if !current.is_finite() || !approximately_equal(current, proposal.old_value) {
            self.record_cycle(cycle_id, from_ms, to_ms, trades.len(), Some(&proposal),
                Some(baseline.sharpe_ratio), None, None,
                CycleDisposition::ProposalRejected)?;
            self.bump_cycle(false, true);
            return Ok(CycleDisposition::ProposalRejected);
        }

        let mut overrides = BTreeMap::new();
        overrides.insert(proposal.key.clone(), proposal.new_value);
        let tested = self.backtest.run(BacktestRequest {
            from_ms,
            to_ms,
            start_equity_microusd: self.config.start_equity_microusd,
            label: "evolution_test",
            overrides,
        }, self.config.dependency_timeout)?;
        validate_sharpe(tested.sharpe_ratio)?;
        let improvement = tested.sharpe_ratio - baseline.sharpe_ratio;
        if !improvement.is_finite() {
            return Err(EvolutionError::new(ErrorKind::Proposal, "non-finite improvement", false));
        }

        self.record_cycle(cycle_id, from_ms, to_ms, trades.len(), Some(&proposal),
            Some(baseline.sharpe_ratio), Some(tested.sharpe_ratio), Some(improvement),
            CycleDisposition::NoImprovement)?;

        if improvement < self.config.min_sharpe_improvement {
            self.bump_cycle(false, true);
            return Ok(CycleDisposition::NoImprovement);
        }

        match self.config_store.compare_and_set(
            &proposal.key,
            proposal.old_value,
            proposal.new_value,
        ) {
            Ok(()) => {
                self.journal.log(&EvolutionEvent::ConfigurationApplied {
                    version: SCHEMA_VERSION,
                    cycle_id,
                    parameter: proposal.key,
                    old_value: proposal.old_value,
                    new_value: proposal.new_value,
                    improvement,
                    wall_clock_ms: unix_ms(),
                    monotonic_ms: millis(self.started.elapsed()),
                }, self.config.journal_timeout)?;
                self.bump_cycle(true, false);
                Ok(CycleDisposition::Applied)
            }
            Err(error) => {
                self.record_cycle(cycle_id, from_ms, to_ms, trades.len(), Some(&proposal),
                    Some(baseline.sharpe_ratio), Some(tested.sharpe_ratio), Some(improvement),
                    CycleDisposition::ApplyFailed)?;
                self.bump_cycle(false, true);
                Err(error)
            }
        }
    }

    #[doc = "Status."] pub fn status(&self) -> EvolutionStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        EvolutionStatus {
            component: "SelfEvolutionLoop",
            version: SCHEMA_VERSION,
            healthy: state.healthy && !state.shutting_down,
            running: state.running,
            cycle_in_progress: state.cycle_in_progress,
            total_cycles: state.total_cycles,
            total_applied: state.total_applied,
            total_rejected: state.total_rejected,
            total_failures: state.total_failures,
            interval_ms: millis(self.config.interval),
            last_evolution_ms: state.last_evolution_ms,
            uptime_ms: millis(self.started.elapsed()),
            wall_clock_ms: unix_ms(),
        }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), EvolutionError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.flush_in_progress && !state.flushed {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
            if state.flushed { return Ok(()); }
            state.shutting_down = true;
            state.running = false;
            state.flush_in_progress = true;
        }
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.scheduler.lock().map_err(poison)?.take() {
            let _ = handle.join();
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.cycle_in_progress {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
        }
        let status = self.status();
        let result = self.journal.log(&EvolutionEvent::Flush {
            version: SCHEMA_VERSION,
            total_cycles: status.total_cycles,
            total_applied: status.total_applied,
            total_rejected: status.total_rejected,
            total_failures: status.total_failures,
            wall_clock_ms: unix_ms(),
            monotonic_ms: millis(self.started.elapsed()),
        }, self.config.journal_timeout);
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; } else { state.healthy = false; }
        self.state_cv.notify_all();
        result
    }

    fn record_cycle(
        &self,
        cycle_id: u64,
        from_ms: u64,
        to_ms: u64,
        trade_count: usize,
        proposal: Option<&Proposal>,
        baseline: Option<f64>,
        tested: Option<f64>,
        improvement: Option<f64>,
        disposition: CycleDisposition,
    ) -> Result<(), EvolutionError> {
        self.journal.log(&EvolutionEvent::CycleEvaluated {
            version: SCHEMA_VERSION,
            cycle_id,
            from_ms,
            to_ms,
            trade_count,
            parameter: proposal.map(|p| p.key.clone()),
            old_value: proposal.map(|p| p.old_value),
            new_value: proposal.map(|p| p.new_value),
            baseline_sharpe: baseline,
            test_sharpe: tested,
            improvement,
            disposition,
            wall_clock_ms: unix_ms(),
            monotonic_ms: millis(self.started.elapsed()),
        }, self.config.journal_timeout)
    }

    fn bump_cycle(&self, applied: bool, rejected: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.total_cycles = state.total_cycles.saturating_add(1);
            if applied { state.total_applied = state.total_applied.saturating_add(1); }
            if rejected { state.total_rejected = state.total_rejected.saturating_add(1); }
        }
    }
}

struct CycleGuard<'a> {
    state: &'a Mutex<State>,
    cv: &'a Condvar,
    to_ms: u64,
}
impl Drop for CycleGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.cycle_in_progress = false;
            state.last_evolution_ms = Some(self.to_ms);
            self.cv.notify_all();
        }
    }
}

fn parse_proposal(text: &str, max_bytes: usize, max_key: usize)
    -> Result<Proposal, EvolutionError>
{
    if text.len() > max_bytes {
        return Err(EvolutionError::new(ErrorKind::Proposal, "proposal exceeds size bound", false));
    }
    let mut fields = HashMap::new();
    for segment in text.split('|') {
        let Some((key, value)) = segment.split_once(':') else { continue };
        fields.insert(key.trim().to_ascii_uppercase(), value.trim());
    }
    let key = fields.get("PARAM").ok_or_else(|| EvolutionError::new(
        ErrorKind::Proposal, "missing PARAM", false))?.to_string();
    validate_parameter_key(&key, max_key)?;
    let old_value = parse_finite(fields.get("OLD").copied(), "OLD")?;
    let new_value = parse_finite(fields.get("NEW").copied(), "NEW")?;
    let reason = fields.get("REASON").copied().unwrap_or("unspecified").chars().take(256).collect();
    Ok(Proposal { key, old_value, new_value, reason })
}

fn validate_candidate(proposal: &Proposal, policy: &ParameterPolicy)
    -> Result<(), EvolutionError>
{
    if !policy.min.is_finite() || !policy.max.is_finite()
        || !policy.max_relative_change.is_finite()
        || policy.min > policy.max
        || policy.max_relative_change < 0.0
    {
        return Err(EvolutionError::invalid("invalid parameter policy"));
    }
    if proposal.new_value < policy.min || proposal.new_value > policy.max {
        return Err(EvolutionError::new(ErrorKind::Proposal, "candidate outside allow-listed bounds", false));
    }
    let denominator = proposal.old_value.abs().max(1e-12);
    let relative = (proposal.new_value - proposal.old_value).abs() / denominator;
    if relative > policy.max_relative_change {
        return Err(EvolutionError::new(ErrorKind::Proposal, "candidate change is too large", false));
    }
    Ok(())
}
fn validate_parameter_key(value: &str, max: usize) -> Result<(), EvolutionError> {
    if value.is_empty() || value.len() > max
        || !value.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        Err(EvolutionError::new(ErrorKind::Proposal, "invalid parameter key", false))
    } else { Ok(()) }
}
fn parse_finite(value: Option<&str>, name: &str) -> Result<f64, EvolutionError> {
    let value = value.ok_or_else(|| EvolutionError::new(
        ErrorKind::Proposal, format!("missing {name}"), false))?;
    let parsed = value.parse::<f64>().map_err(|_| EvolutionError::new(
        ErrorKind::Proposal, format!("invalid {name}"), false))?;
    if parsed.is_finite() { Ok(parsed) } else {
        Err(EvolutionError::new(ErrorKind::Proposal, format!("non-finite {name}"), false))
    }
}
fn validate_sharpe(value: f64) -> Result<(), EvolutionError> {
    if value.is_finite() && value.abs() <= 1_000.0 { Ok(()) }
    else { Err(EvolutionError::new(ErrorKind::Dependency, "invalid Sharpe ratio", false)) }
}
fn approximately_equal(left: f64, right: f64) -> bool {
    (left - right).abs() <= 1e-9 * left.abs().max(right.abs()).max(1.0)
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> EvolutionError {
    EvolutionError::new(ErrorKind::Poisoned, "self-evolution state lock poisoned", false)
}
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)
}
