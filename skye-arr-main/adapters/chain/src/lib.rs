//! Bitcoin, Ethereum, and shared chain adapters. A supplied executor can broadcast. `skye` does not supply one.
//!
//! Posture: Bitcoinchainadapter and EthChainAdapter in this crate can broadcast when a caller supplies a client and a transaction. The Solana adapter is a different crate and can too. skye does not construct those clients. ChainExecutionAdapter::broadcast_transaction returns not implemented until a concrete type overrides it.
#![forbid(unsafe_code)]

#[allow(non_snake_case)]
pub mod Bitcoinchainadapter;
#[allow(non_snake_case)]
pub mod ChainExecutionAdapter;
#[allow(non_snake_case)]
pub mod EthChainAdapter;
pub mod priority_lane_strategy_v2;

pub use Bitcoinchainadapter::SATOSHIS_PER_BTC;
pub use Bitcoinchainadapter::BitcoinNetwork;
pub use Bitcoinchainadapter::ChainError;
pub use Bitcoinchainadapter::BitcoinAddress;
pub use Bitcoinchainadapter::Txid;
pub use Bitcoinchainadapter::Psbt;
pub use Bitcoinchainadapter::SpendPolicy;
pub use Bitcoinchainadapter::VerifiedTransaction;
pub use Bitcoinchainadapter::TransactionPolicyVerifier;
pub use Bitcoinchainadapter::RpcFeeEstimate;
pub use Bitcoinchainadapter::BitcoinRpc;
pub use Bitcoinchainadapter::HtlcLockRequest;
pub use Bitcoinchainadapter::HtlcRedeemRequest;
pub use Bitcoinchainadapter::HtlcRefundRequest;
pub use Bitcoinchainadapter::HtlcBuilder;
pub use Bitcoinchainadapter::DeferredHop;
pub use Bitcoinchainadapter::BitcoinChainAdapter;
pub use ChainExecutionAdapter::DIGEST_BYTES;
pub use ChainExecutionAdapter::AdapterError;
pub use ChainExecutionAdapter::CancellationToken;
pub use ChainExecutionAdapter::Digest;
pub use ChainExecutionAdapter::FlushPayload;
pub use ChainExecutionAdapter::FlushCheckpoint;
pub use ChainExecutionAdapter::CheckpointVerification;
pub use ChainExecutionAdapter::ChainExecutionOperations;
pub use EthChainAdapter::WEI_PER_ETH;
pub use EthChainAdapter::EthConfig;
pub use EthChainAdapter::EthError;
pub use EthChainAdapter::EthereumAddress;
pub use EthChainAdapter::TransactionHash;
pub use EthChainAdapter::TransactionPolicy;
pub use EthChainAdapter::RpcFeeData;
pub use EthChainAdapter::EthereumRpc;
pub use EthChainAdapter::HopReceipt;
pub use EthChainAdapter::MevStrategy;
pub use EthChainAdapter::MempoolConfig;
pub use priority_lane_strategy_v2::PPM;
pub use priority_lane_strategy_v2::Lane;
pub use priority_lane_strategy_v2::LanePolicy;
pub use priority_lane_strategy_v2::LaneError;
pub use priority_lane_strategy_v2::LaneAdapter;
pub use priority_lane_strategy_v2::Submission;
pub use priority_lane_strategy_v2::LaneStats;
pub use priority_lane_strategy_v2::LaneStatus;
pub use priority_lane_strategy_v2::PriorityLaneStrategy;
