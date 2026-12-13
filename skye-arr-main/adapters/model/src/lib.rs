//! Model adapter. No network client is bundled.
//! The desk roles live in [`desk`]. They emit artifacts. They do not chat.
//!
//! Posture: No network client is bundled. desk emits artifacts. mind_adapter is not called by skye.
#![forbid(unsafe_code)]

pub mod desk;
pub mod mind_adapter;

pub use desk::Artifact;
pub use desk::Desk;
pub use desk::DeskError;
pub use desk::DeskEvent;
pub use desk::OperatingRole;
pub use desk::Source;
pub use desk::Vintage;
pub use mind_adapter::MindRole;
pub use mind_adapter::ModelReply;
pub use mind_adapter::AdapterError;
pub use mind_adapter::UniversalMindRouter;
pub use mind_adapter::EvidenceJournal;
pub use mind_adapter::StructuredDecoder;
pub use mind_adapter::AdapterConfig;
pub use mind_adapter::Assessment;
