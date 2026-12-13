//! Stop rules for the desk. A plan is journaled here before it can be sealed, and only a sealed plan may be executed.
//!
//! Posture: A plan is journaled here before it can be sealed. memory::boot calls execute once. The other modules in this crate are not called by skye.
#![forbid(unsafe_code)]

pub mod integrity_verifier;
pub mod architecture_boundary_enforcer;
pub mod system_halt;
pub mod compound_safety_gate;
pub mod safety_pipeline;

pub use integrity_verifier::IntegrityError;
pub use integrity_verifier::Failure;
pub use integrity_verifier::ManifestResult;
pub use integrity_verifier::ResourceReader;
pub use integrity_verifier::IntegrityVerifier;
pub use architecture_boundary_enforcer::BoundaryPolicy;
pub use architecture_boundary_enforcer::BoundaryError;
pub use architecture_boundary_enforcer::SourceUnit;
pub use architecture_boundary_enforcer::SourceInventory;
pub use architecture_boundary_enforcer::ImportReference;
pub use architecture_boundary_enforcer::ImportParser;
pub use architecture_boundary_enforcer::ViolationKind;
pub use architecture_boundary_enforcer::BoundaryViolation;
pub use architecture_boundary_enforcer::ScanReport;
pub use architecture_boundary_enforcer::BoundaryStatus;
pub use architecture_boundary_enforcer::ArchitectureBoundaryEnforcer;
pub use system_halt::HaltPolicy;
pub use system_halt::HaltError;
pub use system_halt::HaltRequest;
pub use system_halt::CleanupResult;
pub use system_halt::HaltReport;
pub use system_halt::CleanupHandler;
pub use system_halt::HaltStatus;
pub use system_halt::SystemHalt;
pub use compound_safety_gate::PPM;
pub use compound_safety_gate::GatePolicy;
pub use compound_safety_gate::GateError;
pub use compound_safety_gate::LedgerStatus;
pub use compound_safety_gate::HealthStatus;
pub use compound_safety_gate::RegimeStatus;
pub use compound_safety_gate::TombstoneLedger;
pub use compound_safety_gate::RegimeDetector;
pub use compound_safety_gate::Action;
pub use compound_safety_gate::Detail;
pub use compound_safety_gate::Decision;
pub use compound_safety_gate::GateStatus;
pub use compound_safety_gate::CompoundSafetyGate;
pub use safety_pipeline::Proposal;
pub use safety_pipeline::PipelineError;
pub use safety_pipeline::ProposalSource;
pub use safety_pipeline::RiskEvaluator;
pub use safety_pipeline::SafetyAuthority;
pub use safety_pipeline::ExecutionJournal;
pub use safety_pipeline::ChainExecutor;
pub use safety_pipeline::execute;
