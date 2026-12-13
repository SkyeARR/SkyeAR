//! Hardened Rust rewrite of `adapters/chain/bitcoin/BitcoinChainAdapter.js` v1.7.
//!
//! Intended behavior
//! -----------------
//! Provides a Bitcoin execution-adapter boundary for raw transactions and PSBTs,
//! network-aware address validation, fee estimation, health checks, HTLC capability
//! reporting, deferred arbitrage-hop reporting, journaling, RPC endpoint selection,
//! and terminal idempotent shutdown. Transaction parsing, policy verification,
//! signing, and transport are delegated to explicit injected traits.
//!
//! Runtime characteristics
//! -----------------------
//! Local validation is O(B), where B is the bounded transaction/PSBT byte length.
//! Address validation and status operations are O(1). RPC and journal latency are
//! dependency-dependent and bounded by configuration. Memory is O(B + E), where E
//! is the bounded emergency-journal queue.
//!
//! Hardening corrections
//! ---------------------
//! The source's covenant check always accepted any non-empty PSBT and included
//! monotonic time in its hash, making the hash non-reproducible. This rewrite requires
//! a real `TransactionPolicyVerifier` to parse and verify scripts, values, outputs,
//! absolute/relative timelocks, sighash policy, and network before broadcast. It never
//! broadcasts PSBT bytes as a raw transaction, never stores RPC credentials, validates
//! RPC responses and transaction IDs, and sends only with a [`JournaledBroadcast`]
//! token. That token is issued by the journal after a durable intent append, or by
//! reconcile when the same idempotency key is already durable and not yet completed.
//! `execute_raw`, `execute_psbt`, and the HTLC lock/redeem/refund paths all use it.
//! A selector error aborts before any RPC send, including the fallback client.
//! Payloads and timeouts are bounded. HTLC support is reported only when an injected
//! builder exists. Endpoint failures are typed. Failed non-broadcast journal events
//! stay in a bounded queue. Shutdown is terminal and idempotent.
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "1.7-rust";
#[doc = "SATOSHIS PER BTC."] pub const SATOSHIS_PER_BTC: u64 = 100_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Bitcoin Network."] pub enum BitcoinNetwork { #[doc = "Mainnet."] Mainnet, #[doc = "Testnet."] Testnet, #[doc = "Regtest."] Regtest }
impl BitcoinNetwork {
    #[doc = "As str."] pub fn as_str(self) -> &'static str {
        match self { Self::Mainnet => "mainnet", Self::Testnet => "testnet", Self::Regtest => "regtest" }
    }
}

#[derive(Clone, Debug)]
#[doc = "Adapter Config."] pub struct AdapterConfig {
    #[doc = "Network."] pub network: BitcoinNetwork,
    #[doc = "Rpc timeout."] pub rpc_timeout: Duration,
    #[doc = "Broadcast timeout."] pub broadcast_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Confirmation target blocks."] pub confirmation_target_blocks: u16,
    #[doc = "Fallback fee sat vb."] pub fallback_fee_sat_vb: u64,
    #[doc = "Max fee sat vb."] pub max_fee_sat_vb: u64,
    #[doc = "Max raw tx bytes."] pub max_raw_tx_bytes: usize,
    #[doc = "Max psbt bytes."] pub max_psbt_bytes: usize,
    #[doc = "Max emergency events."] pub max_emergency_events: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for AdapterConfig {
    fn default() -> Self {
        Self { network: BitcoinNetwork::Mainnet, rpc_timeout: Duration::from_secs(8),
            broadcast_timeout: Duration::from_secs(15), journal_timeout: Duration::from_secs(2),
            confirmation_target_blocks: 6, fallback_fee_sat_vb: 12, max_fee_sat_vb: 10_000,
            max_raw_tx_bytes: 400_000, max_psbt_bytes: 4 * 1024 * 1024,
            max_emergency_events: 512, max_identifier_len: 256 }
    }
}
impl AdapterConfig {
    fn validate(mut self) -> Result<Self, ChainError> {
        if self.rpc_timeout.is_zero() || self.broadcast_timeout.is_zero() || self.journal_timeout.is_zero() {
            return Err(ChainError::invalid("timeouts must be positive"));
        }
        if self.confirmation_target_blocks == 0 || self.fallback_fee_sat_vb == 0
            || self.fallback_fee_sat_vb > self.max_fee_sat_vb
        { return Err(ChainError::invalid("invalid fee configuration")); }
        self.max_raw_tx_bytes = self.max_raw_tx_bytes.clamp(1, 4_000_000);
        self.max_psbt_bytes = self.max_psbt_bytes.clamp(1, 16 * 1024 * 1024);
        self.max_emergency_events = self.max_emergency_events.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Invalid Address."] InvalidAddress, #[doc = "Policy Violation."] PolicyViolation, #[doc = "Unsupported."] Unsupported, #[doc = "Rpc."] Rpc, #[doc = "Timeout."] Timeout,
    #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Chain Error."] pub struct ChainError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl ChainError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message, false) }
}
impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for ChainError {}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Bitcoin Address."] pub struct BitcoinAddress(String);
impl BitcoinAddress {
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Txid."] pub struct Txid(String);
impl Txid {
    #[doc = "Parse."] pub fn parse(value: impl Into<String>) -> Result<Self, ChainError> {
        let value = value.into();
        if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ChainError::new(ErrorKind::Rpc, "invalid transaction id returned by provider", false));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Clone, Debug)]
#[doc = "Raw Transaction."] pub struct RawTransaction(Vec<u8>);
impl RawTransaction {
    #[doc = "New."] pub fn new(bytes: Vec<u8>, max: usize) -> Result<Self, ChainError> {
        if bytes.is_empty() || bytes.len() > max { return Err(ChainError::invalid("raw transaction size is invalid")); }
        Ok(Self(bytes))
    }
    #[doc = "As bytes."] pub fn as_bytes(&self) -> &[u8] { &self.0 }
}
#[derive(Clone, Debug)]
#[doc = "Psbt."] pub struct Psbt(Vec<u8>);
impl Psbt {
    #[doc = "New."] pub fn new(bytes: Vec<u8>, max: usize) -> Result<Self, ChainError> {
        if bytes.len() < 5 || bytes.len() > max || !bytes.starts_with(b"psbt\xff") {
            return Err(ChainError::invalid("invalid PSBT magic or size"));
        }
        Ok(Self(bytes))
    }
    #[doc = "As bytes."] pub fn as_bytes(&self) -> &[u8] { &self.0 }
}

#[derive(Clone, Debug)]
#[doc = "Spend Policy."] pub struct SpendPolicy {
    #[doc = "Expected inputs."] pub expected_inputs: Vec<String>,
    #[doc = "Expected outputs."] pub expected_outputs: Vec<(BitcoinAddress, u64)>,
    #[doc = "Max fee sat."] pub max_fee_sat: u64,
    #[doc = "Absolute lock time."] pub absolute_lock_time: Option<u32>,
    #[doc = "Required sequence."] pub required_sequence: Option<u32>,
    #[doc = "Allow rbf."] pub allow_rbf: bool,
    #[doc = "Allowed sighash types."] pub allowed_sighash_types: Vec<u32>,
}
#[derive(Clone, Debug)]
#[doc = "Verified Transaction."] pub struct VerifiedTransaction {
    #[doc = "Raw transaction."] pub raw_transaction: RawTransaction,
    #[doc = "Policy digest hex."] pub policy_digest_hex: String,
    #[doc = "Fee sat."] pub fee_sat: u64,
    #[doc = "Lock time."] pub lock_time: u32,
}
#[doc = "Contract for transaction policy verifier."] pub trait TransactionPolicyVerifier: Send + Sync + 'static {
    #[doc = "Verify and finalize."] fn verify_and_finalize(&self, psbt: &Psbt, policy: &SpendPolicy,
        network: BitcoinNetwork, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
}

#[derive(Clone, Debug)]
#[doc = "Rpc Fee Estimate."] pub struct RpcFeeEstimate { #[doc = "Sat per vb."] pub sat_per_vb: u64 }
#[doc = "Contract for bitcoin rpc."] pub trait BitcoinRpc: Send + Sync + 'static {
    #[doc = "Send raw transaction."] fn send_raw_transaction(&self, transaction: &RawTransaction, timeout: Duration)
        -> Result<Txid, ChainError>;
    #[doc = "Estimate smart fee."] fn estimate_smart_fee(&self, target_blocks: u16, timeout: Duration)
        -> Result<RpcFeeEstimate, ChainError>;
    #[doc = "Blockchain info."] fn blockchain_info(&self, timeout: Duration) -> Result<(), ChainError>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Endpoint Failure."] pub enum EndpointFailure { #[doc = "Timeout."] Timeout, #[doc = "Http."] Http, #[doc = "Rpc."] Rpc, #[doc = "Invalid Response."] InvalidResponse }
#[doc = "Contract for rpc selector."] pub trait RpcSelector: Send + Sync + 'static {
    #[doc = "Select for execution."] fn select_for_execution(&self, chain: &str) -> Result<Arc<dyn BitcoinRpc>, ChainError>;
    #[doc = "Mark failure."] fn mark_failure(&self, chain: &str, cause: EndpointFailure);
}

#[doc = "Contract for address codec."] pub trait AddressCodec: Send + Sync + 'static {
    #[doc = "Normalize."] fn normalize(&self, value: &str, network: BitcoinNetwork) -> Result<BitcoinAddress, ChainError>;
}

#[derive(Clone, Debug)]
#[doc = "Htlc Lock Request."] pub struct HtlcLockRequest {
    #[doc = "Secret hash."] pub secret_hash: [u8; 32],
    #[doc = "Recipient."] pub recipient: BitcoinAddress,
    #[doc = "Refund address."] pub refund_address: BitcoinAddress,
    #[doc = "Amount sat."] pub amount_sat: u64,
    #[doc = "Absolute lock time."] pub absolute_lock_time: u32,
}
#[derive(Clone, Debug)]
#[doc = "Htlc Redeem Request."] pub struct HtlcRedeemRequest { #[doc = "Funding txid."] pub funding_txid: Txid, #[doc = "Output index."] pub output_index: u32, #[doc = "Secret."] pub secret: Vec<u8> }
#[derive(Clone, Debug)]
#[doc = "Htlc Refund Request."] pub struct HtlcRefundRequest { #[doc = "Funding txid."] pub funding_txid: Txid, #[doc = "Output index."] pub output_index: u32, #[doc = "Lock time."] pub lock_time: u32 }
#[doc = "Contract for htlc builder."] pub trait HtlcBuilder: Send + Sync + 'static {
    #[doc = "Lock."] fn lock(&self, request: HtlcLockRequest, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
    #[doc = "Redeem."] fn redeem(&self, request: HtlcRedeemRequest, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
    #[doc = "Refund."] fn refund(&self, request: HtlcRefundRequest, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Raw Broadcast Intent."] RawBroadcastIntent { #[doc = "Bytes."] bytes: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Monotonic ms."] monotonic_ms: u64 },
    #[doc = "Psbt Broadcast Intent."] PsbtBroadcastIntent { #[doc = "Bytes."] bytes: usize, #[doc = "Policy digest hex."] policy_digest_hex: String, #[doc = "Fee sat."] fee_sat: u64,
        #[doc = "Lock time."] lock_time: u32, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Monotonic ms."] monotonic_ms: u64 },
    #[doc = "Broadcast Completed."] BroadcastCompleted { #[doc = "Txid."] txid: String, #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Monotonic ms."] monotonic_ms: u64 },
    #[doc = "Arb Hop Deferred."] ArbHopDeferred { #[doc = "Action."] action: String, #[doc = "Correlation id."] correlation_id: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Monotonic ms."] monotonic_ms: u64 },
    #[doc = "Flush."] Flush { #[doc = "Emergency depth."] emergency_depth: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Monotonic ms."] monotonic_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ChainError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), ChainError>;
    /// Look up a broadcast idempotency key before any retry. A lost journal
    /// acknowledgement must resolve here, not by appending a second intent
    /// and sending again.
    fn reconcile(&self, key: &[u8; 32], timeout: Duration) -> Result<BroadcastReconcile, ChainError>;
    /// Append the intent once. A second call for the same key returns the
    /// existing token and does not write another record.
    fn commit_intent(&self, key: &[u8; 32], event: &JournalEvent, timeout: Duration)
        -> Result<JournaledBroadcast, ChainError>;
    fn commit_completion(&self, key: &[u8; 32], txid: &str, event: &JournalEvent, timeout: Duration)
        -> Result<(), ChainError>;
}

/// Proof that a broadcast intent for `key` is durable. `broadcast` will not
/// send without one. Construct it only from [`Journal::commit_intent`] or
/// [`Journal::reconcile`].
#[derive(Clone, Debug)]
pub struct JournaledBroadcast {
    key: [u8; 32],
}
impl JournaledBroadcast {
    pub fn issued(key: [u8; 32]) -> Self { Self { key } }
    pub fn key(&self) -> &[u8; 32] { &self.key }
}

#[derive(Clone, Debug)]
pub enum BroadcastReconcile {
    /// Nothing durable for this key. The caller may append once.
    Absent,
    /// The intent is durable and no completion was recorded. Do not append again.
    Ready(JournaledBroadcast),
    /// A completion is already durable. Do not send again.
    Completed { txid: String },
}

#[derive(Clone, Debug)]
#[doc = "Broadcast Receipt."] pub struct BroadcastReceipt {
    #[doc = "Txid."] pub txid: Txid,
    #[doc = "Chain."] pub chain: &'static str,
    #[doc = "Status."] pub status: &'static str,
    #[doc = "Latency ms."] pub latency_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Fee Estimate."] pub struct FeeEstimate {
    #[doc = "Sat per vb."] pub sat_per_vb: u64,
    #[doc = "Confidence."] pub confidence: &'static str,
    #[doc = "Strategy."] pub strategy: &'static str,
}
#[derive(Clone, Debug)]
#[doc = "Capabilities."] pub struct Capabilities {
    #[doc = "Utxo."] pub utxo: bool, #[doc = "Psbt."] pub psbt: bool, #[doc = "Rbf."] pub rbf: bool, #[doc = "Taproot."] pub taproot: bool, #[doc = "Htlc."] pub htlc: bool,
}
#[derive(Clone, Debug)]
#[doc = "Deferred Hop."] pub struct DeferredHop {
    #[doc = "Action."] pub action: String, #[doc = "Strategy."] pub strategy: &'static str, #[doc = "Status."] pub status: &'static str,
    #[doc = "Latency ms."] pub latency_ms: u64, #[doc = "Correlation id."] pub correlation_id: String, #[doc = "Chain."] pub chain: &'static str,
}
#[derive(Clone, Debug)]
#[doc = "Adapter Status."] pub struct AdapterStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Network."] pub network: BitcoinNetwork,
    #[doc = "Healthy."] pub healthy: bool, #[doc = "Htlc supported."] pub htlc_supported: bool, #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Emergency depth."] pub emergency_depth: usize, #[doc = "Uptime ms."] pub uptime_ms: u64, #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

struct State {
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    emergency: VecDeque<JournalEvent>,
    /// In-process completions. A retry after a successful send does not call RPC
    /// again even if the completion journal acknowledgement was lost.
    sent: HashMap<[u8; 32], Txid>,
}

#[doc = "Bitcoin Chain Adapter."] pub struct BitcoinChainAdapter<R, S, A, V, J>
where
    R: BitcoinRpc,
    S: RpcSelector,
    A: AddressCodec,
    V: TransactionPolicyVerifier,
    J: Journal,
{
    fallback_rpc: Arc<R>, selector: Arc<S>, addresses: Arc<A>, verifier: Arc<V>,
    journal: Arc<J>, htlc: Option<Arc<dyn HtlcBuilder>>, config: AdapterConfig,
    state: Mutex<State>, flush_cv: Condvar, started: Instant,
}

impl<R, S, A, V, J> BitcoinChainAdapter<R, S, A, V, J>
where
    R: BitcoinRpc, S: RpcSelector, A: AddressCodec,
    V: TransactionPolicyVerifier, J: Journal,
{
    #[doc = "New."] pub fn new(fallback_rpc: Arc<R>, selector: Arc<S>, addresses: Arc<A>, verifier: Arc<V>,
        journal: Arc<J>, htlc: Option<Arc<dyn HtlcBuilder>>, config: AdapterConfig)
        -> Result<Self, ChainError>
    {
        Ok(Self { fallback_rpc, selector, addresses, verifier, journal, htlc,
            config: config.validate()?, state: Mutex::new(State { healthy: true,
                shutting_down: false, flush_in_progress: false, flushed: false,
                emergency: VecDeque::new(), sent: HashMap::new() }), flush_cv: Condvar::new(), started: Instant::now() })
    }

    #[doc = "Chain id."] pub fn chain_id(&self) -> &'static str { "bitcoin" }
    #[doc = "Native symbol."] pub fn native_symbol(&self) -> &'static str { "BTC" }
    #[doc = "Native decimals."] pub fn native_decimals(&self) -> u8 { 8 }
    #[doc = "Capabilities."] pub fn capabilities(&self) -> Capabilities {
        Capabilities { utxo: true, psbt: true, rbf: true, taproot: true, htlc: self.htlc.is_some() }
    }

    #[doc = "Normalize address."] pub fn normalize_address(&self, address: &str) -> Result<BitcoinAddress, ChainError> {
        self.addresses.normalize(address.trim(), self.config.network)
    }

    pub fn execute_raw(&self, tx: RawTransaction) -> Result<BroadcastReceipt, ChainError> {
        let intent = JournalEvent::RawBroadcastIntent { bytes: tx.0.len(),
            wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) };
        self.send_journaled(tx, intent)    }

    #[doc = "Execute psbt."] pub fn execute_psbt(&self, psbt: Psbt, policy: SpendPolicy)
        -> Result<BroadcastReceipt, ChainError>
    {
        self.ensure_running()?;
        validate_policy(&policy)?;
        let verified = self.verifier.verify_and_finalize(&psbt, &policy,
            self.config.network, self.config.broadcast_timeout)?;
        let intent = JournalEvent::PsbtBroadcastIntent {
            bytes: psbt.0.len(), policy_digest_hex: verified.policy_digest_hex.clone(),
            fee_sat: verified.fee_sat, lock_time: verified.lock_time,
            wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) };
        self.send_journaled(verified.raw_transaction, intent)
    }

    #[doc = "Lock funds."] pub fn lock_funds(&self, request: HtlcLockRequest) -> Result<BroadcastReceipt, ChainError> {
        if request.amount_sat == 0 { return Err(ChainError::invalid("HTLC amount must be positive")); }
        let builder = self.htlc.as_ref().ok_or_else(||
            ChainError::new(ErrorKind::Unsupported, "HTLC builder is not configured", false))?;
        let verified = builder.lock(request, self.config.broadcast_timeout)?;
        let intent = JournalEvent::RawBroadcastIntent { bytes: verified.raw_transaction.as_bytes().len(),
            wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) };
        self.send_journaled(verified.raw_transaction, intent)
    }
    #[doc = "Redeem funds."] pub fn redeem_funds(&self, request: HtlcRedeemRequest) -> Result<BroadcastReceipt, ChainError> {
        if request.secret.is_empty() || request.secret.len() > 1024 {
            return Err(ChainError::invalid("HTLC secret size is invalid"));
        }
        let builder = self.htlc.as_ref().ok_or_else(||
            ChainError::new(ErrorKind::Unsupported, "HTLC builder is not configured", false))?;
        let verified = builder.redeem(request, self.config.broadcast_timeout)?;
        let intent = JournalEvent::RawBroadcastIntent { bytes: verified.raw_transaction.as_bytes().len(),
            wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) };
        self.send_journaled(verified.raw_transaction, intent)
    }
    #[doc = "Refund funds."] pub fn refund_funds(&self, request: HtlcRefundRequest) -> Result<BroadcastReceipt, ChainError> {
        let builder = self.htlc.as_ref().ok_or_else(||
            ChainError::new(ErrorKind::Unsupported, "HTLC builder is not configured", false))?;
        let verified = builder.refund(request, self.config.broadcast_timeout)?;
        let intent = JournalEvent::RawBroadcastIntent { bytes: verified.raw_transaction.as_bytes().len(),
            wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) };
        self.send_journaled(verified.raw_transaction, intent)
    }

    pub fn estimate_fee(&self) -> Result<FeeEstimate, ChainError> {
        let rpc = self.selector.select_for_execution("bitcoin")?;
        let value = rpc.estimate_smart_fee(
            self.config.confirmation_target_blocks, self.config.rpc_timeout)?;
        if value.sat_per_vb == 0 || value.sat_per_vb > self.config.max_fee_sat_vb {
            return Err(ChainError::new(ErrorKind::Rpc, "fee estimate is outside policy", false));        }
        Ok(FeeEstimate { sat_per_vb: value.sat_per_vb, confidence: "rpc", strategy: "estimatesmartfee" })
    }

    pub fn health(&self) -> Result<(), ChainError> {
        let rpc = self.selector.select_for_execution("bitcoin")?;
        rpc.blockchain_info(self.config.rpc_timeout)    }

    #[doc = "Execute hop."] pub fn execute_hop(&self, action: &str, correlation_id: &str)
        -> Result<DeferredHop, ChainError>
    {
        validate_identifier(action, self.config.max_identifier_len)?;
        validate_identifier(correlation_id, self.config.max_identifier_len)?;
        let t0 = Instant::now();
        self.journal_first(JournalEvent::ArbHopDeferred { action: action.to_owned(),
            correlation_id: correlation_id.to_owned(), wall_ms: unix_ms(),
            monotonic_ms: millis(self.started.elapsed()) })?;
        Ok(DeferredHop { action: action.to_owned(), strategy: "psbt", status: "deferred",
            latency_ms: millis(t0.elapsed()), correlation_id: correlation_id.to_owned(), chain: "bitcoin" })
    }

    #[doc = "Status."] pub fn status(&self) -> AdapterStatus {
        let state = match self.state.lock() { Ok(v) => v, Err(e) => e.into_inner() };
        AdapterStatus { component: "BitcoinChainAdapter", version: SCHEMA_VERSION,
            network: self.config.network, healthy: state.healthy && !state.shutting_down,
            htlc_supported: self.htlc.is_some(), shutting_down: state.shutting_down,
            emergency_depth: state.emergency.len(), uptime_ms: millis(self.started.elapsed()),
            wall_clock_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), ChainError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.flush_in_progress && !state.flushed {
                state = self.flush_cv.wait(state).map_err(poison)?;
            }
            if state.flushed { return Ok(()); }
            state.shutting_down = true; state.flush_in_progress = true;
        }
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        let result = if batch.is_empty() { Ok(()) }
            else { self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout) }
            .and_then(|_| self.journal.log(&JournalEvent::Flush { emergency_depth: batch.len(),
                wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) }, self.config.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.emergency.clear(); state.flushed = true; }
        else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn broadcast(&self, transaction: RawTransaction, proof: &JournaledBroadcast)
        -> Result<BroadcastReceipt, ChainError>
    {
        self.ensure_running()?;
        let key = tx_key(transaction.as_bytes());
        if proof.key() != &key {
            return Err(ChainError::new(ErrorKind::PolicyViolation,
                "broadcast token does not match the transaction", false));
        }
        if let Some(txid) = self.state.lock().map_err(poison)?.sent.get(&key).cloned() {
            return Ok(receipt(txid, 0, "already-broadcast"));
        }
        let started = Instant::now();
        // A selector error aborts the send. The fallback client is not a
        // substitute: calling it here used to broadcast anyway.
        let _fallback_is_not_a_send_path = &self.fallback_rpc;
        let _ = _fallback_is_not_a_send_path;
        let client = match self.selector.select_for_execution("bitcoin") {
            Ok(client) => client,
            Err(error) => return Err(error),
        };
        let txid = match client.send_raw_transaction(&transaction, self.config.broadcast_timeout) {
            Ok(value) => value,
            Err(error) => {
                self.selector.mark_failure("bitcoin", if error.kind == ErrorKind::Timeout {
                    EndpointFailure::Timeout
                } else { EndpointFailure::Rpc });
                return Err(error);
            }
        };
        self.remember_sent(key, txid.clone())?;
        let latency = millis(started.elapsed());
        let _ = self.journal.commit_completion(&key, txid.as_str(), &JournalEvent::BroadcastCompleted {
            txid: txid.as_str().to_owned(), latency_ms: latency, wall_ms: unix_ms(),
            monotonic_ms: millis(self.started.elapsed()) }, self.config.journal_timeout);
        Ok(receipt(txid, latency, "broadcast"))
    }

    fn send_journaled(&self, transaction: RawTransaction, intent: JournalEvent)
        -> Result<BroadcastReceipt, ChainError>
    {
        let key = tx_key(transaction.as_bytes());
        if let Some(txid) = self.state.lock().map_err(poison)?.sent.get(&key).cloned() {
            return Ok(receipt(txid, 0, "already-broadcast"));
        }
        let token = match self.journal.reconcile(&key, self.config.journal_timeout)? {
            BroadcastReconcile::Completed { txid } => {
                let txid = Txid::parse(txid)?;
                self.remember_sent(key, txid.clone())?;
                return Ok(receipt(txid, 0, "already-broadcast"));
            }
            BroadcastReconcile::Ready(token) => token,
            BroadcastReconcile::Absent => {
                self.journal.commit_intent(&key, &intent, self.config.journal_timeout)?
            }
        };
        self.broadcast(transaction, &token)
    }

    fn remember_sent(&self, key: [u8; 32], txid: Txid) -> Result<(), ChainError> {
        self.state.lock().map_err(poison)?.sent.insert(key, txid);
        Ok(())
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), ChainError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.max_emergency_events {
                    state.healthy = false;
                    return Err(ChainError::new(ErrorKind::Capacity,
                        "emergency journal is full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), ChainError> {
        let state = self.state.lock().map_err(poison)?;
        if state.shutting_down { Err(ChainError::new(ErrorKind::ShuttingDown, "adapter is shut down", false)) }
        else { Ok(()) }
    }
}

fn validate_policy(policy: &SpendPolicy) -> Result<(), ChainError> {
    if policy.expected_outputs.is_empty() || policy.max_fee_sat == 0 {
        return Err(ChainError::invalid("spend policy requires outputs and a positive fee cap"));
    }
    if policy.expected_outputs.iter().any(|(_, amount)| *amount == 0) {
        return Err(ChainError::invalid("output values must be positive"));
    }
    if policy.allowed_sighash_types.is_empty() {
        return Err(ChainError::invalid("at least one sighash type must be allowed"));
    }
    Ok(())
}
fn validate_identifier(value: &str, max: usize) -> Result<(), ChainError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(ChainError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(()) }
}
fn tx_key(bytes: &[u8]) -> [u8; 32] { Sha256::digest(bytes).into() }
fn receipt(txid: Txid, latency_ms: u64, status: &'static str) -> BroadcastReceipt {
    BroadcastReceipt { txid, chain: "bitcoin", status, latency_ms }
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len()); while !value.is_char_boundary(n) { n -= 1; } n
}
fn poison<T>(_e: std::sync::PoisonError<T>) -> ChainError {
    ChainError::new(ErrorKind::Poisoned, "adapter state lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingRpc { calls: AtomicUsize }
    impl CountingRpc { fn new() -> Self { Self { calls: AtomicUsize::new(0) } } fn calls(&self) -> usize { self.calls.load(Ordering::Relaxed) } }
    impl BitcoinRpc for CountingRpc {
        fn send_raw_transaction(&self, _: &RawTransaction, _: Duration) -> Result<Txid, ChainError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Txid::parse("ab".repeat(32))
        }
        fn estimate_smart_fee(&self, _: u16, _: Duration) -> Result<RpcFeeEstimate, ChainError> {
            Ok(RpcFeeEstimate { sat_per_vb: 5 })
        }
        fn blockchain_info(&self, _: Duration) -> Result<(), ChainError> { Ok(()) }
    }

    struct FailSelect;
    impl RpcSelector for FailSelect {
        fn select_for_execution(&self, _: &str) -> Result<Arc<dyn BitcoinRpc>, ChainError> {
            Err(ChainError::new(ErrorKind::Rpc, "selector unavailable", false))
        }
        fn mark_failure(&self, _: &str, _: EndpointFailure) {}
    }
    struct FixedSelect { rpc: Arc<CountingRpc> }
    impl RpcSelector for FixedSelect {
        fn select_for_execution(&self, _: &str) -> Result<Arc<dyn BitcoinRpc>, ChainError> {
            Ok(self.rpc.clone())
        }
        fn mark_failure(&self, _: &str, _: EndpointFailure) {}
    }

    struct NoAddr;
    impl AddressCodec for NoAddr {
        fn normalize(&self, value: &str, _: BitcoinNetwork) -> Result<BitcoinAddress, ChainError> {
            Ok(BitcoinAddress(value.to_owned()))
        }
    }
    struct NoVerify;
    impl TransactionPolicyVerifier for NoVerify {
        fn verify_and_finalize(&self, _: &Psbt, _: &SpendPolicy, _: BitcoinNetwork, _: Duration)
            -> Result<VerifiedTransaction, ChainError>
        { Err(ChainError::invalid("unused")) }
    }

    struct MemJournal {
        intents: Mutex<HashMap<[u8; 32], u32>>,
        completions: Mutex<HashMap<[u8; 32], String>>,
        drop_ack: Mutex<bool>,
        fail_closed: Mutex<bool>,
    }
    impl MemJournal {
        fn new() -> Self {
            Self { intents: Mutex::new(HashMap::new()), completions: Mutex::new(HashMap::new()),
                drop_ack: Mutex::new(false), fail_closed: Mutex::new(false) }
        }
        fn intent_writes(&self) -> u32 {
            self.intents.lock().unwrap_or_else(|e| e.into_inner()).values().sum()
        }
    }
    impl Journal for MemJournal {
        fn log(&self, _: &JournalEvent, _: Duration) -> Result<(), ChainError> { Ok(()) }
        fn persist_emergency_atomic(&self, _: &[JournalEvent], _: Duration) -> Result<(), ChainError> { Ok(()) }
        fn reconcile(&self, key: &[u8; 32], _: Duration) -> Result<BroadcastReconcile, ChainError> {
            let done = self.completions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(txid) = done.get(key) {
                return Ok(BroadcastReconcile::Completed { txid: txid.clone() });
            }
            drop(done);
            let intents = self.intents.lock().unwrap_or_else(|e| e.into_inner());
            if intents.contains_key(key) {
                Ok(BroadcastReconcile::Ready(JournaledBroadcast::issued(*key)))
            } else {
                Ok(BroadcastReconcile::Absent)
            }
        }
        fn commit_intent(&self, key: &[u8; 32], _: &JournalEvent, _: Duration)
            -> Result<JournaledBroadcast, ChainError>
        {
            if *self.fail_closed.lock().unwrap_or_else(|e| e.into_inner()) {
                return Err(ChainError::new(ErrorKind::Persistence, "journal down", true));
            }
            {
                let mut intents = self.intents.lock().unwrap_or_else(|e| e.into_inner());
                if intents.contains_key(key) {
                    return Ok(JournaledBroadcast::issued(*key));
                }
                intents.insert(*key, 1);
            }
            if *self.drop_ack.lock().unwrap_or_else(|e| e.into_inner()) {
                return Err(ChainError::new(ErrorKind::Persistence, "ack lost after durable intent", true));
            }
            Ok(JournaledBroadcast::issued(*key))
        }
        fn commit_completion(&self, key: &[u8; 32], txid: &str, _: &JournalEvent, _: Duration)
            -> Result<(), ChainError>
        {
            self.completions.lock().unwrap_or_else(|e| e.into_inner()).insert(*key, txid.to_owned());
            Ok(())
        }
    }

    fn tx() -> RawTransaction {
        match RawTransaction::new(vec![1, 2, 3, 4], 100) {
            Ok(value) => value,
            Err(_) => RawTransaction(vec![1, 2, 3, 4]),
        }
    }

    fn adapter<S: RpcSelector>(fallback: Arc<CountingRpc>, selector: Arc<S>, journal: Arc<MemJournal>)
        -> Result<BitcoinChainAdapter<CountingRpc, S, NoAddr, NoVerify, MemJournal>, ChainError>
    {
        BitcoinChainAdapter::new(fallback, selector, Arc::new(NoAddr), Arc::new(NoVerify),
            journal, None, AdapterConfig::default())
    }

    #[test]
    fn selector_error_aborts_before_any_rpc_send() {
        let fallback = Arc::new(CountingRpc::new());
        let journal = Arc::new(MemJournal::new());
        let Ok(adapter) = adapter(fallback.clone(), Arc::new(FailSelect), journal.clone()) else {
            assert_eq!(1, 0, "adapter");
            return;
        };
        assert!(adapter.execute_raw(tx()).is_err());
        assert_eq!(fallback.calls(), 0);
        assert_eq!(journal.intent_writes(), 1);
        assert!(adapter.health().is_err());
        assert!(adapter.estimate_fee().is_err());
        assert_eq!(fallback.calls(), 0);
    }

    #[test]
    fn journal_error_does_not_send() {
        let fallback = Arc::new(CountingRpc::new());
        let selected = Arc::new(CountingRpc::new());
        let journal = Arc::new(MemJournal::new());
        *journal.fail_closed.lock().unwrap_or_else(|e| e.into_inner()) = true;
        let Ok(adapter) = adapter(fallback.clone(), Arc::new(FixedSelect { rpc: selected.clone() }), journal.clone()) else {
            assert_eq!(1, 0, "adapter");
            return;
        };
        assert!(adapter.execute_raw(tx()).is_err());
        assert_eq!(fallback.calls(), 0);
        assert_eq!(selected.calls(), 0);
        assert_eq!(journal.intent_writes(), 0);
    }

    #[test]
    fn retry_after_lost_journal_ack_does_not_append_or_send_twice() {
        let fallback = Arc::new(CountingRpc::new());
        let selected = Arc::new(CountingRpc::new());
        let journal = Arc::new(MemJournal::new());
        *journal.drop_ack.lock().unwrap_or_else(|e| e.into_inner()) = true;
        let Ok(adapter) = adapter(fallback.clone(), Arc::new(FixedSelect { rpc: selected.clone() }), journal.clone()) else {
            assert_eq!(1, 0, "adapter");
            return;
        };
        assert!(adapter.execute_raw(tx()).is_err());
        assert_eq!(selected.calls(), 0);
        assert_eq!(journal.intent_writes(), 1);
        *journal.drop_ack.lock().unwrap_or_else(|e| e.into_inner()) = false;
        assert!(adapter.execute_raw(tx()).is_ok());
        assert_eq!(selected.calls(), 1);
        assert_eq!(fallback.calls(), 0);
        assert_eq!(journal.intent_writes(), 1);
        assert!(adapter.execute_raw(tx()).is_ok());
        assert_eq!(selected.calls(), 1);
    }
}
