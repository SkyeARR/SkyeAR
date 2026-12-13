//! Observation and red-team MCP adapters.
//!
//! `core_pq_adapter` is always compiled. It no longer names the missing
//! `core_pq` crate or the dashboard. See that file for the lineage note.
//! The `core-pq` feature is retained so an old `--features core-pq` build
//! does not fail, and it does not select a second implementation.
//!
//! Posture: core_pq_adapter is always compiled. The core-pq feature is an empty alias. This crate does not start the dashboard and does not broadcast.
#![forbid(unsafe_code)]

pub mod core_mcp_adapter;
pub mod core_pq_adapter;
pub mod redteam_mcp_adapter;

pub use core_mcp_adapter::AdapterError;
pub use core_mcp_adapter::CoreStatus;
pub use core_mcp_adapter::CoreMcpAdapter;
pub use core_pq_adapter::CorePqVerifier;
pub use redteam_mcp_adapter::RedteamError;
pub use redteam_mcp_adapter::SimulationStatus;
pub use redteam_mcp_adapter::RedteamStatus;
pub use redteam_mcp_adapter::RedteamMcpAdapter;