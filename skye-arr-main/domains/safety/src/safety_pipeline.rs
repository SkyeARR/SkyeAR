//! Minimal execution coordinator: risk and safety authorization precede all writes
//! and chain calls. An error or rejection at either boundary stops the pipeline.

use port_chain::ChainExecutor;
use port_driving::{PipelineError, Proposal};
use port_journal::ExecutionJournal;

pub use port_chain::ChainExecutor;
pub use port_driving::{PipelineError, Proposal};
pub use port_journal::ExecutionJournal;

pub trait ProposalSource {
    fn propose(&self) -> Result<Proposal, PipelineError>;
}

pub trait RiskEvaluator {
    fn evaluate(&self, proposal: &Proposal) -> Result<bool, PipelineError>;
}

pub trait SafetyAuthority {
    fn authorize(&self, proposal: &Proposal) -> Result<bool, PipelineError>;
}

/// Proposes, checks risk, obtains safety authorization, durably records intent,
/// then invokes the chain. No journal or chain method is called for a rejected or
/// indeterminate proposal.
pub fn execute<P, R, S, J, C>(
    proposer: &P,
    risk: &R,
    authority: &S,
    journal: &J,
    chain: &C,
) -> Result<(), PipelineError>
where
    P: ProposalSource,
    R: RiskEvaluator,
    S: SafetyAuthority,
    J: ExecutionJournal,
    C: ChainExecutor,
{
    let proposal = proposer.propose()?;
    if !risk.evaluate(&proposal).map_err(|_| PipelineError::RiskUnavailable)? {
        return Err(PipelineError::RiskRejected);
    }
    if !authority
        .authorize(&proposal)
        .map_err(|_| PipelineError::SafetyUnavailable)?
    {
        return Err(PipelineError::SafetyDenied);
    }
    journal.record_authorized(&proposal)?;
    chain.execute_authorized(&proposal)
}
