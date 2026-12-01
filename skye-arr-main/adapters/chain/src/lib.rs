//! Workspace boundary for chain adapters and fail-closed orchestration.
//!
//! The adapter modules are currently compiled from their legacy source locations;
//! this keeps them inside the workspace lint and test boundary while migration is
//! staged. Move the implementations into this crate as follow-up cleanup.

#![forbid(unsafe_code)]

#[path = "../../../Bitcoinchainadapter.rs"]
pub mod bitcoin;
#[path = "../../../ChainExecutionAdapter.rs"]
pub mod execution;
#[path = "../../../EthChainAdapter.rs"]
pub mod ethereum;

pub mod safety_pipeline;
