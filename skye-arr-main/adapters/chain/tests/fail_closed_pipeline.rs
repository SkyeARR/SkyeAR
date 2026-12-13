//! The safety pipeline is included by path so this adapter crate does not depend on a domain service.
//!
//! Posture: Includes safety_pipeline by path so this crate does not depend on a domain crate. The included tests do not open a network. seal_authorized still has that one call site.
#![allow(unreachable_pub)]
#[path = "../../../domains/safety/src/safety_pipeline.rs"]
mod safety_pipeline;

use safety_pipeline::{
    AuthorizedPlan, ChainExecutor, ExecutionJournal, PipelineError, Proposal, ProposalSource,
    RiskEvaluator, SafetyAuthority,
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Probe {
    risk_allows: bool,
    safety_allows: bool,
    proposals: AtomicUsize,
    risks: AtomicUsize,
    authorizations: AtomicUsize,
    journal_writes: AtomicUsize,
    chain_calls: AtomicUsize,
}

impl Probe {
    fn new(risk_allows: bool, safety_allows: bool) -> Self {
        Self {
            risk_allows,
            safety_allows,
            proposals: AtomicUsize::new(0),
            risks: AtomicUsize::new(0),
            authorizations: AtomicUsize::new(0),
            journal_writes: AtomicUsize::new(0),
            chain_calls: AtomicUsize::new(0),
        }
    }
}

impl ProposalSource for Probe {
    fn propose(&self) -> Result<Proposal, PipelineError> {
        self.proposals.fetch_add(1, Ordering::SeqCst);
        Ok(Proposal { id: "adversarial-case".to_owned() })
    }
}

impl RiskEvaluator for Probe {
    fn evaluate(&self, _proposal: &Proposal) -> Result<bool, PipelineError> {
        self.risks.fetch_add(1, Ordering::SeqCst);
        Ok(self.risk_allows)
    }
}

impl SafetyAuthority for Probe {
    fn authorize(&self, _proposal: &Proposal) -> Result<bool, PipelineError> {
        self.authorizations.fetch_add(1, Ordering::SeqCst);
        Ok(self.safety_allows)
    }
}

impl ExecutionJournal for Probe {
    fn record_authorized(&self, _proposal: &Proposal) -> Result<(), PipelineError> {
        self.journal_writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl ChainExecutor for Probe {
    fn execute_authorized(&self, plan: &AuthorizedPlan) -> Result<(), PipelineError> {
        assert_eq!(plan.proposal().id, "adversarial-case");
        self.chain_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn risk_rejection_stops_before_authority_journal_and_chain() {
    let probe = Probe::new(false, true);

    assert_eq!(
        safety_pipeline::execute(&probe, &probe, &probe, &probe, &probe),
        Err(PipelineError::RiskRejected)
    );
    assert_eq!(probe.proposals.load(Ordering::SeqCst), 1);
    assert_eq!(probe.risks.load(Ordering::SeqCst), 1);
    assert_eq!(probe.authorizations.load(Ordering::SeqCst), 0);
    assert_eq!(probe.journal_writes.load(Ordering::SeqCst), 0);
    assert_eq!(probe.chain_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn safety_denial_stops_before_journal_and_chain() {
    let probe = Probe::new(true, false);

    assert_eq!(
        safety_pipeline::execute(&probe, &probe, &probe, &probe, &probe),
        Err(PipelineError::SafetyDenied)
    );
    assert_eq!(probe.proposals.load(Ordering::SeqCst), 1);
    assert_eq!(probe.risks.load(Ordering::SeqCst), 1);
    assert_eq!(probe.authorizations.load(Ordering::SeqCst), 1);
    assert_eq!(probe.journal_writes.load(Ordering::SeqCst), 0);
    assert_eq!(probe.chain_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn journal_failure_prevents_chain_execution() {
    struct FailingJournal(Probe);
    impl ProposalSource for FailingJournal {
        fn propose(&self) -> Result<Proposal, PipelineError> { self.0.propose() }
    }
    impl RiskEvaluator for FailingJournal {
        fn evaluate(&self, proposal: &Proposal) -> Result<bool, PipelineError> {
            self.0.evaluate(proposal)
        }
    }
    impl SafetyAuthority for FailingJournal {
        fn authorize(&self, proposal: &Proposal) -> Result<bool, PipelineError> {
            self.0.authorize(proposal)
        }
    }
    impl ExecutionJournal for FailingJournal {
        fn record_authorized(&self, _proposal: &Proposal) -> Result<(), PipelineError> {
            self.0.journal_writes.fetch_add(1, Ordering::SeqCst);
            Err(PipelineError::JournalUnavailable)
        }
    }
    impl ChainExecutor for FailingJournal {
        fn execute_authorized(&self, plan: &AuthorizedPlan) -> Result<(), PipelineError> {
            self.0.execute_authorized(plan)
        }
    }

    let probe = FailingJournal(Probe::new(true, true));
    assert_eq!(
        safety_pipeline::execute(&probe, &probe, &probe, &probe, &probe),
        Err(PipelineError::JournalUnavailable)
    );
    assert_eq!(probe.0.journal_writes.load(Ordering::SeqCst), 1);
    assert_eq!(probe.0.chain_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn fully_authorized_proposal_is_journaled_before_chain_call() {
    let probe = Probe::new(true, true);

    assert_eq!(
        safety_pipeline::execute(&probe, &probe, &probe, &probe, &probe),
        Ok(())
    );
    assert_eq!(probe.journal_writes.load(Ordering::SeqCst), 1);
    assert_eq!(probe.chain_calls.load(Ordering::SeqCst), 1);
}
