//! Ethereum identity and fee estimates. Execution methods refuse until an executor is supplied.
//!
//! Posture: Identity and fee estimates. Execution methods refuse until an executor is supplied. skye does not supply one. The historical module name Etherumadapter stays.
#![forbid(unsafe_code)]

#[allow(non_snake_case)]
pub mod Etherumadapter;

pub use Etherumadapter::SCHEMA_VERSION;
pub use Etherumadapter::WEI_PER_ETH;
pub use Etherumadapter::EthereumConfig;
pub use Etherumadapter::ErrorKind;
pub use Etherumadapter::EthereumError;
pub use Etherumadapter::EthereumAddress;
pub use Etherumadapter::AddressCodec;
pub use Etherumadapter::Urgency;
pub use Etherumadapter::FeeEstimate;
pub use Etherumadapter::RpcFeeData;
pub use Etherumadapter::EthereumRpc;
pub use Etherumadapter::ExecutionProfile;
pub use Etherumadapter::MevStrategy;
pub use Etherumadapter::MempoolConfig;
pub use Etherumadapter::UnwindReason;
pub use Etherumadapter::Exposure;
pub use Etherumadapter::ForcedUnwindExecutor;
pub use Etherumadapter::JournalEvent;
pub use Etherumadapter::AdapterStatus;
pub use Etherumadapter::EthereumAdapter;
