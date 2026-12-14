//! Live-capital runner.
//!
//! Dry-run is the default. It signs through [`port_signer::PortSigner`] and
//! does not call the chain. Live mode calls the chain only after that sign
//! succeeds, and only when the caller constructed [`ExecutionMode::Live`].

use std::sync::Mutex;

use port_chain::{AuthorizedPlan, ChainExecutor};
use port_driving::PipelineError;
use port_signer::PortSigner;

/// Whether an authorized plan may leave the process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionMode {
    /// Sign and record. Do not broadcast.
    DryRun,
    /// Sign, then hand the plan to the chain executor.
    Live,
}

/// One authorized attempt. `sent` is true only after the chain executor returns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BroadcastRecord {
    /// Proposal id from the authorized plan.
    pub proposal_id: String,
    /// True when the inner executor ran.
    pub sent: bool,
}

/// Replaces the broadcast-refusal stub.
///
/// The memory factories still refuse raw sends. This runner is the path that
/// can broadcast, and it does so only in [`ExecutionMode::Live`].
pub struct LiveCapital<E, S> {
    mode: ExecutionMode,
    executor: E,
    signer: S,
    domain: &'static [u8],
    records: Mutex<Vec<BroadcastRecord>>,
}

impl<E, S> LiveCapital<E, S> {
    /// Dry-run. The executor is retained and must not be called.
    pub fn dry_run(executor: E, signer: S) -> Self {
        Self::new(ExecutionMode::DryRun, executor, signer)
    }

    /// Live mode. This constructor is the explicit opt-in. There is no default
    /// that selects it.
    pub fn live(executor: E, signer: S) -> Self {
        Self::new(ExecutionMode::Live, executor, signer)
    }

    fn new(mode: ExecutionMode, executor: E, signer: S) -> Self {
        Self {
            mode,
            executor,
            signer,
            domain: b"skye-arr/trading/v1",
            records: Mutex::new(Vec::new()),
        }
    }

    /// Mode this runner was constructed with.
    pub fn mode(&self) -> ExecutionMode {
        self.mode
    }

    /// Attempts so far. Lock poison returns an empty list rather than a send.
    pub fn records(&self) -> Vec<BroadcastRecord> {
        match self.records.lock() {
            Ok(records) => records.clone(),
            Err(_) => Vec::new(),
        }
    }
}

impl<E, S> ChainExecutor for LiveCapital<E, S>
where
    E: ChainExecutor,
    S: PortSigner,
{
    fn execute_authorized(&self, plan: &AuthorizedPlan) -> Result<(), PipelineError> {
        let signature = self
            .signer
            .sign(self.domain, plan.proposal().id.as_bytes())
            .map_err(|_| PipelineError::ChainUnavailable)?;
        if signature.is_empty() {
            return Err(PipelineError::ChainUnavailable);
        }
        let sent = match self.mode {
            ExecutionMode::DryRun => false,
            ExecutionMode::Live => {
                self.executor.execute_authorized(plan)?;
                true
            }
        };
        match self.records.lock() {
            Ok(mut records) => {
                records.push(BroadcastRecord {
                    proposal_id: plan.proposal().id.clone(),
                    sent,
                });
                Ok(())
            }
            Err(_) => Err(PipelineError::ChainUnavailable),
        }
    }
}

/// Parse an operator mode string. Anything other than the two spellings fails.
pub fn execution_mode(value: &str) -> Result<ExecutionMode, &'static str> {
    match value {
        "dry-run" => Ok(ExecutionMode::DryRun),
        "live" => Ok(ExecutionMode::Live),
        _ => Err("execution mode must be dry-run or live"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parser_is_exact() {
        assert_eq!(execution_mode("dry-run"), Ok(ExecutionMode::DryRun));
        assert_eq!(execution_mode("live"), Ok(ExecutionMode::Live));
        assert!(execution_mode("").is_err());
        assert!(execution_mode("LIVE").is_err());
        assert!(execution_mode("dry_run").is_err());
    }
}
