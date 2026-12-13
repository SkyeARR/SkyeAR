//! Safety port types shared by the integrity watcher and the execution gate.
//!
//! This crate does not walk the disk and does not confine a process.
//!
//! Posture: Shared safety types. This crate does not seal a plan and does not broadcast.

#![forbid(unsafe_code)]

pub mod execution_safety_port;
pub mod pqc;

pub use execution_safety_port::VERSION;
pub use execution_safety_port::PPM_SCALE;
pub use execution_safety_port::SafetyVerdict;
pub use execution_safety_port::SafetyReason;
pub use execution_safety_port::SafetyDecision;
pub use execution_safety_port::ErrorKind;
pub use execution_safety_port::SafetyError;
pub use execution_safety_port::PriorityCostCheck;
pub use execution_safety_port::OrderingThreatCheck;
pub use execution_safety_port::LedgerLagCheck;
pub use execution_safety_port::VenueIntegrityCheck;
pub use execution_safety_port::CapitalReservationRequest;
pub use execution_safety_port::ReservationId;
pub use execution_safety_port::CapitalReservation;
pub use execution_safety_port::ReservationDecision;
pub use execution_safety_port::AvailableCapital;
pub use execution_safety_port::SafetyPortStatus;
pub use execution_safety_port::ExecutionSafetyPort;
pub use execution_safety_port::evaluate_all;
pub use execution_safety_port::fail_closed;

pub use pqc::PqcReport;
pub use pqc::PqcVerifier;

/// Whether this workspace still matches its signed baseline.
/// Returns evidence. Does not walk the disk and does not confine the process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntegrityEvidence {
    /// The baseline signature did not verify.
    pub bad_signature: bool,
    /// A path was added, removed, or its bytes changed.
    pub path_difference: bool,
    /// A decoy file under the trap directory changed.
    pub decoy_touched: bool,
}

/// Reads the latest integrity evidence. Implementations must not scan the tree.
pub trait WorkspaceIntegrity {
    /// The last recorded evidence. An empty result is not a clean tree.
    fn evidence(&self) -> IntegrityEvidence;
}
