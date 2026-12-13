//! Driving ports for a proposal, risk, safety, and the journal that must accept a plan before it is sealed.
//!
//! Posture: Contracts for propose, risk, safety, and the journal that must accept a plan before it is sealed. Implementing the trait is not a send.
#![forbid(unsafe_code)]

/// A plan offered to risk only after integrity evidence is clear.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proposal {
    #[doc = "Id."] pub id: String,
}

/// Failure of the provisional coordinator. Not an order between ports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PipelineError {
    #[doc = "Proposal Unavailable."] ProposalUnavailable,
    #[doc = "Risk Rejected."] RiskRejected,
    #[doc = "Risk Unavailable."] RiskUnavailable,
    #[doc = "Safety Denied."] SafetyDenied,
    #[doc = "Safety Unavailable."] SafetyUnavailable,
    #[doc = "Journal Unavailable."] JournalUnavailable,
    #[doc = "Chain Unavailable."] ChainUnavailable,
}

#[doc = "Contract for proposal source."] pub trait ProposalSource {
    #[doc = "Propose."] fn propose(&self) -> Result<Proposal, PipelineError>;
}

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
    #[doc = "Entries."] pub entries: std::collections::BTreeMap<String, String>,
    /// Ed25519 signature over the canonical manifest, hex-encoded.
    pub ed25519_signature: String,
    /// ML-DSA-65 signature over the canonical manifest, hex-encoded.
    pub ml_dsa_65_signature: String,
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

#[doc = "Contract for run mission."] pub trait RunMission {
    #[doc = "Run."] fn run(
        &self,
        request: MissionRequest,
        manifest: IntegrityManifest,
    ) -> Result<RunReport, RunnerError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Harness Phase."] pub enum HarnessPhase {
    #[doc = "Idle."] Idle,
    #[doc = "Starting."] Starting,
    #[doc = "Running."] Running,
    #[doc = "Backoff."] Backoff,
    #[doc = "Success."] Success,
    #[doc = "Breach."] Breach,
    #[doc = "Stopping."] Stopping,
    #[doc = "Stopped."] Stopped,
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
#[doc = "Command Result."] pub struct CommandResult {
    #[doc = "Accepted."] pub accepted: bool,
    #[doc = "Message."] pub message: String,
}

#[derive(Clone, Debug)]
#[doc = "Harness Error."] pub struct HarnessError {
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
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

#[doc = "Contract for accept tick."] pub trait AcceptTick {
    #[doc = "Tick."] fn tick(&self) -> Result<HarnessStatus, HarnessError>;
    #[doc = "Handle command."] fn handle_command(&self, command: ControlCommand) -> Result<CommandResult, HarnessError>;
}
