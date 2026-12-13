//! Hardened Rust rewrite of `adapters/chain/ethereum/EthChainAdapter.js` v1.0.
//!
//! Purpose
//! -------
//! Provides live Ethereum raw-transaction broadcasting through a selected RPC,
//! deterministic transaction provenance, address normalization, fee estimation,
//! health checks, MEV/mempool metadata, arbitrage-hop execution, observability,
//! emergency journaling, and terminal idempotent shutdown.
//!
//! Hardening changes
//! -----------------
//! Validates complete raw transactions and RPC responses; uses a deterministic
//! provenance commitment over the complete transaction rather than timestamps and a
//! truncated prefix; journals intent before broadcast; verifies the returned
//! commitment before completion; delegates checksum-aware address normalization,
//! cryptographic hashing, RPC transport, signing policy, and endpoint selection to
//! injected traits; bounds payloads, identifiers, fees, and queues; marks endpoint
//! failures; removes RPC URLs from status; and fails closed during shutdown.
//!
//! Posture: execute_raw broadcasts through the selected RPC when a caller invokes it. skye does not. A digest trait asking for Keccak-256 or SHA-256 is collision resistance for that payload, not an Ed25519 + ML-DSA-65 signature. The historical module name stays.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "1.0-rust";
#[doc = "WEI PER ETH."] pub const WEI_PER_ETH: u128 = 1_000_000_000_000_000_000;

#[derive(Clone, Debug)]
#[doc = "Eth Config."] pub struct EthConfig {
    #[doc = "Rpc timeout."] pub rpc_timeout: Duration,
    #[doc = "Health timeout."] pub health_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max raw transaction bytes."] pub max_raw_transaction_bytes: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Fallback base fee wei."] pub fallback_base_fee_wei: u128,
    #[doc = "Fallback priority fee wei."] pub fallback_priority_fee_wei: u128,
    #[doc = "Max fee per gas wei."] pub max_fee_per_gas_wei: u128,
    #[doc = "Price fallback microusd."] pub price_fallback_microusd: u128,
}
impl Default for EthConfig {
    fn default() -> Self {
        Self {
            rpc_timeout: Duration::from_secs(15),
            health_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
            max_raw_transaction_bytes: 512 * 1024,
            max_identifier_len: 256,
            emergency_capacity: 512,
            fallback_base_fee_wei: 14_000_000_000,
            fallback_priority_fee_wei: 2_000_000_000,
            max_fee_per_gas_wei: 1_000_000_000_000,
            price_fallback_microusd: 3_000_000_000,
        }
    }
}
impl EthConfig {
    fn validate(mut self) -> Result<Self, EthError> {
        if self.rpc_timeout.is_zero() || self.health_timeout.is_zero() || self.journal_timeout.is_zero() {
            return Err(EthError::invalid("timeouts must be positive"));
        }
        self.max_raw_transaction_bytes = self.max_raw_transaction_bytes.clamp(1, 4 * 1024 * 1024);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        if self.fallback_base_fee_wei == 0 || self.fallback_priority_fee_wei == 0
            || self.max_fee_per_gas_wei == 0 || self.price_fallback_microusd == 0
        {
            return Err(EthError::invalid("fee and price configuration must be positive"));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Invalid Address."] InvalidAddress, #[doc = "Invalid Response."] InvalidResponse, #[doc = "Policy Violation."] PolicyViolation, #[doc = "Rpc."] Rpc, #[doc = "Timeout."] Timeout,
    #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Unsupported."] Unsupported, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned, #[doc = "Arithmetic."] Arithmetic,
}
#[derive(Clone, Debug)]
#[doc = "Eth Error."] pub struct EthError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl EthError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for EthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for EthError {}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Ethereum Address."] pub struct EthereumAddress(String);
impl EthereumAddress { #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 } }
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Transaction Hash."] pub struct TransactionHash(String);
impl TransactionHash {
    #[doc = "Parse."] pub fn parse(value: impl Into<String>) -> Result<Self, EthError> {
        let value = value.into();
        if value.len() != 66 || !value.starts_with("0x")
            || !value[2..].bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(EthError::new(ErrorKind::InvalidResponse,
                "RPC returned an invalid Ethereum transaction hash", false));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}
#[derive(Clone, Debug)]
#[doc = "Raw Transaction."] pub struct RawTransaction(Vec<u8>);
impl RawTransaction {
    #[doc = "From hex."] pub fn from_hex(value: &str, max_bytes: usize) -> Result<Self, EthError> {
        let value = value.trim();
        if !value.starts_with("0x") || value.len() <= 2 || (value.len() - 2) % 2 != 0 {
            return Err(EthError::invalid("raw transaction must be nonempty 0x-prefixed even-length hex"));
        }
        let byte_count = (value.len() - 2) / 2;
        if byte_count > max_bytes {
            return Err(EthError::new(ErrorKind::Capacity, "raw transaction exceeds size limit", false));
        }
        let mut bytes = Vec::with_capacity(byte_count);
        for chunk in value.as_bytes()[2..].chunks_exact(2) {
            let text = std::str::from_utf8(chunk).map_err(|_| EthError::invalid("invalid transaction hex"))?;
            bytes.push(u8::from_str_radix(text, 16).map_err(|_| EthError::invalid("invalid transaction hex"))?);
        }
        Ok(Self(bytes))
    }
    #[doc = "As bytes."] pub fn as_bytes(&self) -> &[u8] { &self.0 }
}

#[doc = "Contract for address codec."] pub trait AddressCodec: Send + Sync + 'static {
    /// Must validate EVM syntax and checksum policy and return a canonical address.
    fn normalize(&self, value: &str) -> Result<EthereumAddress, EthError>;
}
#[doc = "Contract for cryptographic hasher."] pub trait CryptographicHasher: Send + Sync + 'static {
    /// Must return a collision-resistant digest, such as Keccak-256 or SHA-256.
    fn digest_hex(&self, bytes: &[u8]) -> Result<String, EthError>;
}
#[doc = "Contract for transaction policy."] pub trait TransactionPolicy: Send + Sync + 'static {
    #[doc = "Validate raw transaction."] fn validate_raw_transaction(&self, transaction: &RawTransaction, timeout: Duration)
        -> Result<(), EthError>;
}
#[derive(Clone, Debug)]
#[doc = "Rpc Fee Data."] pub struct RpcFeeData {
    #[doc = "Base fee per gas wei."] pub base_fee_per_gas_wei: u128,
    #[doc = "Priority fee per gas wei."] pub priority_fee_per_gas_wei: u128,
}
#[doc = "Contract for ethereum rpc."] pub trait EthereumRpc: Send + Sync + 'static {
    #[doc = "Send raw transaction."] fn send_raw_transaction(&self, transaction: &RawTransaction, timeout: Duration)
        -> Result<TransactionHash, EthError>;
    #[doc = "Block number."] fn block_number(&self, timeout: Duration) -> Result<u64, EthError>;
    #[doc = "Fee data."] fn fee_data(&self, timeout: Duration) -> Result<RpcFeeData, EthError>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Endpoint Failure."] pub enum EndpointFailure { #[doc = "Timeout."] Timeout, #[doc = "Rpc."] Rpc, #[doc = "Invalid Response."] InvalidResponse, #[doc = "Transport."] Transport }
#[doc = "Contract for rpc selector."] pub trait RpcSelector: Send + Sync + 'static {
    #[doc = "Select for execution."] fn select_for_execution(&self, chain: &str) -> Result<Arc<dyn EthereumRpc>, EthError>;
    #[doc = "Mark failure."] fn mark_failure(&self, chain: &str, cause: EndpointFailure);
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Broadcast Intent."] BroadcastIntent { #[doc = "Commitment."] commitment: String, #[doc = "Bytes."] bytes: usize, #[doc = "Correlation id."] correlation_id: Option<String>,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Broadcast Completed."] BroadcastCompleted { #[doc = "Commitment."] commitment: String, #[doc = "Tx hash."] tx_hash: String, #[doc = "Latency ms."] latency_ms: u64,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Hop Started."] HopStarted { #[doc = "Action."] action: String, #[doc = "Correlation id."] correlation_id: String, #[doc = "Strategy."] strategy: &'static str,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Hop Completed."] HopCompleted { #[doc = "Action."] action: String, #[doc = "Correlation id."] correlation_id: String, #[doc = "Tx hash."] tx_hash: String,
        #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flush."] Flush { #[doc = "Emergency depth."] emergency_depth: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), EthError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), EthError>;
}

#[derive(Clone, Debug)]
#[doc = "Broadcast Receipt."] pub struct BroadcastReceipt {
    #[doc = "Tx hash."] pub tx_hash: TransactionHash,
    #[doc = "Chain."] pub chain: &'static str,
    #[doc = "Status."] pub status: &'static str,
    #[doc = "Latency ms."] pub latency_ms: u64,
    #[doc = "Provenance commitment."] pub provenance_commitment: String,
}
#[derive(Clone, Debug)]
#[doc = "Hop Receipt."] pub struct HopReceipt {
    #[doc = "Broadcast."] pub broadcast: BroadcastReceipt,
    #[doc = "Hop action."] pub hop_action: String,
    #[doc = "Strategy."] pub strategy: &'static str,
    #[doc = "Hop ms."] pub hop_ms: u64,
    #[doc = "Correlation id."] pub correlation_id: String,
}
#[derive(Clone, Debug)]
#[doc = "Fee Estimate."] pub struct FeeEstimate {
    #[doc = "Max fee per gas wei."] pub max_fee_per_gas_wei: u128,
    #[doc = "Max priority fee per gas wei."] pub max_priority_fee_per_gas_wei: u128,
    #[doc = "Base fee per gas wei."] pub base_fee_per_gas_wei: u128,
    #[doc = "Confidence."] pub confidence: &'static str,
    #[doc = "Strategy."] pub strategy: &'static str,
}
#[derive(Clone, Debug)]
#[doc = "Mev Strategy."] pub struct MevStrategy {
    #[doc = "Strategy."] pub strategy: &'static str,
    #[doc = "Tip native wei."] pub tip_native_wei: u128,
    #[doc = "Fragment threshold wei."] pub fragment_threshold_wei: u128,
    #[doc = "Pressure multiplier milli."] pub pressure_multiplier_milli: u32,
    #[doc = "Routing preference."] pub routing_preference: &'static str,
}
#[derive(Clone, Debug)]
#[doc = "Mempool Config."] pub struct MempoolConfig {
    #[doc = "Kind."] pub kind: &'static str,
    #[doc = "Websocket capable."] pub websocket_capable: bool,
    #[doc = "Block time ms."] pub block_time_ms: u64,
    #[doc = "Private routing."] pub private_routing: bool,
}
#[derive(Clone, Debug)]
#[doc = "Capabilities."] pub struct Capabilities {
    #[doc = "Evm."] pub evm: bool, #[doc = "Eip1559."] pub eip1559: bool, #[doc = "Flashbots."] pub flashbots: bool,
}
#[derive(Clone, Debug)]
#[doc = "Health."] pub struct Health { #[doc = "Ok."] pub ok: bool, #[doc = "Block number."] pub block_number: Option<u64>, #[doc = "Error."] pub error: Option<String> }
#[derive(Clone, Debug)]
#[doc = "Adapter Status."] pub struct AdapterStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Chain."] pub chain: &'static str,
    #[doc = "Healthy."] pub healthy: bool, #[doc = "Shutting down."] pub shutting_down: bool, #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64, #[doc = "Wall ms."] pub wall_ms: u64, #[doc = "Mono ms."] pub mono_ms: u64,
}

struct State {
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    emergency: VecDeque<JournalEvent>,
}

#[doc = "Eth Chain Adapter."] pub struct EthChainAdapter<S, A, H, P, J>
where S: RpcSelector, A: AddressCodec, H: CryptographicHasher,
      P: TransactionPolicy, J: Journal
{
    selector: Arc<S>, addresses: Arc<A>, hasher: Arc<H>, policy: Arc<P>, journal: Arc<J>,
    config: EthConfig, state: Mutex<State>, flush_cv: Condvar, started: Instant,
}

impl<S, A, H, P, J> EthChainAdapter<S, A, H, P, J>
where S: RpcSelector, A: AddressCodec, H: CryptographicHasher,
      P: TransactionPolicy, J: Journal
{
    #[doc = "New."] pub fn new(selector: Arc<S>, addresses: Arc<A>, hasher: Arc<H>, policy: Arc<P>,
        journal: Arc<J>, config: EthConfig) -> Result<Self, EthError>
    {
        Ok(Self { selector, addresses, hasher, policy, journal,
            config: config.validate()?, state: Mutex::new(State { healthy: true,
                shutting_down: false, flush_in_progress: false, flushed: false,
                emergency: VecDeque::new() }), flush_cv: Condvar::new(),
            started: Instant::now() })
    }

    #[doc = "Chain id."] pub fn chain_id(&self) -> &'static str { "ethereum" }
    #[doc = "Native symbol."] pub fn native_symbol(&self) -> &'static str { "ETH" }
    #[doc = "Native decimals."] pub fn native_decimals(&self) -> u8 { 18 }
    #[doc = "Capabilities."] pub fn capabilities(&self) -> Capabilities {
        Capabilities { evm: true, eip1559: true, flashbots: true }
    }
    #[doc = "Normalize address."] pub fn normalize_address(&self, value: Option<&str>)
        -> Result<Option<EthereumAddress>, EthError>
    {
        let Some(value) = value else { return Ok(None) };
        let value = value.trim();
        if value.is_empty() { return Ok(None); }
        self.addresses.normalize(value).map(Some)
    }

    #[doc = "Execute raw."] pub fn execute_raw(&self, transaction: RawTransaction,
        correlation_id: Option<&str>) -> Result<BroadcastReceipt, EthError>
    {
        self.ensure_running()?;
        self.policy.validate_raw_transaction(&transaction, self.config.rpc_timeout)?;
        let correlation_id = correlation_id.map(|value| validated_string(value,
            self.config.max_identifier_len)).transpose()?;
        let commitment = self.hasher.digest_hex(transaction.as_bytes())?;
        validate_digest(&commitment)?;
        self.journal_first(JournalEvent::BroadcastIntent { commitment: commitment.clone(),
            bytes: transaction.as_bytes().len(), correlation_id,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        let started = Instant::now();
        let rpc = self.selector.select_for_execution("ethereum")?;
        let tx_hash = rpc.send_raw_transaction(&transaction, self.config.rpc_timeout)
            .map_err(|error| { self.selector.mark_failure("ethereum", classify_failure(&error)); error })?;
        let verify = self.hasher.digest_hex(transaction.as_bytes())?;
        if verify != commitment {
            return Err(EthError::new(ErrorKind::PolicyViolation,
                "transaction provenance commitment changed before finalization", false));
        }
        let latency = millis(started.elapsed());
        self.journal_first(JournalEvent::BroadcastCompleted { commitment: commitment.clone(),
            tx_hash: tx_hash.as_str().to_owned(), latency_ms: latency,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        Ok(BroadcastReceipt { tx_hash, chain: "ethereum", status: "broadcast",
            latency_ms: latency, provenance_commitment: commitment })
    }

    #[doc = "Execute psbt order."] pub fn execute_psbt_order(&self, transaction: RawTransaction,
        correlation_id: Option<&str>) -> Result<BroadcastReceipt, EthError>
    { self.execute_raw(transaction, correlation_id) }
    #[doc = "Execute versioned transaction."] pub fn execute_versioned_transaction(&self, transaction: RawTransaction,
        correlation_id: Option<&str>) -> Result<BroadcastReceipt, EthError>
    { self.execute_raw(transaction, correlation_id) }
    #[doc = "Execute swap."] pub fn execute_swap(&self, transaction: RawTransaction,
        correlation_id: Option<&str>) -> Result<BroadcastReceipt, EthError>
    { self.execute_raw(transaction, correlation_id) }

    #[doc = "Execute hop."] pub fn execute_hop(&self, action: &str, transaction: RawTransaction,
        correlation_id: &str) -> Result<HopReceipt, EthError>
    {
        let action = validated_string(action, self.config.max_identifier_len)?;
        let correlation_id = validated_string(correlation_id, self.config.max_identifier_len)?;
        let started = Instant::now();
        self.journal_first(JournalEvent::HopStarted { action: action.clone(),
            correlation_id: correlation_id.clone(), strategy: "native_or_flashbots",
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        let broadcast = self.execute_raw(transaction, Some(&correlation_id))?;
        let hop_ms = millis(started.elapsed());
        self.journal_first(JournalEvent::HopCompleted { action: action.clone(),
            correlation_id: correlation_id.clone(), tx_hash: broadcast.tx_hash.as_str().to_owned(),
            latency_ms: hop_ms, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        Ok(HopReceipt { broadcast, hop_action: action, strategy: "native",
            hop_ms, correlation_id })
    }

    #[doc = "Health."] pub fn health(&self) -> Health {
        match self.selector.select_for_execution("ethereum")
            .and_then(|rpc| rpc.block_number(self.config.health_timeout))
        {
            Ok(block) => Health { ok: true, block_number: Some(block), error: None },
            Err(error) => Health { ok: false, block_number: None, error: Some(error.message) },
        }
    }

    #[doc = "Estimate fee."] pub fn estimate_fee(&self) -> FeeEstimate {
        match self.selector.select_for_execution("ethereum")
            .and_then(|rpc| rpc.fee_data(self.config.health_timeout))
        {
            Ok(data) if data.base_fee_per_gas_wei > 0 => {
                let priority = data.priority_fee_per_gas_wei
                    .max(self.config.fallback_priority_fee_wei)
                    .min(self.config.max_fee_per_gas_wei);
                let max_fee = data.base_fee_per_gas_wei.checked_mul(2)
                    .and_then(|value| value.checked_add(priority))
                    .unwrap_or(self.config.max_fee_per_gas_wei)
                    .min(self.config.max_fee_per_gas_wei);
                FeeEstimate { max_fee_per_gas_wei: max_fee,
                    max_priority_fee_per_gas_wei: priority.min(max_fee),
                    base_fee_per_gas_wei: data.base_fee_per_gas_wei,
                    confidence: "rpc", strategy: "eip1559" }
            }
            _ => {
                let max_fee = self.config.fallback_base_fee_wei.saturating_mul(2)
                    .saturating_add(self.config.fallback_priority_fee_wei)
                    .min(self.config.max_fee_per_gas_wei);
                FeeEstimate { max_fee_per_gas_wei: max_fee,
                    max_priority_fee_per_gas_wei: self.config.fallback_priority_fee_wei.min(max_fee),
                    base_fee_per_gas_wei: self.config.fallback_base_fee_wei,
                    confidence: "fallback", strategy: "static-eip1559" }
            }
        }
    }

    #[doc = "Price fallback microusd."] pub fn price_fallback_microusd(&self) -> u128 { self.config.price_fallback_microusd }
    #[doc = "Mev strategy."] pub fn mev_strategy(&self) -> MevStrategy {
        MevStrategy { strategy: "flashbots", tip_native_wei: 0,
            fragment_threshold_wei: 5 * WEI_PER_ETH,
            pressure_multiplier_milli: 1_000, routing_preference: "private" }
    }
    #[doc = "Mempool config."] pub fn mempool_config(&self) -> MempoolConfig {
        MempoolConfig { kind: "evm", websocket_capable: true,
            block_time_ms: 12_000, private_routing: true }
    }
    #[doc = "Status."] pub fn status(&self) -> AdapterStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        AdapterStatus { component: "EthChainAdapter", version: VERSION, chain: "ethereum",
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), EthError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.flushed { return Ok(()); }
        while state.flush_in_progress { state = self.flush_cv.wait(state).map_err(poison)?; }
        state.shutting_down = true; state.flush_in_progress = true;
        let batch: Vec<_> = state.emergency.iter().cloned().collect();
        drop(state);
        let result = if batch.is_empty() { Ok(()) } else {
            self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)
        }.and_then(|_| self.journal.log(&JournalEvent::Flush { emergency_depth: batch.len(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) }, self.config.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.emergency.clear(); state.flushed = true; }
        else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), EthError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(EthError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), EthError> {
        let state = self.state.lock().map_err(poison)?;
        if state.shutting_down {
            Err(EthError::new(ErrorKind::ShuttingDown, "adapter is shut down", false))
        } else { Ok(()) }
    }
}

fn classify_failure(error: &EthError) -> EndpointFailure {
    match error.kind {
        ErrorKind::Timeout => EndpointFailure::Timeout,
        ErrorKind::InvalidResponse => EndpointFailure::InvalidResponse,
        ErrorKind::Rpc => EndpointFailure::Rpc,
        _ => EndpointFailure::Transport,
    }
}
fn validate_digest(value: &str) -> Result<(), EthError> {
    let value = value.strip_prefix("0x").unwrap_or(value);
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Err(EthError::new(ErrorKind::InvalidResponse,
            "cryptographic hasher returned an invalid 32-byte digest", false))
    } else { Ok(()) }
}
fn validate_identifier(value: &str, max: usize) -> Result<(), EthError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(EthError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(()) }
}
fn validated_string(value: &str, max: usize) -> Result<String, EthError> {
    validate_identifier(value, max)?;
    Ok(value.trim().to_owned())
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> EthError {
    EthError::new(ErrorKind::Poisoned, "Ethereum chain adapter lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
