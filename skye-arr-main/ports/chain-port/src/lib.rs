//! Staged blockchain execution port separating UTXO and account-based transactions cleanly.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_fixed::NativeAmount;
use core_resilience::{Cancellation, Deadline};
use core_time::BoxFuture;
use core_types::OperationId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical chain identifier.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChainId(pub String);

/// Canonical asset identifier on a chain.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssetId(pub String);

/// Chain-specific address representation.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChainAddress(pub String);

/// Transaction finality level.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum FinalityLevel {
    /// Seen in mempool, not yet included in a block/slot.
    Mempool,
    /// Included in a block/slot, subject to reorganization.
    Included,
    /// Confirmed past probabilistic threshold.
    Confirmed,
    /// Economically or cryptographically finalized.
    Finalized,
}

/// Unsigned transaction payload prepared for signing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UnsignedTransaction {
    /// Target chain.
    pub chain: ChainId,
    /// Raw unsigned payload bytes.
    pub payload: Vec<u8>,
}

/// Signed transaction payload ready for broadcast.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SignedTransaction {
    /// Target chain.
    pub chain: ChainId,
    /// Raw signed transaction bytes.
    pub raw_bytes: Vec<u8>,
}

/// Intent to broadcast a signed transaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BroadcastIntent {
    /// Operation identifier for idempotency and journaling.
    pub operation_id: OperationId,
    /// Signed transaction to broadcast.
    pub transaction: SignedTransaction,
}

/// Receipt returned immediately after broadcast submission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BroadcastReceipt {
    /// Chain-assigned transaction hash or signature.
    pub tx_id: String,
    /// Target chain.
    pub chain: ChainId,
}

/// Confirmation status for a broadcast transaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Confirmation {
    /// Transaction identifier.
    pub tx_id: String,
    /// Current finality level.
    pub finality: FinalityLevel,
    /// Block or slot height, if included.
    pub height: Option<u64>,
}

/// Parameters required to prepare an unsigned transaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrepareRequest {
    /// Operation identifier for idempotency and journaling.
    pub operation_id: OperationId,
    /// Target chain.
    pub chain: ChainId,
    /// Source address.
    pub from: ChainAddress,
    /// Destination address.
    pub to: ChainAddress,
    /// Asset to transfer.
    pub asset: AssetId,
    /// Native amount to transfer.
    pub amount: NativeAmount,
}

/// Fee quote in native smallest units.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FeeQuote {
    /// Estimated total fee in native units.
    pub estimated_fee: NativeAmount,
    /// Optional priority fee component.
    pub priority_fee: Option<NativeAmount>,
}

/// Errors returned by [`ChainExecution`] operations.
#[derive(Debug, Error)]
pub enum ChainError {
    /// Transaction parameters or payload failed validation.
    #[error("invalid chain request: {reason}")]
    InvalidRequest {
        /// Validation failure reason.
        reason: String,
    },
    /// Simulation failed prior to broadcast.
    #[error("transaction simulation failed: {reason}")]
    SimulationFailed {
        /// Simulation failure reason.
        reason: String,
    },
    /// Operation was cancelled.
    #[error("chain operation cancelled")]
    Cancelled,
    /// Operation exceeded its deadline.
    #[error("chain operation timed out")]
    Timeout,
    /// Chain RPC or transport is unavailable.
    #[error("chain endpoint unavailable: {message}")]
    Unavailable {
        /// Failure summary.
        message: String,
    },
}

impl ClassifiedError for ChainError {
    fn class(&self) -> FailureClass {
        match self {
            Self::InvalidRequest { .. } => FailureClass::InvalidInput,
            Self::SimulationFailed { .. } => FailureClass::PolicyRejected,
            Self::Cancelled => FailureClass::Cancelled,
            Self::Timeout => FailureClass::Timeout,
            Self::Unavailable { .. } => FailureClass::DependencyUnavailable,
        }
    }

    fn retryable(&self) -> bool {
        self.class().is_default_retryable()
    }
}

/// Staged blockchain execution port.
pub trait ChainExecution: Send + Sync + 'static {
    /// Prepares an unsigned transaction for `chain` and `operation_id`.    fn prepare(
        &self,
        request: PrepareRequest,
        deadline: Deadline,
        cancellation: &Cancellation,
    ) -> BoxFuture<'_, Result<UnsignedTransaction, ChainError>>;
    fn prepare<'a>(
        &'a self,
        operation_id: OperationId,
        chain: ChainId,
        from: ChainAddress,
        to: ChainAddress,
        asset: AssetId,
        amount: NativeAmount,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<UnsignedTransaction, ChainError>>;

    /// Simulates a signed transaction prior to broadcast.
    fn simulate<'a>(
        &'a self,
        transaction: &'a SignedTransaction,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<FeeQuote, ChainError>>;

    /// Broadcasts a signed transaction.
    fn broadcast<'a>(
        &'a self,
        intent: BroadcastIntent,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<BroadcastReceipt, ChainError>>;

    /// Queries the confirmation status of a broadcast transaction.
    fn transaction_status<'a>(
        &'a self,
        chain: ChainId,
        tx_id: &'a str,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<Confirmation, ChainError>>;

    /// Fetches a current fee quote for `chain`.
    fn fee_quote<'a>(
        &'a self,
        chain: ChainId,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<FeeQuote, ChainError>>;
}
