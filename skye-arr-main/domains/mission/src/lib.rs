//! Mission runner. A dry run journals and returns. A live mission is refused until a runner is explicitly configured.
//!
//! Posture: The mission binary refuses a live run before this runner. A dry run journals and returns. This library does not open a sandbox by itself.
#![forbid(unsafe_code)]

pub mod mission_runner;

pub use mission_runner::VERSION;
pub use mission_runner::ExitDisposition;
pub use mission_runner::FailureClass;
pub use mission_runner::RunnerError;
pub use mission_runner::RunnerPolicy;
pub use mission_runner::MissionRequest;
pub use mission_runner::IntegrityManifest;
pub use mission_runner::OperatorLockSource;
pub use mission_runner::ManifestVerifier;
pub use mission_runner::ManifestReceipt;
pub use mission_runner::MissionAgent;
pub use mission_runner::MissionExecution;
pub use mission_runner::BootstrapServices;
pub use mission_runner::Bootstrap;
pub use mission_runner::DigestProvider;
pub use mission_runner::JournalEvent;
pub use mission_runner::Journal;
pub use mission_runner::RunReport;
pub use mission_runner::TranscriptVerification;
pub use mission_runner::RunnerStatus;
pub use mission_runner::MissionRunner;
