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
//! RPC responses and transaction IDs, journals intent before broadcast, bounds all
//! payloads and timeouts, reports HTLC support only when an injected builder exists,
//! marks endpoint failures with typed causes, retains failed journal events in a
//! bounded queue, and makes shutdown terminal and idempotent.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: &str = "1.7-rust";
pub const SATOSHIS_PER_BTC: u64 = 100_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BitcoinNetwork { Mainnet, Testnet, Regtest }
impl BitcoinNetwork {
    pub fn as_str(self) -> &'static str {
        match self { Self::Mainnet => "mainnet", Self::Testnet => "testnet", Self::Regtest => "regtest" }
    }
}

#[derive(Clone, Debug)]
pub struct AdapterConfig {
    pub network: BitcoinNetwork,
    pub rpc_timeout: Duration,
    pub broadcast_timeout: Duration,
    pub journal_timeout: Duration,
    pub confirmation_target_blocks: u16,
    pub fallback_fee_sat_vb: u64,
    pub max_fee_sat_vb: u64,
    pub max_raw_tx_bytes: usize,
    pub max_psbt_bytes: usize,
    pub max_emergency_events: usize,
    pub max_identifier_len: usize,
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
pub enum ErrorKind {
    InvalidInput, InvalidAddress, PolicyViolation, Unsupported, Rpc, Timeout,
    Persistence, Capacity, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct ChainError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl ChainError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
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
pub struct BitcoinAddress(String);
impl BitcoinAddress {
    pub fn as_str(&self) -> &str { &self.0 }
}
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Txid(String);
impl Txid {
    pub fn parse(value: impl Into<String>) -> Result<Self, ChainError> {
        let value = value.into();
        if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ChainError::new(ErrorKind::Rpc, "invalid transaction id returned by provider", false));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
    pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Clone, Debug)]
pub struct RawTransaction(Vec<u8>);
impl RawTransaction {
    pub fn new(bytes: Vec<u8>, max: usize) -> Result<Self, ChainError> {
        if bytes.is_empty() || bytes.len() > max { return Err(ChainError::invalid("raw transaction size is invalid")); }
        Ok(Self(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] { &self.0 }
}
#[derive(Clone, Debug)]
pub struct Psbt(Vec<u8>);
impl Psbt {
    pub fn new(bytes: Vec<u8>, max: usize) -> Result<Self, ChainError> {
        if bytes.len() < 5 || bytes.len() > max || !bytes.starts_with(b"psbt\xff") {
            return Err(ChainError::invalid("invalid PSBT magic or size"));
        }
        Ok(Self(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] { &self.0 }
}

#[derive(Clone, Debug)]
pub struct SpendPolicy {
    pub expected_inputs: Vec<String>,
    pub expected_outputs: Vec<(BitcoinAddress, u64)>,
    pub max_fee_sat: u64,
    pub absolute_lock_time: Option<u32>,
    pub required_sequence: Option<u32>,
    pub allow_rbf: bool,
    pub allowed_sighash_types: Vec<u32>,
}
#[derive(Clone, Debug)]
pub struct VerifiedTransaction {
    pub raw_transaction: RawTransaction,
    pub policy_digest_hex: String,
    pub fee_sat: u64,
    pub lock_time: u32,
}
pub trait TransactionPolicyVerifier: Send + Sync + 'static {
    fn verify_and_finalize(&self, psbt: &Psbt, policy: &SpendPolicy,
        network: BitcoinNetwork, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
}

#[derive(Clone, Debug)]
pub struct RpcFeeEstimate { pub sat_per_vb: u64 }
pub trait BitcoinRpc: Send + Sync + 'static {
    fn send_raw_transaction(&self, transaction: &RawTransaction, timeout: Duration)
        -> Result<Txid, ChainError>;
    fn estimate_smart_fee(&self, target_blocks: u16, timeout: Duration)
        -> Result<RpcFeeEstimate, ChainError>;
    fn blockchain_info(&self, timeout: Duration) -> Result<(), ChainError>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndpointFailure { Timeout, Http, Rpc, InvalidResponse }
pub trait RpcSelector: Send + Sync + 'static {
    fn select_for_execution(&self, chain: &str) -> Result<Arc<dyn BitcoinRpc>, ChainError>;
    fn mark_failure(&self, chain: &str, cause: EndpointFailure);
}

pub trait AddressCodec: Send + Sync + 'static {
    fn normalize(&self, value: &str, network: BitcoinNetwork) -> Result<BitcoinAddress, ChainError>;
}

#[derive(Clone, Debug)]
pub struct HtlcLockRequest {
    pub secret_hash: [u8; 32],
    pub recipient: BitcoinAddress,
    pub refund_address: BitcoinAddress,
    pub amount_sat: u64,
    pub absolute_lock_time: u32,
}
#[derive(Clone, Debug)]
pub struct HtlcRedeemRequest { pub funding_txid: Txid, pub output_index: u32, pub secret: Vec<u8> }
#[derive(Clone, Debug)]
pub struct HtlcRefundRequest { pub funding_txid: Txid, pub output_index: u32, pub lock_time: u32 }
pub trait HtlcBuilder: Send + Sync + 'static {
    fn lock(&self, request: HtlcLockRequest, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
    fn redeem(&self, request: HtlcRedeemRequest, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
    fn refund(&self, request: HtlcRefundRequest, timeout: Duration) -> Result<VerifiedTransaction, ChainError>;
}

#[derive(Clone, Debug)]
pub enum JournalEvent {
    RawBroadcastIntent { bytes: usize, wall_ms: u64, monotonic_ms: u64 },
    PsbtBroadcastIntent { bytes: usize, policy_digest_hex: String, fee_sat: u64,
        lock_time: u32, wall_ms: u64, monotonic_ms: u64 },
    BroadcastCompleted { txid: String, latency_ms: u64, wall_ms: u64, monotonic_ms: u64 },
    ArbHopDeferred { action: String, correlation_id: String, wall_ms: u64, monotonic_ms: u64 },
    Flush { emergency_depth: usize, wall_ms: u64, monotonic_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ChainError>;
    fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), ChainError>;
}

#[derive(Clone, Debug)]
pub struct BroadcastReceipt {
    pub txid: Txid,
    pub chain: &'static str,
    pub status: &'static str,
    pub latency_ms: u64,
}
#[derive(Clone, Debug)]
pub struct FeeEstimate {
    pub sat_per_vb: u64,
    pub confidence: &'static str,
    pub strategy: &'static str,
}
#[derive(Clone, Debug)]
pub struct Capabilities {
    pub utxo: bool, pub psbt: bool, pub rbf: bool, pub taproot: bool, pub htlc: bool,
}
#[derive(Clone, Debug)]
pub struct DeferredHop {
    pub action: String, pub strategy: &'static str, pub status: &'static str,
    pub latency_ms: u64, pub correlation_id: String, pub chain: &'static str,
}
#[derive(Clone, Debug)]
pub struct AdapterStatus {
    pub component: &'static str, pub version: &'static str, pub network: BitcoinNetwork,
    pub healthy: bool, pub htlc_supported: bool, pub shutting_down: bool,
    pub emergency_depth: usize, pub uptime_ms: u64, pub wall_clock_ms: u64,
}

struct State {
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    emergency: VecDeque<JournalEvent>,
}

pub struct BitcoinChainAdapter<R, S, A, V, J>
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
    pub fn new(fallback_rpc: Arc<R>, selector: Arc<S>, addresses: Arc<A>, verifier: Arc<V>,
        journal: Arc<J>, htlc: Option<Arc<dyn HtlcBuilder>>, config: AdapterConfig)
        -> Result<Self, ChainError>
    {
        Ok(Self { fallback_rpc, selector, addresses, verifier, journal, htlc,
            config: config.validate()?, state: Mutex::new(State { healthy: true,
                shutting_down: false, flush_in_progress: false, flushed: false,
                emergency: VecDeque::new() }), flush_cv: Condvar::new(), started: Instant::now() })
    }

    pub fn chain_id(&self) -> &'static str { "bitcoin" }
    pub fn native_symbol(&self) -> &'static str { "BTC" }
    pub fn native_decimals(&self) -> u8 { 8 }
    pub fn capabilities(&self) -> Capabilities {
        Capabilities { utxo: true, psbt: true, rbf: true, taproot: true, htlc: self.htlc.is_some() }
    }

    pub fn normalize_address(&self, address: &str) -> Result<BitcoinAddress, ChainError> {
        self.addresses.normalize(address.trim(), self.config.network)
    }

    pub fn execute_raw(&self, tx: RawTransaction) -> Result<BroadcastReceipt, ChainError> {
        self.ensure_running()?;
        self.journal_first(JournalEvent::RawBroadcastIntent { bytes: tx.0.len(),
            wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) })?;
        self.broadcast(tx)
    }

    pub fn execute_psbt(&self, psbt: Psbt, policy: SpendPolicy)
        -> Result<BroadcastReceipt, ChainError>
    {
        self.ensure_running()?;
        validate_policy(&policy)?;
        let verified = self.verifier.verify_and_finalize(&psbt, &policy,
            self.config.network, self.config.broadcast_timeout)?;
        self.journal_first(JournalEvent::PsbtBroadcastIntent {
            bytes: psbt.0.len(), policy_digest_hex: verified.policy_digest_hex.clone(),
            fee_sat: verified.fee_sat, lock_time: verified.lock_time,
            wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) })?;
        self.broadcast(verified.raw_transaction)
    }

    pub fn lock_funds(&self, request: HtlcLockRequest) -> Result<BroadcastReceipt, ChainError> {
        if request.amount_sat == 0 { return Err(ChainError::invalid("HTLC amount must be positive")); }
        let builder = self.htlc.as_ref().ok_or_else(||
            ChainError::new(ErrorKind::Unsupported, "HTLC builder is not configured", false))?;
        let verified = builder.lock(request, self.config.broadcast_timeout)?;
        self.broadcast(verified.raw_transaction)
    }
    pub fn redeem_funds(&self, request: HtlcRedeemRequest) -> Result<BroadcastReceipt, ChainError> {
        if request.secret.is_empty() || request.secret.len() > 1024 {
            return Err(ChainError::invalid("HTLC secret size is invalid"));
        }
        let builder = self.htlc.as_ref().ok_or_else(||
            ChainError::new(ErrorKind::Unsupported, "HTLC builder is not configured", false))?;
        let verified = builder.redeem(request, self.config.broadcast_timeout)?;
        self.broadcast(verified.raw_transaction)
    }
    pub fn refund_funds(&self, request: HtlcRefundRequest) -> Result<BroadcastReceipt, ChainError> {
        let builder = self.htlc.as_ref().ok_or_else(||
            ChainError::new(ErrorKind::Unsupported, "HTLC builder is not configured", false))?;
        let verified = builder.refund(request, self.config.broadcast_timeout)?;
        self.broadcast(verified.raw_transaction)
    }

    pub fn estimate_fee(&self) -> FeeEstimate {
        let rpc = self.selector.select_for_execution("bitcoin").ok();
        let result = rpc.as_ref().map(|client| client.estimate_smart_fee(
            self.config.confirmation_target_blocks, self.config.rpc_timeout));
        match result {
            Some(Ok(value)) if value.sat_per_vb > 0 && value.sat_per_vb <= self.config.max_fee_sat_vb =>
                FeeEstimate { sat_per_vb: value.sat_per_vb, confidence: "rpc", strategy: "estimatesmartfee" },
            _ => FeeEstimate { sat_per_vb: self.config.fallback_fee_sat_vb,
                confidence: "fallback", strategy: "static" },
        }
    }

    pub fn health(&self) -> bool {
        let rpc = self.selector.select_for_execution("bitcoin").ok();
        let result = rpc.as_ref().map(|client| client.blockchain_info(self.config.rpc_timeout))
            .unwrap_or_else(|| self.fallback_rpc.blockchain_info(self.config.rpc_timeout));
        result.is_ok()
    }

    pub fn execute_hop(&self, action: &str, correlation_id: &str)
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

    pub fn status(&self) -> AdapterStatus {
        let state = match self.state.lock() { Ok(v) => v, Err(e) => e.into_inner() };
        AdapterStatus { component: "BitcoinChainAdapter", version: SCHEMA_VERSION,
            network: self.config.network, healthy: state.healthy && !state.shutting_down,
            htlc_supported: self.htlc.is_some(), shutting_down: state.shutting_down,
            emergency_depth: state.emergency.len(), uptime_ms: millis(self.started.elapsed()),
            wall_clock_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), ChainError> {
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

    fn broadcast(&self, transaction: RawTransaction) -> Result<BroadcastReceipt, ChainError> {
        self.ensure_running()?;
        let started = Instant::now();
        let selected = self.selector.select_for_execution("bitcoin");
        let result = match selected {
            Ok(client) => client.send_raw_transaction(&transaction, self.config.broadcast_timeout),
            Err(_) => self.fallback_rpc.send_raw_transaction(&transaction, self.config.broadcast_timeout),
        };
        let txid = match result {
            Ok(value) => value,
            Err(error) => {
                self.selector.mark_failure("bitcoin", if error.kind == ErrorKind::Timeout {
                    EndpointFailure::Timeout
                } else { EndpointFailure::Rpc });
                return Err(error);
            }
        };
        let latency = millis(started.elapsed());
        self.journal_first(JournalEvent::BroadcastCompleted { txid: txid.as_str().to_owned(),
            latency_ms: latency, wall_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) })?;
        Ok(BroadcastReceipt { txid, chain: "bitcoin", status: "broadcast", latency_ms: latency })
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
fn char_boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len()); while !value.is_char_boundary(n) { n -= 1; } n
}
fn poison<T>(_e: std::sync::PoisonError<T>) -> ChainError {
    ChainError::new(ErrorKind::Poisoned, "adapter state lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
