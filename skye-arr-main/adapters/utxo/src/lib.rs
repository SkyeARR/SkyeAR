//! UTXO routing. Empty or refused transactions are not broadcast.
#![forbid(unsafe_code)]

pub mod utxo_rpc_adapter;

pub use utxo_rpc_adapter::VERSION;
pub use utxo_rpc_adapter::RpcPolicy;
pub use utxo_rpc_adapter::RpcError;
pub use utxo_rpc_adapter::RpcTransport;
pub use utxo_rpc_adapter::BalanceResult;
pub use utxo_rpc_adapter::HeightResult;
pub use utxo_rpc_adapter::BroadcastResult;
pub use utxo_rpc_adapter::TransactionStatus;
pub use utxo_rpc_adapter::RpcStats;
pub use utxo_rpc_adapter::RpcStatus;
pub use utxo_rpc_adapter::UtxoRpcAdapter;
