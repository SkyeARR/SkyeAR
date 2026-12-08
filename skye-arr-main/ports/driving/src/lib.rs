#![forbid(unsafe_code)]

/// A plan offered to risk only after integrity evidence is clear.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proposal {
    pub id: String,
}

/// Failure of the provisional coordinator. Not an order between ports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PipelineError {
    ProposalUnavailable,
    RiskRejected,
    RiskUnavailable,
    SafetyDenied,
    SafetyUnavailable,
    JournalUnavailable,
    ChainUnavailable,
}

pub trait ProposalSource {
    fn propose(&self) -> Result<Proposal, PipelineError>;
}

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
    pub entries: std::collections::BTreeMap<String, String>,
    /// Ed25519 signature over the canonical manifest, hex-encoded.
    pub ed25519_signature: String,
    /// ML-DSA-65 signature over the canonical manifest, hex-encoded.
    pub ml_dsa_65_signature: String,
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

pub trait RunMission {
    fn run(
        &self,
        request: MissionRequest,
        manifest: IntegrityManifest,
    ) -> Result<RunReport, RunnerError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HarnessPhase {
    Idle,
    Starting,
    Running,
    Backoff,
    Success,
    Breach,
    Stopping,
    Stopped,
}

#[derive(Clone, Debug)]
pub enum ControlCommand {
    Start,
    Stop,
    Restart,
    Status,
    InjectFault { scenario: String },
    CompactLogs,
}

#[derive(Clone, Debug)]
pub struct CommandResult {
    pub accepted: bool,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct HarnessError {
    pub message: String,
    pub retryable: bool,
}

#[derive(Clone, Debug)]
pub struct HarnessStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub phase: HarnessPhase,
    pub process_id: Option<u64>,
    pub process_alive: bool,
    pub balance_atomic: u128,
    pub cumulative_pnl_atomic: i128,
    pub target_profit_atomic: i128,
    pub total_trades: u64,
    pub win_rate_ppm: i64,
    pub maximum_drawdown_atomic: u128,
    pub restart_count: u32,
    pub acceleration_active: bool,
    pub emergency_depth: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

pub trait AcceptTick {
    fn tick(&self) -> Result<HarnessStatus, HarnessError>;
    fn handle_command(&self, command: ControlCommand) -> Result<CommandResult, HarnessError>;
}
