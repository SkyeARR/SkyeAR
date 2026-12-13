//! Sensory market-data port.
//!
//! Domains depend only on these traits. Concrete exchange clients, signers,
//! and record sinks live in adapters. This port carries no cryptography,
//! no HTTP, and no chain execution types.
//!
//! Posture: Market-data port. Sensory must not call a chain method from this contract. skye does not open a venue through it.

#![forbid(unsafe_code)]

use std::time::Duration;

/// A single order-book observation from a venue or a recorded stream.
#[derive(Debug, Clone)]
pub struct OrderBookSnapshot {
    #[doc = "Symbol."] pub symbol: String,
    #[doc = "Bid."] pub bid: f64,
    #[doc = "Ask."] pub ask: f64,
    #[doc = "Mid."] pub mid: f64,
    #[doc = "Volatility ppm."] pub volatility_ppm: u32,
    #[doc = "Timestamp ms."] pub timestamp_ms: u64,
}

#[derive(Debug, thiserror::Error)]
#[doc = "Sensory Error."] pub enum SensoryError {
    #[error("rate limited")]
    #[doc = "Rate Limited."] RateLimited,
    #[error("exchange error: {0}")]
    #[doc = "Exchange."] Exchange(String),
    #[error("configuration error: {0}")]
    #[doc = "Config."] Config(String),
    #[error("timeout")]
    #[doc = "Timeout."] Timeout,
    #[error("source unavailable: {0}")]
    #[doc = "Unavailable."] Unavailable(String),
    #[error("sequence gap: expected {expected}, got {got}")]
    #[doc = "Sequence Gap."] SequenceGap { #[doc = "Expected."] expected: u64, #[doc = "Got."] got: u64 },
    #[error("journal append failed: {0}")]
    #[doc = "Journal."] Journal(String),
    #[error("dual-signature failed: {0}")]
    #[doc = "Signature."] Signature(String),
    #[error("record sink failed: {0}")]
    #[doc = "Sink."] Sink(String),
    #[error("operator grant required")]
    #[doc = "Operator Grant Required."] OperatorGrantRequired,
}

/// Live market data. Implementations must use TLS 1.3 and must honor the
/// venue's rate-limit headers and sequence numbers.
pub trait SensorySource: Send + Sync + 'static {
    #[doc = "Fetch order book."] fn fetch_order_book(&self, symbol: &str, timeout: Duration) -> Result<OrderBookSnapshot, SensoryError>;
}

/// Hex-encoded hybrid signature (Ed25519 + ML-DSA-65) as produced by the
/// existing integrity scheme. Plain strings keep this port crypto-free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridSignatureHex {
    #[doc = "Ed25519."] pub ed25519: String,
    #[doc = "Ml dsa 65."] pub ml_dsa_65: String,
}

/// Signs sensory records with the existing dual-signature scheme. The only
/// implementation wraps `adapter-integrity`; no new key or trust root exists.
pub trait DualSigner: Send + Sync + 'static {
    /// Sign `msg`. The message must already carry the integrity domain
    /// separation prefix; the signer refuses anything else.
    fn sign(&self, msg: &[u8]) -> Result<HybridSignatureHex, SensoryError>;
    /// Verify a hybrid signature over `msg`. Setting a signed flag is allowed
    /// only after this returns `Ok`.
    fn verify(&self, msg: &[u8], sig: &HybridSignatureHex) -> Result<(), SensoryError>;
    /// Identifier of the existing key bundle, for operator display.
    fn key_id(&self) -> &str;
}

/// Append-only destination for dual-signed records. The desk holds only an
/// append capability: implementations wrap a file descriptor opened with
/// `O_APPEND` (or an equivalent store) so prior records cannot be rewritten
/// through this interface.
pub trait AppendOnlySink: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, record: &[u8]) -> Result<(), SensoryError>;
}

/// Recorded snapshot stream for replay. No live venue is touched on this
/// path; the same stream must produce the same decisions.
pub trait ReplaySource: Send + Sync + 'static {
    #[doc = "Stream."] fn stream(&self) -> Result<Vec<OrderBookSnapshot>, SensoryError>;
}

/// In-memory recorded stream.
#[derive(Debug, Clone)]
pub struct RecordedStream {
    #[doc = "Snapshots."] pub snapshots: Vec<OrderBookSnapshot>,
}

impl ReplaySource for RecordedStream {
    fn stream(&self) -> Result<Vec<OrderBookSnapshot>, SensoryError> {
        Ok(self.snapshots.clone())
    }
}

/// Verifies a frozen artifact (for example a learned-policy model) against
/// the existing dual-signature keys before it may load.
pub trait ArtifactVerifier: Send + Sync + 'static {
    #[doc = "Verify."] fn verify(&self, msg: &[u8], sig: &HybridSignatureHex) -> Result<(), SensoryError>;
}

/// Domain separation prefix for dual-signed sensory records. The first line
/// is the integrity watchdog's domain; the second scopes sensory records
/// inside it. The integrity signer refuses messages without this prefix.
pub const SENSORY_RECORD_DOMAIN: &[u8] = b"codebase-watchdog/baseline/v2\nsensory-record/v1\n";

/// Domain separation prefix for dual-signed frozen learned-policy models.
pub const SENSORY_MODEL_DOMAIN: &[u8] = b"codebase-watchdog/baseline/v2\nsensory-model/v1\n";
