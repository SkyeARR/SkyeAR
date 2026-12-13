//! Minimal execution coordinator: risk and safety authorization precede all writes
//! and chain calls. An error or rejection at either boundary stops the pipeline.
//!
//! Posture: memory::boot calls execute once. seal_authorized is called only here. The memory chain records the plan and does not broadcast. An error at risk or safety stops the pipeline.

pub use port_chain::{seal_authorized, AuthorizedPlan, ChainExecutor};
pub use port_driving::{PipelineError, Proposal};
pub use port_journal::ExecutionJournal;

#[doc = "Contract for proposal source."] pub trait ProposalSource {
    #[doc = "Propose."] fn propose(&self) -> Result<Proposal, PipelineError>;
}

#[doc = "Contract for risk evaluator."] pub trait RiskEvaluator {
    #[doc = "Evaluate."] fn evaluate(&self, proposal: &Proposal) -> Result<bool, PipelineError>;
}

#[doc = "Contract for safety authority."] pub trait SafetyAuthority {
    #[doc = "Authorize."] fn authorize(&self, proposal: &Proposal) -> Result<bool, PipelineError>;
}

/// Proposes, checks risk, obtains safety authorization, durably records intent,
/// then invokes the chain. No journal or chain method is called for a rejected or
/// indeterminate proposal. The chain receives an [`AuthorizedPlan`], sealed only
/// after the journal append returns `Ok`; a journal failure means no plan exists.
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
    let plan = seal_authorized(proposal);
    chain.execute_authorized(&plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Proposer;
    impl ProposalSource for Proposer {
        fn propose(&self) -> Result<Proposal, PipelineError> {
            Ok(Proposal { id: "p1".into() })
        }
    }

    struct Risk(Result<bool, PipelineError>);
    impl RiskEvaluator for Risk {
        fn evaluate(&self, _proposal: &Proposal) -> Result<bool, PipelineError> {
            self.0.clone()
        }
    }

    struct Authority(Result<bool, PipelineError>);
    impl SafetyAuthority for Authority {
        fn authorize(&self, _proposal: &Proposal) -> Result<bool, PipelineError> {
            self.0.clone()
        }
    }

    struct Trace {
        order: Mutex<Vec<&'static str>>,
        fail_journal: bool,
        seen: Mutex<Vec<String>>,
    }

    struct Journal(Arc<Trace>);
    impl ExecutionJournal for Journal {
        fn record_authorized(&self, _proposal: &Proposal) -> Result<(), PipelineError> {
            match self.0.order.lock() {
                Ok(mut order) => order.push("journal"),
                Err(_) => return Err(PipelineError::JournalUnavailable),
            }
            if self.0.fail_journal {
                Err(PipelineError::JournalUnavailable)
            } else {
                Ok(())
            }
        }
    }

    struct Chain(Arc<Trace>);
    impl ChainExecutor for Chain {
        fn execute_authorized(&self, plan: &AuthorizedPlan) -> Result<(), PipelineError> {
            match self.0.order.lock() {
                Ok(mut order) => order.push("chain"),
                Err(_) => return Err(PipelineError::ChainUnavailable),
            }
            match self.0.seen.lock() {
                Ok(mut seen) => seen.push(plan.proposal().id.clone()),
                Err(_) => return Err(PipelineError::ChainUnavailable),
            }
            Ok(())
        }
    }

    fn trace(fail_journal: bool) -> Arc<Trace> {
        Arc::new(Trace {
            order: Mutex::new(Vec::new()),
            fail_journal,
            seen: Mutex::new(Vec::new()),
        })
    }

    fn run(risk: Result<bool, PipelineError>, authority: Result<bool, PipelineError>, fail_journal: bool)
        -> (Result<(), PipelineError>, Arc<Trace>) {
        let traced = trace(fail_journal);
        let result = execute(
            &Proposer,
            &Risk(risk),
            &Authority(authority),
            &Journal(Arc::clone(&traced)),
            &Chain(Arc::clone(&traced)),
        );
        (result, traced)
    }

    fn order_of(traced: &Trace) -> Vec<&'static str> {
        match traced.order.lock() {
            Ok(order) => order.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn seen_of(traced: &Trace) -> Vec<String> {
        match traced.seen.lock() {
            Ok(seen) => seen.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    #[test]
    fn rejection_never_touches_the_journal_or_the_chain() {
        let (result, traced) = run(Ok(false), Ok(true), false);
        assert!(matches!(result, Err(PipelineError::RiskRejected)));
        assert!(order_of(&traced).is_empty());
        assert!(seen_of(&traced).is_empty());

        let (result, traced) = run(Ok(true), Ok(false), false);
        assert!(matches!(result, Err(PipelineError::SafetyDenied)));
        assert!(order_of(&traced).is_empty());

        let (result, traced) = run(Err(PipelineError::RiskUnavailable), Ok(true), false);
        assert!(matches!(result, Err(PipelineError::RiskUnavailable)));
        assert!(order_of(&traced).is_empty());
    }

    #[test]
    fn journal_error_means_no_plan_reaches_the_chain() {
        let (result, traced) = run(Ok(true), Ok(true), true);
        assert!(matches!(result, Err(PipelineError::JournalUnavailable)));
        assert_eq!(order_of(&traced), ["journal"]);
        assert!(seen_of(&traced).is_empty());
    }

    #[test]
    fn the_chain_sees_only_the_journaled_proposal() {
        let (result, traced) = run(Ok(true), Ok(true), false);
        assert!(result.is_ok());
        assert_eq!(order_of(&traced), ["journal", "chain"]);
        assert_eq!(seen_of(&traced), ["p1"]);
    }
}

