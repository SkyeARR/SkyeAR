//! Chain contract. execute_authorized accepts an AuthorizedPlan and nothing weaker.
//!
//! Posture: execute_authorized accepts AuthorizedPlan only. seal_authorized is crate-private and has one call site, domains/safety/src/safety_pipeline.rs. This port does not open a socket.
#![forbid(unsafe_code)]

pub mod btcface;

pub use btcface::ChainFuture;
pub use btcface::AtomicAmount;
pub use btcface::Address;
pub use btcface::TransactionId;
pub use btcface::AssetId;
pub use btcface::TradeSide;
pub use btcface::SlippageBps;
pub use btcface::TokenMetadata;
pub use btcface::QuoteRequest;
pub use btcface::Quote;
pub use btcface::SwapRequest;
pub use btcface::SwapReceipt;
pub use btcface::FeeData;
pub use btcface::Confirmation;
pub use btcface::ApprovalOutcome;
pub use btcface::StakeReceipt;
pub use btcface::LiquidStakeSwapRequest;
pub use btcface::LiquidStakeSwapReceipt;
pub use btcface::ErrorKind;
pub use btcface::ChainError;
pub use btcface::ChainAdapter;

use port_driving::{PipelineError, Proposal};

/// A proposal that safety authorized and the journal durably recorded.
///
/// The field is private and the constructor is crate-private: a plan can
/// only come from [`seal_authorized`], whose sole call site is
/// `domain_safety::safety_pipeline`. That single-call-site rule is enforced
/// by a CI check.
#[derive(Debug)]
pub struct AuthorizedPlan {
    proposal: Proposal,
}

impl AuthorizedPlan {
    pub(crate) fn new(proposal: Proposal) -> Self {
        Self { proposal }
    }

    /// The authorized proposal. Read-only: a plan cannot be edited after the
    /// journal recorded it.
    pub fn proposal(&self) -> &Proposal {
        &self.proposal
    }
}

/// Seals an authorized proposal into an [`AuthorizedPlan`]. Call this only
/// from the safety pipeline, and only after the journal append has returned
/// `Ok`. CI rejects any other call site.
pub fn seal_authorized(proposal: Proposal) -> AuthorizedPlan {
    AuthorizedPlan::new(proposal)
}

#[doc = "Contract for chain executor."] pub trait ChainExecutor {
    #[doc = "Execute authorized."] fn execute_authorized(&self, plan: &AuthorizedPlan) -> Result<(), PipelineError>;
}
