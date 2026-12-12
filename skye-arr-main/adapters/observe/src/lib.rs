//! Observation and red-team MCP adapters. Red-team reads stay behind the simulation gate. core-pq is off.
#![forbid(unsafe_code)]

pub mod core_mcp_adapter;
pub mod redteam_mcp_adapter;
// core_pq_adapter bridges a `core_pq` crate that is not a dependency of this
// workspace, and it names the domain-observe dashboard, which an adapter may
// not depend on. The feature stays off. The port is `port_safety::PqcVerifier`
// and the implementation that does not import the dashboard is
// `adapter_integrity::HybridPqcVerifier`.
#[cfg(feature = "core-pq")]
pub mod core_pq_adapter;

pub use core_mcp_adapter::AdapterError;
pub use core_mcp_adapter::CoreStatus;
pub use core_mcp_adapter::CoreMcpAdapter;
pub use redteam_mcp_adapter::RedteamError;
pub use redteam_mcp_adapter::SimulationStatus;
pub use redteam_mcp_adapter::RedteamStatus;
pub use redteam_mcp_adapter::RedteamMcpAdapter;
#[cfg(feature = "core-pq")]
pub use core_pq_adapter::CorePqVerifier;
