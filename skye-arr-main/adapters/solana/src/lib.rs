//! Solana broadcast and shred ingest. The shred socket defaults to loopback and refuses a wildcard bind.
//!
//! Posture: The shred socket defaults to loopback and refuses a wildcard bind. skye does not open it. Leader-signature verification was not added. SolanaChainAdapter's correlation anchor is FNV-1a, not SHA-256 and not hybrid.
#![forbid(unsafe_code)]

#[allow(non_snake_case)]
pub mod SolanaChainAdapter;
#[allow(non_snake_case)]
pub mod SolanaShredAdapter;

pub use SolanaChainAdapter::SCHEMA_VERSION;
pub use SolanaChainAdapter::LAMPORTS_PER_SOL;
pub use SolanaChainAdapter::SolanaConfig;
pub use SolanaChainAdapter::SolanaError;
pub use SolanaChainAdapter::SolanaAddress;
pub use SolanaChainAdapter::Signature;
pub use SolanaChainAdapter::BundleId;
pub use SolanaChainAdapter::SerializedTransaction;
pub use SolanaChainAdapter::AddressCodec;
pub use SolanaChainAdapter::RpcFeeEstimate;
pub use SolanaChainAdapter::SolanaRpc;
pub use SolanaChainAdapter::EndpointFailure;
pub use SolanaChainAdapter::RpcSelector;
pub use SolanaChainAdapter::SecureRandom;
pub use SolanaChainAdapter::TipAccountProvider;
pub use SolanaChainAdapter::TipTransactionSigner;
pub use SolanaChainAdapter::JitoClient;
pub use SolanaChainAdapter::TransactionReconstructor;
pub use SolanaChainAdapter::TransactionReceipt;
pub use SolanaChainAdapter::BundleReceipt;
pub use SolanaChainAdapter::FeeEstimate;
pub use SolanaChainAdapter::MevStrategy;
pub use SolanaChainAdapter::Capabilities;
pub use SolanaChainAdapter::AdapterStatus;
pub use SolanaChainAdapter::BundleOptions;
pub use SolanaShredAdapter::VERSION;
pub use SolanaShredAdapter::SHRED_SIZE;
pub use SolanaShredAdapter::PROGRAM_ID_SIZE;
pub use SolanaShredAdapter::ShredConfig;
pub use SolanaShredAdapter::ShredError;
pub use SolanaShredAdapter::UdpTransport;
pub use SolanaShredAdapter::Reconstructor;
pub use SolanaShredAdapter::EvidenceSink;
pub use SolanaShredAdapter::HealthSink;
pub use SolanaShredAdapter::ProvenanceHasher;
pub use SolanaShredAdapter::DegradationReason;
pub use SolanaShredAdapter::HealthReport;
pub use SolanaShredAdapter::ProgramIntent;
pub use SolanaShredAdapter::ShredSnapshot;
pub use SolanaShredAdapter::ShredStatus;
