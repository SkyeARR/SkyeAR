//! Chain-neutral autonomous orchestration harness.
//!
//! Coordinates a supervised worker process, telemetry ingestion, capital safety,
//! dead-man monitoring, bounded restart policy, control commands, and optional
//! acceleration services. Concrete MCP transport, sockets, process spawning, log
//! tailing, balance verification, and native computation live behind ports.
//!
//! The harness never exits the process or installs signal handlers. The application
//! runtime owns scheduling and calls `tick()`, `handle_command()`, and `shutdown()`.
//!
//! Posture: Can restart a supervised worker the caller registered. skye does not start this harness. A restart is not a trade and not a broadcast.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Harness Policy."] pub struct HarnessPolicy {
    #[doc = "Initial capital atomic."] pub initial_capital_atomic: u128,
    #[doc = "Target profit atomic."] pub target_profit_atomic: i128,
    #[doc = "Minimum reserve atomic."] pub minimum_reserve_atomic: u128,
    #[doc = "Emergency minimum atomic."] pub emergency_minimum_atomic: u128,
    #[doc = "Dead man timeout."] pub dead_man_timeout: Duration,
    #[doc = "Restart cooldown."] pub restart_cooldown: Duration,
    #[doc = "Restart backoff base."] pub restart_backoff_base: Duration,
    #[doc = "Restart backoff cap."] pub restart_backoff_cap: Duration,
    #[doc = "Maximum restarts."] pub maximum_restarts: u32,
    #[doc = "Telemetry interval."] pub telemetry_interval: Duration,
    #[doc = "Balance verification interval."] pub balance_verification_interval: Duration,
    #[doc = "Shutdown grace."] pub shutdown_grace: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Telemetry history capacity."] pub telemetry_history_capacity: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for HarnessPolicy {
    fn default() -> Self {
        Self {
            initial_capital_atomic: 80_000_000,
            target_profit_atomic: 1_000_000_000,
            minimum_reserve_atomic: 100_000,
            emergency_minimum_atomic: 50_000,
            dead_man_timeout: Duration::from_secs(15),
            restart_cooldown: Duration::from_secs(60),
            restart_backoff_base: Duration::from_secs(2),
            restart_backoff_cap: Duration::from_secs(30),
            maximum_restarts: 16,
            telemetry_interval: Duration::from_secs(10),
            balance_verification_interval: Duration::from_secs(30),
            shutdown_grace: Duration::from_secs(2),
            journal_timeout: Duration::from_secs(2),
            emergency_capacity: 512,
            telemetry_history_capacity: 256,
            max_identifier_len: 256,
        }
    }
}
impl HarnessPolicy {
    fn validate(mut self) -> Result<Self, HarnessError> {
        if self.initial_capital_atomic == 0
            || self.minimum_reserve_atomic <= self.emergency_minimum_atomic
            || self.dead_man_timeout.is_zero() || self.restart_cooldown.is_zero()
            || self.restart_backoff_base.is_zero() || self.restart_backoff_cap.is_zero()
            || self.restart_backoff_base > self.restart_backoff_cap
            || self.telemetry_interval.is_zero()
            || self.balance_verification_interval.is_zero()
            || self.shutdown_grace.is_zero() || self.journal_timeout.is_zero()
        {
            return Err(HarnessError::invalid("invalid orchestration-harness policy"));
        }
        self.maximum_restarts = self.maximum_restarts.clamp(1, 10_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.telemetry_history_capacity = self.telemetry_history_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Preflight."] Preflight, #[doc = "Spawn."] Spawn, #[doc = "Supervision."] Supervision, #[doc = "Capital Breach."] CapitalBreach, #[doc = "Dead Man."] DeadMan,
    #[doc = "Dependency."] Dependency, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Harness Error."] pub struct HarnessError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl HarnessError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for HarnessError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Harness Phase."] pub enum HarnessPhase { #[doc = "Idle."] Idle, #[doc = "Starting."] Starting, #[doc = "Running."] Running, #[doc = "Backoff."] Backoff, #[doc = "Success."] Success, #[doc = "Breach."] Breach, #[doc = "Stopping."] Stopping, #[doc = "Stopped."] Stopped }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Stop Mode."] pub enum StopMode { #[doc = "Graceful."] Graceful, #[doc = "Immediate."] Immediate }
#[derive(Clone, Debug)]
#[doc = "Process Spec."] pub struct ProcessSpec {
    #[doc = "Executable."] pub executable: String,
    #[doc = "Arguments."] pub arguments: Vec<String>,
    #[doc = "Environment profile."] pub environment_profile: String,
    #[doc = "Cpu affinity."] pub cpu_affinity: Option<Vec<usize>>,
    #[doc = "Detached."] pub detached: bool,
}
#[derive(Clone, Debug)]
#[doc = "Process Receipt."] pub struct ProcessReceipt { #[doc = "Process id."] pub process_id: u64, #[doc = "Started wall ms."] pub started_wall_ms: u64 }
#[derive(Clone, Debug)]
#[doc = "Process Status."] pub struct ProcessStatus {
    #[doc = "Process id."] pub process_id: Option<u64>,
    #[doc = "Alive."] pub alive: bool,
    #[doc = "Exit code."] pub exit_code: Option<i32>,
    #[doc = "Last heartbeat wall ms."] pub last_heartbeat_wall_ms: Option<u64>,
}
#[doc = "Contract for process supervisor."] pub trait ProcessSupervisor: Send + Sync + 'static {
    #[doc = "Spawn."] fn spawn(&self, spec: &ProcessSpec) -> Result<ProcessReceipt, HarnessError>;
    #[doc = "Status."] fn status(&self) -> Result<ProcessStatus, HarnessError>;
    #[doc = "Stop."] fn stop(&self, mode: StopMode, grace: Duration) -> Result<(), HarnessError>;
    #[doc = "Compact logs."] fn compact_logs(&self) -> Result<(), HarnessError>;
}

#[derive(Clone, Debug, Default)]
#[doc = "Telemetry Frame."] pub struct TelemetryFrame {
    #[doc = "Balance atomic."] pub balance_atomic: u128,
    #[doc = "Cumulative pnl atomic."] pub cumulative_pnl_atomic: i128,
    #[doc = "Total trades."] pub total_trades: u64,
    #[doc = "Win rate ppm."] pub win_rate_ppm: i64,
    #[doc = "Drawdown atomic."] pub drawdown_atomic: u128,
    #[doc = "Rival count."] pub rival_count: u64,
    #[doc = "Suggested tip atomic."] pub suggested_tip_atomic: u128,
    #[doc = "Toxicity ppm."] pub toxicity_ppm: i64,
    #[doc = "Clock drift ms."] pub clock_drift_ms: i64,
    #[doc = "Consensus score ppm."] pub consensus_score_ppm: Option<i64>,
    #[doc = "Sequence."] pub sequence: u64,
    #[doc = "Observed wall ms."] pub observed_wall_ms: u64,
}
#[doc = "Contract for telemetry source."] pub trait TelemetrySource: Send + Sync + 'static {
    #[doc = "Poll."] fn poll(&self) -> Result<Option<TelemetryFrame>, HarnessError>;
}
#[doc = "Contract for balance verifier."] pub trait BalanceVerifier: Send + Sync + 'static {
    #[doc = "Verified balance."] fn verified_balance(&self) -> Result<u128, HarnessError>;
}
#[doc = "Contract for native acceleration."] pub trait NativeAcceleration: Send + Sync + 'static {
    #[doc = "Active."] fn active(&self) -> bool;
    #[doc = "Suggested tip."] fn suggested_tip(&self, frame: &TelemetryFrame) -> Result<u128, HarnessError>;
    #[doc = "Toxicity ppm."] fn toxicity_ppm(&self, frame: &TelemetryFrame) -> Result<i64, HarnessError>;
    #[doc = "Flush."] fn flush(&self) -> Result<(), HarnessError>;
}

#[derive(Clone, Debug)]
#[doc = "Control Command."] pub enum ControlCommand {
    #[doc = "Start."] Start,
    #[doc = "Stop."] Stop,
    #[doc = "Restart."] Restart,
    #[doc = "Status."] Status,
    #[doc = "Inject Fault."] InjectFault { #[doc = "Scenario."] scenario: String },
    #[doc = "Compact Logs."] CompactLogs,
}
#[derive(Clone, Debug)]
#[doc = "Command Result."] pub struct CommandResult { #[doc = "Accepted."] pub accepted: bool, #[doc = "Message."] pub message: String }
#[doc = "Contract for control bridge."] pub trait ControlBridge: Send + Sync + 'static {
    #[doc = "Publish status."] fn publish_status(&self, status: &HarnessStatus) -> Result<(), HarnessError>;
    #[doc = "Publish telemetry."] fn publish_telemetry(&self, frame: &HarnessTelemetry) -> Result<(), HarnessError>;
}
#[doc = "Contract for fault injector."] pub trait FaultInjector: Send + Sync + 'static {
    #[doc = "Inject."] fn inject(&self, scenario: &str) -> Result<(), HarnessError>;
}

#[derive(Clone, Debug)]
#[doc = "Stored Harness State."] pub struct StoredHarnessState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Cumulative pnl atomic."] pub cumulative_pnl_atomic: i128,
    #[doc = "Total trades."] pub total_trades: u64,
    #[doc = "Wins."] pub wins: u64,
    #[doc = "Losses."] pub losses: u64,
    #[doc = "Peak pnl atomic."] pub peak_pnl_atomic: i128,
    #[doc = "Maximum drawdown atomic."] pub maximum_drawdown_atomic: u128,
    #[doc = "Restart count."] pub restart_count: u32,
    #[doc = "Saved wall ms."] pub saved_wall_ms: u64,
}
#[doc = "Contract for harness state store."] pub trait HarnessStateStore: Send + Sync + 'static {
    #[doc = "Load."] fn load(&self, timeout: Duration) -> Result<Option<StoredHarnessState>, HarnessError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredHarnessState, timeout: Duration)
        -> Result<(), HarnessError>;
}

#[derive(Clone, Debug)]
#[doc = "Harness Telemetry."] pub struct HarnessTelemetry {
    #[doc = "Frame."] pub frame: TelemetryFrame,
    #[doc = "Phase."] pub phase: HarnessPhase,
    #[doc = "Process id."] pub process_id: Option<u64>,
    #[doc = "Restart count."] pub restart_count: u32,
    #[doc = "Dead man ok."] pub dead_man_ok: bool,
    #[doc = "Acceleration active."] pub acceleration_active: bool,
    #[doc = "Progress ppm."] pub progress_ppm: i64,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Phase."] phase: HarnessPhase, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Process Started."] ProcessStarted { #[doc = "Process id."] process_id: u64, #[doc = "Restart count."] restart_count: u32, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Process Stopped."] ProcessStopped { #[doc = "Mode."] mode: StopMode, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Restart Scheduled."] RestartScheduled { #[doc = "Attempt."] attempt: u32, #[doc = "Backoff ms."] backoff_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Telemetry."] Telemetry { #[doc = "Telemetry."] telemetry: HarnessTelemetry },
    #[doc = "Capital Breach."] CapitalBreach { #[doc = "Balance atomic."] balance_atomic: u128, #[doc = "Threshold atomic."] threshold_atomic: u128, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Target Reached."] TargetReached { #[doc = "Pnl atomic."] pnl_atomic: i128, #[doc = "Target atomic."] target_atomic: i128, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Dead Man Triggered."] DeadManTriggered { #[doc = "Idle ms."] idle_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Command Handled."] CommandHandled { #[doc = "Command Handled."] command: String, #[doc = "Accepted."] accepted: bool, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Phase."] phase: HarnessPhase, #[doc = "Restart count."] restart_count: u32, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), HarnessError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), HarnessError>;
}

#[derive(Clone, Debug)]
#[doc = "Harness Status."] pub struct HarnessStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Phase."] pub phase: HarnessPhase,
    #[doc = "Process id."] pub process_id: Option<u64>,
    #[doc = "Process alive."] pub process_alive: bool,
    #[doc = "Balance atomic."] pub balance_atomic: u128,
    #[doc = "Cumulative pnl atomic."] pub cumulative_pnl_atomic: i128,
    #[doc = "Target profit atomic."] pub target_profit_atomic: i128,
    #[doc = "Total trades."] pub total_trades: u64,
    #[doc = "Win rate ppm."] pub win_rate_ppm: i64,
    #[doc = "Maximum drawdown atomic."] pub maximum_drawdown_atomic: u128,
    #[doc = "Restart count."] pub restart_count: u32,
    #[doc = "Acceleration active."] pub acceleration_active: bool,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    phase: HarnessPhase,
    process_id: Option<u64>,
    process_alive: bool,
    balance_atomic: u128,
    cumulative_pnl_atomic: i128,
    total_trades: u64,
    wins: u64,
    losses: u64,
    peak_pnl_atomic: i128,
    maximum_drawdown_atomic: u128,
    restart_count: u32,
    last_restart: Option<Instant>,
    next_restart: Option<Instant>,
    last_heartbeat: Instant,
    last_telemetry_emit: Instant,
    last_balance_verify: Instant,
    telemetry_history: VecDeque<HarnessTelemetry>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    tick_running: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), HarnessError>>,
}

#[doc = "Orchestration Harness."] pub struct OrchestrationHarness {
    spec: ProcessSpec,
    supervisor: Arc<dyn ProcessSupervisor>,
    telemetry_source: Arc<dyn TelemetrySource>,
    balance_verifier: Arc<dyn BalanceVerifier>,
    accelerator: Arc<dyn NativeAcceleration>,
    control: Arc<dyn ControlBridge>,
    fault_injector: Arc<dyn FaultInjector>,
    store: Arc<dyn HarnessStateStore>,
    journal: Arc<dyn Journal>,
    policy: HarnessPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl OrchestrationHarness {
    #[allow(clippy::too_many_arguments)]
    #[doc = "New."] pub fn new(spec: ProcessSpec, supervisor: Arc<dyn ProcessSupervisor>,
        telemetry_source: Arc<dyn TelemetrySource>,
        balance_verifier: Arc<dyn BalanceVerifier>,
        accelerator: Arc<dyn NativeAcceleration>, control: Arc<dyn ControlBridge>,
        fault_injector: Arc<dyn FaultInjector>, store: Arc<dyn HarnessStateStore>,
        journal: Arc<dyn Journal>, policy: HarnessPolicy)
        -> Result<Self, HarnessError> {
        let policy = policy.validate()?;
        validate_spec(&spec, policy.max_identifier_len)?;
        let mut state = State {
            phase: HarnessPhase::Idle, process_id: None, process_alive: false,
            balance_atomic: policy.initial_capital_atomic, cumulative_pnl_atomic: 0,
            total_trades: 0, wins: 0, losses: 0, peak_pnl_atomic: 0,
            maximum_drawdown_atomic: 0, restart_count: 0,
            last_restart: None, next_restart: None, last_heartbeat: Instant::now(),
            last_telemetry_emit: Instant::now(), last_balance_verify: Instant::now(),
            telemetry_history: VecDeque::with_capacity(policy.telemetry_history_capacity),
            emergency: VecDeque::new(), healthy: true, shutting_down: false,
            tick_running: false, flush_in_progress: false, flush_result: None,
        };
        if let Some(saved) = store.load(policy.journal_timeout)? {
            state.cumulative_pnl_atomic = saved.cumulative_pnl_atomic;
            state.total_trades = saved.total_trades;
            state.wins = saved.wins;
            state.losses = saved.losses;
            state.peak_pnl_atomic = saved.peak_pnl_atomic;
            state.maximum_drawdown_atomic = saved.maximum_drawdown_atomic;
            state.restart_count = saved.restart_count.min(policy.maximum_restarts);
        }
        let harness = Self { spec, supervisor, telemetry_source, balance_verifier,
            accelerator, control, fault_injector, store, journal, policy,
            state: Mutex::new(state), state_cv: Condvar::new(),
            flush_cv: Condvar::new(), started: Instant::now() };
        harness.journal_or_buffer(JournalEvent::Initialized { phase: HarnessPhase::Idle,
            wall_ms: unix_ms(), mono_ms: millis(harness.started.elapsed()) })?;
        Ok(harness)
    }

    #[doc = "Start."] pub fn start(&self) -> Result<(), HarnessError> {
        self.ensure_running()?;
        {
            let state = self.state.lock().map_err(poison)?;
            if state.process_alive { return Ok(()); }
        }
        let receipt = self.supervisor.spawn(&self.spec)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.phase = HarnessPhase::Running;
            state.process_id = Some(receipt.process_id);
            state.process_alive = true;
            state.last_heartbeat = Instant::now();
            state.next_restart = None;
        }
        self.journal_or_buffer(JournalEvent::ProcessStarted {
            process_id: receipt.process_id, restart_count: self.status().restart_count,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })
    }

    #[doc = "Tick."] pub fn tick(&self) -> Result<HarnessStatus, HarnessError> {
        self.ensure_running()?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.tick_running {
                return Err(HarnessError::new(ErrorKind::Capacity,
                    "harness tick is already running", true));
            }
            state.tick_running = true;
        }
        let _guard = TickGuard { state: &self.state, cv: &self.state_cv };
        self.refresh_process()?;
        if let Some(frame) = self.telemetry_source.poll()? { self.apply_telemetry(frame)?; }
        self.verify_balance_if_due()?;
        self.enforce_safety()?;
        self.restart_if_due()?;
        self.emit_telemetry_if_due()?;
        self.persist()?;
        Ok(self.status())
    }

    #[doc = "Handle command."] pub fn handle_command(&self, command: ControlCommand)
        -> Result<CommandResult, HarnessError> {
        self.ensure_running()?;
        let (name, result) = match command {
            ControlCommand::Start => ("start", self.start().map(|_| CommandResult {
                accepted: true, message: "worker started".into() })),
            ControlCommand::Stop => ("stop", self.stop_worker(StopMode::Graceful).map(|_| CommandResult {
                accepted: true, message: "worker stopped".into() })),
            ControlCommand::Restart => ("restart", self.restart_now().map(|_| CommandResult {
                accepted: true, message: "worker restarted".into() })),
            ControlCommand::Status => ("status", Ok(CommandResult {
                accepted: true, message: format!("{:?}", self.status().phase) })),
            ControlCommand::CompactLogs => ("compact_logs",
                self.supervisor.compact_logs().map(|_| CommandResult {
                    accepted: true, message: "log compaction requested".into() })),
            ControlCommand::InjectFault { scenario } => {
                let scenario = validated(&scenario, self.policy.max_identifier_len)?;
                ("inject_fault", self.fault_injector.inject(&scenario).map(|_| CommandResult {
                    accepted: true, message: "fault scenario injected".into() }))
            }
        };
        self.journal_or_buffer(JournalEvent::CommandHandled { command: name.into(),
            accepted: result.is_ok(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })?;
        result
    }

    fn apply_telemetry(&self, mut frame: TelemetryFrame) -> Result<(), HarnessError> {
        validate_frame(&frame)?;
        if self.accelerator.active() {
            frame.suggested_tip_atomic = self.accelerator.suggested_tip(&frame)?;
            frame.toxicity_ppm = self.accelerator.toxicity_ppm(&frame)?;
        }
        let telemetry = {
            let mut state = self.state.lock().map_err(poison)?;
            state.balance_atomic = frame.balance_atomic;
            state.cumulative_pnl_atomic = frame.cumulative_pnl_atomic;
            state.total_trades = frame.total_trades;
            state.peak_pnl_atomic = state.peak_pnl_atomic.max(frame.cumulative_pnl_atomic);
            let drawdown = state.peak_pnl_atomic.saturating_sub(frame.cumulative_pnl_atomic);
            state.maximum_drawdown_atomic = state.maximum_drawdown_atomic
                .max(u128::try_from(drawdown).unwrap_or(u128::MAX));
            state.last_heartbeat = Instant::now();
            let telemetry = HarnessTelemetry { frame: frame.clone(), phase: state.phase,
                process_id: state.process_id, restart_count: state.restart_count,
                dead_man_ok: true, acceleration_active: self.accelerator.active(),
                progress_ppm: progress_ppm(frame.cumulative_pnl_atomic,
                    self.policy.target_profit_atomic),
                uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() };
            if state.telemetry_history.len() == self.policy.telemetry_history_capacity {
                state.telemetry_history.pop_front();
            }
            state.telemetry_history.push_back(telemetry.clone());
            telemetry
        };
        self.journal_or_buffer(JournalEvent::Telemetry { telemetry })
    }

    fn refresh_process(&self) -> Result<(), HarnessError> {
        let status = self.supervisor.status()?;
        let mut schedule = false;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.process_id = status.process_id;
            if status.alive {
                state.process_alive = true;
                if let Some(wall) = status.last_heartbeat_wall_ms {
                    let age = unix_ms().saturating_sub(wall);
                    state.last_heartbeat = Instant::now()
                        .checked_sub(Duration::from_millis(age)).unwrap_or_else(Instant::now);
                }
            } else if state.process_alive {
                state.process_alive = false;
                schedule = true;
            }
        }
        if schedule { self.schedule_restart()?; }
        Ok(())
    }

    fn enforce_safety(&self) -> Result<(), HarnessError> {
        let status = self.status();
        if status.balance_atomic < self.policy.emergency_minimum_atomic
            || status.balance_atomic < self.policy.minimum_reserve_atomic {
            {
                let mut state = self.state.lock().map_err(poison)?;
                state.phase = HarnessPhase::Breach;
                state.healthy = false;
            }
            self.journal_or_buffer(JournalEvent::CapitalBreach {
                balance_atomic: status.balance_atomic,
                threshold_atomic: self.policy.minimum_reserve_atomic,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
            self.stop_worker(StopMode::Immediate)?;
            return Err(HarnessError::new(ErrorKind::CapitalBreach,
                "capital reserve breached; worker stopped", false));
        }
        if status.cumulative_pnl_atomic >= self.policy.target_profit_atomic {
            self.state.lock().map_err(poison)?.phase = HarnessPhase::Success;
            self.journal_or_buffer(JournalEvent::TargetReached {
                pnl_atomic: status.cumulative_pnl_atomic,
                target_atomic: self.policy.target_profit_atomic,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
            self.stop_worker(StopMode::Graceful)?;
        }
        let idle = self.state.lock().map_err(poison)?.last_heartbeat.elapsed();
        if status.process_alive && idle > self.policy.dead_man_timeout {
            self.state.lock().map_err(poison)?.healthy = false;
            self.journal_or_buffer(JournalEvent::DeadManTriggered {
                idle_ms: millis(idle), wall_ms: unix_ms(),
                mono_ms: millis(self.started.elapsed()) })?;
            self.stop_worker(StopMode::Immediate)?;
            self.schedule_restart()?;
        }
        Ok(())
    }

    fn verify_balance_if_due(&self) -> Result<(), HarnessError> {
        let due = self.state.lock().map_err(poison)?.last_balance_verify.elapsed()
            >= self.policy.balance_verification_interval;
        if !due { return Ok(()); }
        let balance = self.balance_verifier.verified_balance()?;
        let mut state = self.state.lock().map_err(poison)?;
        state.balance_atomic = balance;
        state.last_balance_verify = Instant::now();
        Ok(())
    }

    fn schedule_restart(&self) -> Result<(), HarnessError> {
        let (attempt, backoff) = {
            let mut state = self.state.lock().map_err(poison)?;
            if state.shutting_down || state.phase == HarnessPhase::Success
                || state.phase == HarnessPhase::Breach { return Ok(()); }
            if state.restart_count >= self.policy.maximum_restarts {
                state.healthy = false;
                return Err(HarnessError::new(ErrorKind::Supervision,
                    "maximum restart count reached", false));
            }
            if let Some(previous) = state.last_restart {
                if previous.elapsed() < self.policy.restart_cooldown {
                    return Ok(());
                }
            }
            state.restart_count = state.restart_count.saturating_add(1);
            state.last_restart = Some(Instant::now());
            let backoff = restart_backoff(&self.policy, state.restart_count);
            state.next_restart = Some(Instant::now() + backoff.max(self.policy.restart_cooldown));
            state.phase = HarnessPhase::Backoff;
            (state.restart_count, backoff)
        };
        self.journal_or_buffer(JournalEvent::RestartScheduled { attempt,
            backoff_ms: millis(backoff), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })
    }

    fn restart_if_due(&self) -> Result<(), HarnessError> {
        let due = self.state.lock().map_err(poison)?.next_restart
            .map(|deadline| Instant::now() >= deadline).unwrap_or(false);
        if due { self.start()?; }
        Ok(())
    }
    fn restart_now(&self) -> Result<(), HarnessError> {
        self.stop_worker(StopMode::Graceful)?;
        self.start()
    }
    fn stop_worker(&self, mode: StopMode) -> Result<(), HarnessError> {
        self.supervisor.stop(mode, self.policy.shutdown_grace)?;
        let mut state = self.state.lock().map_err(poison)?;
        state.process_alive = false;
        state.process_id = None;
        if !matches!(state.phase, HarnessPhase::Success | HarnessPhase::Breach) {
            state.phase = HarnessPhase::Idle;
        }
        drop(state);
        self.journal_or_buffer(JournalEvent::ProcessStopped { mode,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })
    }

    fn emit_telemetry_if_due(&self) -> Result<(), HarnessError> {
        let telemetry = {
            let mut state = self.state.lock().map_err(poison)?;
            if state.last_telemetry_emit.elapsed() < self.policy.telemetry_interval {
                return Ok(());
            }
            state.last_telemetry_emit = Instant::now();
            state.telemetry_history.back().cloned()
        };
        if let Some(telemetry) = telemetry {
            self.control.publish_telemetry(&telemetry)?;
        }
        self.control.publish_status(&self.status())
    }

    #[doc = "Status."] pub fn status(&self) -> HarnessStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        HarnessStatus { component: "OrchestrationHarness", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, phase: state.phase,
            process_id: state.process_id, process_alive: state.process_alive,
            balance_atomic: state.balance_atomic,
            cumulative_pnl_atomic: state.cumulative_pnl_atomic,
            target_profit_atomic: self.policy.target_profit_atomic,
            total_trades: state.total_trades,
            win_rate_ppm: if state.wins + state.losses == 0 { 0 } else {
                i64::try_from(state.wins.saturating_mul(PPM_SCALE as u64)
                    / (state.wins + state.losses)).unwrap_or(PPM_SCALE) },
            maximum_drawdown_atomic: state.maximum_drawdown_atomic,
            restart_count: state.restart_count,
            acceleration_active: self.accelerator.active(),
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Shutdown."] pub fn shutdown(&self) -> Result<(), HarnessError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.phase = HarnessPhase::Stopping;
        state.flush_in_progress = true;
        while state.tick_running { state = self.state_cv.wait(state).map_err(poison)?; }
        drop(state);
        let result = self.stop_worker(StopMode::Graceful)
            .and_then(|_| self.persist())
            .and_then(|_| self.accelerator.flush())
            .and_then(|_| self.persist_emergency())
            .and_then(|_| self.journal.log(&JournalEvent::Flushed {
                phase: HarnessPhase::Stopped, restart_count: self.status().restart_count,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
                self.policy.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        state.phase = HarnessPhase::Stopped;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn persist(&self) -> Result<(), HarnessError> {
        let snapshot = {
            let state = self.state.lock().map_err(poison)?;
            StoredHarnessState { version: VERSION,
                cumulative_pnl_atomic: state.cumulative_pnl_atomic,
                total_trades: state.total_trades, wins: state.wins, losses: state.losses,
                peak_pnl_atomic: state.peak_pnl_atomic,
                maximum_drawdown_atomic: state.maximum_drawdown_atomic,
                restart_count: state.restart_count, saved_wall_ms: unix_ms() }
        };
        self.store.save_atomic(&snapshot, self.policy.journal_timeout)
    }
    fn persist_emergency(&self) -> Result<(), HarnessError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.policy.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }
    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), HarnessError> {
        match self.journal.log(&event, self.policy.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.policy.emergency_capacity {
                    state.healthy = false;
                    return Err(HarnessError::new(ErrorKind::Capacity,
                        "emergency journal full; harness blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), HarnessError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(HarnessError::new(ErrorKind::ShuttingDown,
                "orchestration harness is shut down", false))
        } else { Ok(()) }
    }
}

struct TickGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for TickGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.tick_running = false;
            self.cv.notify_all();
        }
    }
}
fn restart_backoff(policy: &HarnessPolicy, attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(31);
    let multiplier = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    policy.restart_backoff_base.checked_mul(multiplier)
        .unwrap_or(policy.restart_backoff_cap).min(policy.restart_backoff_cap)
}
fn progress_ppm(pnl: i128, target: i128) -> i64 {
    if target <= 0 { return 0; }
    let value = pnl.max(0).saturating_mul(i128::from(PPM_SCALE)) / target;
    i64::try_from(value.min(i128::from(PPM_SCALE))).unwrap_or(PPM_SCALE)
}
fn validate_spec(spec: &ProcessSpec, max: usize) -> Result<(), HarnessError> {
    validated(&spec.executable, max)?;
    validated(&spec.environment_profile, max)?;
    for argument in &spec.arguments { validated(argument, max)?; }
    Ok(())
}
fn validate_frame(frame: &TelemetryFrame) -> Result<(), HarnessError> {
    if !(0..=PPM_SCALE).contains(&frame.win_rate_ppm)
        || !(0..=PPM_SCALE).contains(&frame.toxicity_ppm)
        || frame.observed_wall_ms == 0
        || frame.observed_wall_ms > unix_ms().saturating_add(5 * 60 * 1_000) {
        Err(HarnessError::invalid("telemetry frame failed validation"))
    } else { Ok(()) }
}
fn validated(value: &str, max: usize) -> Result<String, HarnessError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(HarnessError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> HarnessError {
    HarnessError::new(ErrorKind::Poisoned, "orchestration-harness lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
