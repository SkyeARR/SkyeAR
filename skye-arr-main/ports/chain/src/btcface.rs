//! Hardened Rust interface derived from `btcface.docx`.
//!
//! Intended behavior
//! -----------------
//! Defines the chain-adapter boundary used by a trading strategy. Implementations
//! provide identity, startup validation, balances, token metadata, pricing, swap
//! quotes and execution, transfers, fee estimates, confirmations, approvals, and
//! optional liquid-staking operations. The interface performs no networking or
//! signing itself; concrete adapters supply those behaviors.
//!
//! Runtime characteristics
//! -----------------------
//! Constructing and validating request/value types is O(L), where L is the total
//! input-string length. Trait dispatch and future creation are O(1). Network,
//! quote, execution, and confirmation runtimes are adapter/provider dependent.
//! Token metadata caching belongs to the concrete adapter and must be bounded.
//!
//! Source normalization
//! --------------------
//! The source document is a malformed abstract JavaScript interface and mixes
//! BTC naming with Ethereum-specific terms such as Wei, Lido, and an Ethereum
//! universal router. This rewrite uses chain-neutral names while retaining the
//! optional staking and liquid-staking-token operations as explicit capabilities.
//! No private key, mnemonic, or signing secret is accepted by this interface.
//!
//! Posture: Interface derived from the Bitcoin face document. Persisting an idempotency key is a requirement stated for a future broadcaster. This file does not broadcast, and skye does not call it.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

#[doc = "Chain Future."] pub type ChainFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ChainError>> + Send + 'a>>;

/// Non-negative amount in a token's smallest unit.
///
/// `u128` covers common chain quantities without accepting negative values. A
/// concrete adapter targeting quantities wider than 128 bits should replace
/// this alias with an audited fixed-width integer type.
pub type AtomicAmount = u128;

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Address."] pub struct Address(String);

impl Address {
    #[doc = "MAX LEN."] pub const MAX_LEN: usize = 256;

    #[doc = "Parse."] pub fn parse(value: impl Into<String>) -> Result<Self, ChainError> {
        let value = value.into();
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.len() > Self::MAX_LEN {
            return Err(ChainError::invalid_input("address length is invalid"));
        }
        if trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
            return Err(ChainError::invalid_input("address contains whitespace or control characters"));
        }
        Ok(Self(trimmed.to_owned()))
    }

    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Transaction Id."] pub struct TransactionId(String);

impl TransactionId {
    #[doc = "MAX LEN."] pub const MAX_LEN: usize = 256;

    #[doc = "Parse."] pub fn parse(value: impl Into<String>) -> Result<Self, ChainError> {
        let value = value.into();
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.len() > Self::MAX_LEN {
            return Err(ChainError::invalid_input("transaction id length is invalid"));
        }
        if trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
            return Err(ChainError::invalid_input("transaction id contains whitespace or control characters"));
        }
        Ok(Self(trimmed.to_owned()))
    }

    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Asset Id."] pub enum AssetId {
    #[doc = "Native."] Native,
    #[doc = "Token."] Token(Address),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Trade Side."] pub enum TradeSide { #[doc = "Buy."] Buy, #[doc = "Sell."] Sell }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Slippage Bps."] pub struct SlippageBps(u16);

impl SlippageBps {
    /// A deliberately conservative default ceiling. Applications may enforce a
    /// lower limit before constructing requests.
    pub const MAX: u16 = 5_000;

    #[doc = "New."] pub fn new(value: u16) -> Result<Self, ChainError> {
        if value > Self::MAX {
            return Err(ChainError::invalid_input("slippage exceeds 5,000 basis points"));
        }
        Ok(Self(value))
    }

    #[doc = "Get."] pub fn get(self) -> u16 { self.0 }
}

#[derive(Clone, Debug)]
#[doc = "Token Metadata."] pub struct TokenMetadata {
    #[doc = "Symbol."] pub symbol: String,
    #[doc = "Decimals."] pub decimals: u8,
    #[doc = "Name."] pub name: String,
}

impl TokenMetadata {
    #[doc = "Validate."] pub fn validate(self) -> Result<Self, ChainError> {
        if self.symbol.trim().is_empty() || self.symbol.len() > 32 {
            return Err(ChainError::invalid_response("invalid token symbol"));
        }
        if self.name.trim().is_empty() || self.name.len() > 256 {
            return Err(ChainError::invalid_response("invalid token name"));
        }
        Ok(self)
    }
}

#[derive(Clone, Debug)]
#[doc = "Quote Request."] pub struct QuoteRequest {
    #[doc = "Token in."] pub token_in: AssetId,
    #[doc = "Token out."] pub token_out: AssetId,
    #[doc = "Amount in."] pub amount_in: AtomicAmount,
    #[doc = "Slippage."] pub slippage: SlippageBps,
}

impl QuoteRequest {
    #[doc = "Validate."] pub fn validate(&self) -> Result<(), ChainError> {
        if self.amount_in == 0 { return Err(ChainError::invalid_input("amount_in must be positive")); }
        if self.token_in == self.token_out { return Err(ChainError::invalid_input("input and output assets must differ")); }
        Ok(())
    }
}

#[derive(Clone, Debug)]
#[doc = "Quote."] pub struct Quote {
    #[doc = "Amount out."] pub amount_out: AtomicAmount,
    #[doc = "Amount out min."] pub amount_out_min: AtomicAmount,
    #[doc = "Price impact bps."] pub price_impact_bps: u32,
    #[doc = "Route."] pub route: String,
    /// Monotonic validity period supplied by the adapter. Callers must reject
    /// quotes after this duration; wall-clock timestamps are intentionally avoided.
    pub valid_for: Duration,
}

impl Quote {
    #[doc = "Validate."] pub fn validate(&self) -> Result<(), ChainError> {
        if self.amount_out == 0 || self.amount_out_min == 0 || self.amount_out_min > self.amount_out {
            return Err(ChainError::invalid_response("invalid quote amounts"));
        }
        if self.route.is_empty() || self.route.len() > 4_096 {
            return Err(ChainError::invalid_response("invalid route description"));
        }
        if self.valid_for.is_zero() { return Err(ChainError::invalid_response("quote already expired")); }
        Ok(())
    }
}

#[derive(Clone, Debug)]
#[doc = "Swap Request."] pub struct SwapRequest {
    #[doc = "Token in."] pub token_in: AssetId,
    #[doc = "Token out."] pub token_out: AssetId,
    #[doc = "Amount in."] pub amount_in: AtomicAmount,
    #[doc = "Amount out min."] pub amount_out_min: AtomicAmount,
    #[doc = "Slippage."] pub slippage: SlippageBps,
    #[doc = "Side."] pub side: TradeSide,
    /// Optional idempotency key generated by the caller and persisted before use.
    pub idempotency_key: String,
}

impl SwapRequest {
    #[doc = "Validate."] pub fn validate(&self) -> Result<(), ChainError> {
        if self.amount_in == 0 || self.amount_out_min == 0 {
            return Err(ChainError::invalid_input("swap amounts must be positive"));
        }
        if self.token_in == self.token_out { return Err(ChainError::invalid_input("input and output assets must differ")); }
        if self.idempotency_key.trim().is_empty() || self.idempotency_key.len() > 128
            || self.idempotency_key.bytes().any(|b| b.is_ascii_control())
        {
            return Err(ChainError::invalid_input("invalid idempotency key"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
#[doc = "Swap Receipt."] pub struct SwapReceipt {
    #[doc = "Transaction id."] pub transaction_id: TransactionId,
    #[doc = "Amount in."] pub amount_in: AtomicAmount,
    #[doc = "Amount out."] pub amount_out: AtomicAmount,
    /// Estimated or observed fee expressed in native atomic units. Integer units
    /// avoid the precision loss present in the source's JavaScript `number`.
    pub fee_native_atomic: AtomicAmount,
}

#[derive(Clone, Debug)]
#[doc = "Fee Data."] pub struct FeeData {
    #[doc = "Fee rate."] pub fee_rate: AtomicAmount,
    #[doc = "Priority rate."] pub priority_rate: AtomicAmount,
}

#[derive(Clone, Debug)]
#[doc = "Confirmation."] pub struct Confirmation {
    #[doc = "Success."] pub success: bool,
    #[doc = "Block number."] pub block_number: u64,
    #[doc = "Fee units used."] pub fee_units_used: AtomicAmount,
}

#[derive(Clone, Debug)]
#[doc = "Approval Outcome."] pub enum ApprovalOutcome {
    #[doc = "Already Sufficient."] AlreadySufficient,
    #[doc = "Submitted."] Submitted(TransactionId),
    #[doc = "Unsupported."] Unsupported,
}

#[derive(Clone, Debug)]
#[doc = "Stake Receipt."] pub struct StakeReceipt {
    #[doc = "Transaction id."] pub transaction_id: TransactionId,
    #[doc = "Amount in."] pub amount_in: AtomicAmount,
}

#[derive(Clone, Debug)]
#[doc = "Liquid Stake Swap Request."] pub struct LiquidStakeSwapRequest {
    #[doc = "Token address."] pub token_address: Address,
    #[doc = "Amount in."] pub amount_in: AtomicAmount,
    #[doc = "Amount out min."] pub amount_out_min: AtomicAmount,
    #[doc = "Idempotency key."] pub idempotency_key: String,
}

#[derive(Clone, Debug)]
#[doc = "Liquid Stake Swap Receipt."] pub struct LiquidStakeSwapReceipt {
    #[doc = "Transaction id."] pub transaction_id: TransactionId,
    #[doc = "Amount in."] pub amount_in: AtomicAmount,
    #[doc = "Amount out min."] pub amount_out_min: AtomicAmount,
    #[doc = "Route."] pub route: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Invalid Response."] InvalidResponse,
    #[doc = "Misconfigured."] Misconfigured,
    #[doc = "Unavailable."] Unavailable,
    #[doc = "Timeout."] Timeout,
    #[doc = "Unsupported."] Unsupported,
    #[doc = "Rejected."] Rejected,
    #[doc = "Internal."] Internal,
}

#[derive(Clone, Debug)]
#[doc = "Chain Error."] pub struct ChainError {
    #[doc = "Kind."] pub kind: ErrorKind,
    /// Safe, bounded operational message. Never place secrets or signed payloads here.
    pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}

impl ChainError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 1_024 { message.truncate(floor_char_boundary(&message, 1_024)); }
        Self { kind, message, retryable }
    }
    #[doc = "Invalid input."] pub fn invalid_input(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message, false) }
    #[doc = "Invalid response."] pub fn invalid_response(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidResponse, message, false) }
}

impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for ChainError {}

/// Thread-safe, asynchronous chain adapter boundary.
///
/// Implementations must:
/// - enforce provider timeouts and response-size limits;
/// - verify chain/network identity during `boot`;
/// - never log signing material or raw signed transactions;
/// - persist idempotency keys before broadcasting value-moving transactions;
/// - return `Unavailable` for transient balance/price failures rather than
///   conflating failure with a legitimate zero value.
pub trait ChainAdapter: Send + Sync {
    #[doc = "Name."] fn name(&self) -> &str;
    #[doc = "Account address."] fn account_address(&self) -> Option<&Address>;

    #[doc = "Boot."] fn boot(&self) -> ChainFuture<'_, ()>;

    /// Human-readable native balance. This is display-only and must not be used
    /// for settlement or transaction construction.
    fn native_balance_display(&self) -> ChainFuture<'_, Option<f64>>;
    #[doc = "Native balance atomic."] fn native_balance_atomic(&self) -> ChainFuture<'_, Option<AtomicAmount>>;
    #[doc = "Token balance."] fn token_balance(&self, token: &Address) -> ChainFuture<'_, AtomicAmount>;
    #[doc = "Token metadata."] fn token_metadata(&self, token: &Address) -> ChainFuture<'_, TokenMetadata>;

    /// USD price for display/risk estimation. `None` represents unavailable data;
    /// a legitimate zero is not overloaded as an error sentinel.
    fn native_price_usd(&self) -> ChainFuture<'_, Option<f64>>;

    #[doc = "Quote."] fn quote(&self, request: QuoteRequest) -> ChainFuture<'_, Quote>;
    #[doc = "Execute swap."] fn execute_swap(&self, request: SwapRequest) -> ChainFuture<'_, SwapReceipt>;
    #[doc = "Send native."] fn send_native(
        &self,
        to: Address,
        amount: AtomicAmount,
        idempotency_key: String,
    ) -> ChainFuture<'_, TransactionId>;

    #[doc = "Fee data."] fn fee_data(&self) -> ChainFuture<'_, FeeData>;
    #[doc = "Estimate swap fee native atomic."] fn estimate_swap_fee_native_atomic(&self) -> ChainFuture<'_, AtomicAmount>;
    #[doc = "Wait for confirmation."] fn wait_for_confirmation(
        &self,
        transaction_id: TransactionId,
        confirmations: u32,
        timeout: Duration,
    ) -> ChainFuture<'_, Confirmation>;

    #[doc = "Ensure allowance."] fn ensure_allowance(
        &self,
        token: Address,
        spender: Address,
        amount: AtomicAmount,
    ) -> ChainFuture<'_, ApprovalOutcome>;

    /// Optional capability corresponding to the source document's Lido method.
    fn stake_native(
        &self,
        _amount: AtomicAmount,
        _referral: Option<Address>,
        _idempotency_key: String,
    ) -> ChainFuture<'_, StakeReceipt> {
        Box::pin(async { Err(ChainError::new(ErrorKind::Unsupported, "native staking is unsupported", false)) })
    }

    /// Optional capability corresponding to the source document's LST-to-native swap.
    fn swap_liquid_stake_for_native(
        &self,
        _request: LiquidStakeSwapRequest,
    ) -> ChainFuture<'_, LiquidStakeSwapReceipt> {
        Box::pin(async { Err(ChainError::new(ErrorKind::Unsupported, "liquid-stake swap is unsupported", false)) })
    }
}

fn floor_char_boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
