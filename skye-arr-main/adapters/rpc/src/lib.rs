//! RPC selection and connection status. Endpoints shown in status are redacted.
#![forbid(unsafe_code)]

pub mod rpc_selector;
pub mod high_quality_chain_connection;

pub use rpc_selector::Purpose;
pub use rpc_selector::TransportKind;
pub use rpc_selector::Provider;
pub use rpc_selector::TierStats;
pub use rpc_selector::ProviderStatus;
pub use rpc_selector::SelectorStatus;
pub use rpc_selector::RpcSelector;
pub use high_quality_chain_connection::ConnectionError;
pub use high_quality_chain_connection::BlockReference;
pub use high_quality_chain_connection::Confirmation;
pub use high_quality_chain_connection::SignatureStatus;
pub use high_quality_chain_connection::ChainTransport;
pub use high_quality_chain_connection::ConnectionStatus;
pub use high_quality_chain_connection::HighQualityChainConnection;
