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

pub trait ChainExecutor {
    fn execute_authorized(&self, proposal: &Proposal) -> Result<(), PipelineError>;
}
