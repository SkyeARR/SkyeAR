//! Hardened Rust rewrite of `adapters/chain/solana/SolanaChainAdapter.js` v1.0.
//!
//! Intended behavior
//! -----------------
//! Provides Solana transaction broadcasting, Jito bundle submission, bounded tip
//! selection, address normalization, fee and health queries, transaction
//! reconstruction, MEV strategy reporting, journal-first auditing, endpoint-failure
//! reporting, and terminal idempotent shutdown through injected interfaces.
//!
//! Runtime characteristics
//! -----------------------
//! Local validation is O(B), where B is the bounded aggregate transaction size.
//! Tip selection and status queries are O(1). Bundle submission is O(T), where T is
//! the bounded transaction count. RPC, Jito, signer, reconstructor, and persistence
//! latency are dependency-dependent and bounded by configuration.
//!
//! Hardening corrections
//! ---------------------
//! Secrets are never read from configuration or decoded in this module. Tip signing
//! is delegated to a signer. The all-ones blockhash fallback is removed. Addresses,
//! signatures, bundle IDs, blockhashes, and response sizes are validated. Jito tip
//! accounts are accepted only from a validated provider; no embedded account list is
//! trusted. Tip arithmetic is checked and capped. Bundles and transactions are
//! bounded. Random tip-account selection uses an injected secure random source.
//! Intent must be journaled before broadcast. Failed audit writes are retained in a
//! bounded emergency queue. The original slot anchor included local monotonic time,
//! making it unreproducible; this rewrite anchors deterministic payload digest and
//! slot while recording monotonic time separately. Shutdown is terminal/idempotent.
//!
//! Posture: A caller that supplies an RPC client can broadcast and can submit a Jito bundle. skye does not construct this adapter. deterministic_anchor is FNV-1a, a correlation id, not a signature. The historical module name stays.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "1.0-rust";
#[doc = "LAMPORTS PER SOL."] pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;

#[derive(Clone, Debug)]
#[doc = "Solana Config."] pub struct SolanaConfig {
    #[doc = "Rpc timeout."] pub rpc_timeout: Duration,
    #[doc = "Bundle timeout."] pub bundle_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Tip cache ttl."] pub tip_cache_ttl: Duration,
    #[doc = "Base tip lamports."] pub base_tip_lamports: u64,
    #[doc = "Tip escalation lamports."] pub tip_escalation_lamports: u64,
    #[doc = "Max tip lamports."] pub max_tip_lamports: u64,
    #[doc = "Fallback fee lamports."] pub fallback_fee_lamports: u64,
    #[doc = "Max transactions per bundle."] pub max_transactions_per_bundle: usize,
    #[doc = "Max transaction bytes."] pub max_transaction_bytes: usize,
    #[doc = "Max bundle bytes."] pub max_bundle_bytes: usize,
    #[doc = "Max tip accounts."] pub max_tip_accounts: usize,
    #[doc = "Max emergency events."] pub max_emergency_events: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for SolanaConfig {
    fn default() -> Self {
        Self {
            rpc_timeout: Duration::from_secs(8),
            bundle_timeout: Duration::from_secs(15),
            journal_timeout: Duration::from_secs(2),
            tip_cache_ttl: Duration::from_secs(60),
            base_tip_lamports: 10_000,
            tip_escalation_lamports: 5_000,
            max_tip_lamports: 1_000_000,
            fallback_fee_lamports: 5_000,
            max_transactions_per_bundle: 5,
            max_transaction_bytes: 1_232,
            max_bundle_bytes: 16 * 1024,
            max_tip_accounts: 64,
            max_emergency_events: 512,
            max_identifier_len: 256,
        }
    }
}
impl SolanaConfig {
    fn validate(mut self) -> Result<Self, SolanaError> {
        if self.rpc_timeout.is_zero() || self.bundle_timeout.is_zero()
            || self.journal_timeout.is_zero() || self.tip_cache_ttl.is_zero()
        { return Err(SolanaError::invalid("timeouts must be positive")); }
        if self.base_tip_lamports > self.max_tip_lamports
            || self.tip_escalation_lamports > self.max_tip_lamports
        { return Err(SolanaError::invalid("invalid tip configuration")); }
        self.max_transactions_per_bundle = self.max_transactions_per_bundle.clamp(1, 64);
        self.max_transaction_bytes = self.max_transaction_bytes.clamp(1, 16 * 1024);
        self.max_bundle_bytes = self.max_bundle_bytes.clamp(self.max_transaction_bytes, 1024 * 1024);
        self.max_tip_accounts = self.max_tip_accounts.clamp(1, 1_024);
        self.max_emergency_events = self.max_emergency_events.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Invalid Address."] InvalidAddress, #[doc = "Invalid Response."] InvalidResponse, #[doc = "Unsupported."] Unsupported, #[doc = "Rpc."] Rpc, #[doc = "Jito."] Jito,
    #[doc = "Signing."] Signing, #[doc = "Timeout."] Timeout, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Solana Error."] pub struct SolanaError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl SolanaError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for SolanaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for SolanaError {}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Solana Address."] pub struct SolanaAddress(String);
impl SolanaAddress {
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Signature."] pub struct Signature(String);
impl Signature {
    #[doc = "Parse."] pub fn parse(value: impl Into<String>) -> Result<Self, SolanaError> {
        let value = value.into();
        validate_base58(&value, 64, 96)?;
        Ok(Self(value))
    }
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Bundle Id."] pub struct BundleId(String);
impl BundleId {
    #[doc = "Parse."] pub fn parse(value: impl Into<String>, max: usize) -> Result<Self, SolanaError> {
        let value = value.into();
        validate_identifier(&value, max)?;
        Ok(Self(value))
    }
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}
#[derive(Clone, Debug)]
#[doc = "Serialized Transaction."] pub struct SerializedTransaction(Vec<u8>);
impl SerializedTransaction {
    #[doc = "New."] pub fn new(bytes: Vec<u8>, max: usize) -> Result<Self, SolanaError> {
        if bytes.is_empty() || bytes.len() > max {
            return Err(SolanaError::invalid("serialized transaction size is invalid"));
        }
        Ok(Self(bytes))
    }
    #[doc = "As bytes."] pub fn as_bytes(&self) -> &[u8] { &self.0 }
}

#[doc = "Contract for address codec."] pub trait AddressCodec: Send + Sync + 'static {
    #[doc = "Normalize."] fn normalize(&self, value: &str) -> Result<SolanaAddress, SolanaError>;
}
#[derive(Clone, Debug)]
#[doc = "Rpc Fee Estimate."] pub struct RpcFeeEstimate { #[doc = "Lamports."] pub lamports: u64 }
#[doc = "Contract for solana rpc."] pub trait SolanaRpc: Send + Sync + 'static {
    #[doc = "Send transaction."] fn send_transaction(&self, tx: &SerializedTransaction, timeout: Duration)
        -> Result<Signature, SolanaError>;
    #[doc = "Latest blockhash."] fn latest_blockhash(&self, timeout: Duration) -> Result<String, SolanaError>;
    #[doc = "Health."] fn health(&self, timeout: Duration) -> Result<(), SolanaError>;
    #[doc = "Estimate fee."] fn estimate_fee(&self, tx: Option<&SerializedTransaction>, timeout: Duration)
        -> Result<RpcFeeEstimate, SolanaError>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Endpoint Failure."] pub enum EndpointFailure { #[doc = "Timeout."] Timeout, #[doc = "Http."] Http, #[doc = "Rpc."] Rpc, #[doc = "Invalid Response."] InvalidResponse }
#[doc = "Contract for rpc selector."] pub trait RpcSelector: Send + Sync + 'static {
    #[doc = "Select for execution."] fn select_for_execution(&self, chain: &str) -> Result<Arc<dyn SolanaRpc>, SolanaError>;
    #[doc = "Mark failure."] fn mark_failure(&self, chain: &str, cause: EndpointFailure);
}

#[doc = "Contract for secure random."] pub trait SecureRandom: Send + Sync + 'static {
    #[doc = "Uniform index."] fn uniform_index(&self, upper_exclusive: usize) -> Result<usize, SolanaError>;
}
#[doc = "Contract for tip account provider."] pub trait TipAccountProvider: Send + Sync + 'static {
    #[doc = "Fetch tip accounts."] fn fetch_tip_accounts(&self, timeout: Duration) -> Result<Vec<String>, SolanaError>;
}
#[doc = "Contract for tip transaction signer."] pub trait TipTransactionSigner: Send + Sync + 'static {
    /// Signing material stays inside the signer implementation.
    fn build_signed_tip_transaction(&self, account: &SolanaAddress, lamports: u64,
        recent_blockhash: &str, timeout: Duration) -> Result<SerializedTransaction, SolanaError>;
}
#[doc = "Contract for jito client."] pub trait JitoClient: Send + Sync + 'static {
    #[doc = "Send bundle."] fn send_bundle(&self, transactions: &[SerializedTransaction], timeout: Duration)
        -> Result<BundleId, SolanaError>;
}
#[doc = "Contract for transaction reconstructor."] pub trait TransactionReconstructor: Send + Sync + 'static {
    #[doc = "Reconstruct."] fn reconstruct(&self, input: &[u8], timeout: Duration)
        -> Result<SerializedTransaction, SolanaError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Transaction Intent."] TransactionIntent { #[doc = "Bytes."] bytes: usize, #[doc = "Correlation id."] correlation_id: Option<String>, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Bundle Intent."] BundleIntent { #[doc = "Count."] count: usize, #[doc = "Total bytes."] total_bytes: usize, #[doc = "Tip lamports."] tip_lamports: u64,
        #[doc = "Tip account."] tip_account: Option<String>, #[doc = "Correlation id."] correlation_id: Option<String>, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Broadcast Completed."] BroadcastCompleted { #[doc = "Signature."] signature: String, #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Bundle Completed."] BundleCompleted { #[doc = "Bundle id."] bundle_id: String, #[doc = "Latency ms."] latency_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Tip Failure."] TipFailure { #[doc = "Correlation id."] correlation_id: Option<String>, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flush."] Flush { #[doc = "Emergency depth."] emergency_depth: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), SolanaError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), SolanaError>;
}

#[derive(Clone, Debug)]
#[doc = "Transaction Receipt."] pub struct TransactionReceipt {
    #[doc = "Signature."] pub signature: Signature, #[doc = "Chain."] pub chain: &'static str, #[doc = "Status."] pub status: &'static str,
    #[doc = "Latency ms."] pub latency_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Bundle Receipt."] pub struct BundleReceipt {
    #[doc = "Bundle id."] pub bundle_id: BundleId, #[doc = "Chain."] pub chain: &'static str, #[doc = "Status."] pub status: &'static str,
    #[doc = "Latency ms."] pub latency_ms: u64, #[doc = "Correlation id."] pub correlation_id: Option<String>,
    #[doc = "Tip lamports."] pub tip_lamports: u64, #[doc = "Tip account."] pub tip_account: Option<SolanaAddress>,
}
#[derive(Clone, Debug)]
#[doc = "Fee Estimate."] pub struct FeeEstimate {
    #[doc = "Fee lamports."] pub fee_lamports: u64, #[doc = "Confidence."] pub confidence: &'static str, #[doc = "Strategy."] pub strategy: &'static str,
}
#[derive(Clone, Debug)]
#[doc = "Mev Strategy."] pub struct MevStrategy {
    #[doc = "Strategy."] pub strategy: &'static str, #[doc = "Tip lamports."] pub tip_lamports: u64,
    #[doc = "Pressure multiplier milli."] pub pressure_multiplier_milli: u32, #[doc = "Routing preference."] pub routing_preference: &'static str,
    #[doc = "Slot anchor."] pub slot_anchor: String, #[doc = "Slot anchor."] pub slot: u64, #[doc = "Monotonic ms."] pub monotonic_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Capabilities."] pub struct Capabilities {
    #[doc = "Svm."] pub svm: bool, #[doc = "Jito."] pub jito: bool, #[doc = "Tpu."] pub tpu: bool,
}
#[derive(Clone, Debug)]
#[doc = "Adapter Status."] pub struct AdapterStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Chain."] pub chain: &'static str,
    #[doc = "Healthy."] pub healthy: bool, #[doc = "Jito bundle capable."] pub jito_bundle_capable: bool, #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Emergency depth."] pub emergency_depth: usize, #[doc = "Uptime ms."] pub uptime_ms: u64, #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

struct TipCache { accounts: Vec<SolanaAddress>, written: Option<Instant> }
struct State {
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    emergency: VecDeque<JournalEvent>,
    tip_cache: TipCache,
}

#[doc = "Solana Chain Adapter."] pub struct SolanaChainAdapter<R, S, A, T, K, J, Q>
where
    R: SolanaRpc, S: RpcSelector, A: AddressCodec, T: TipAccountProvider,
    K: TipTransactionSigner, J: Journal, Q: SecureRandom,
{
    fallback_rpc: Arc<R>, selector: Arc<S>, addresses: Arc<A>, tips: Arc<T>,
    signer: Option<Arc<K>>, jito: Option<Arc<dyn JitoClient>>,
    reconstructor: Option<Arc<dyn TransactionReconstructor>>, journal: Arc<J>,
    random: Arc<Q>, config: SolanaConfig, state: Mutex<State>,
    flush_cv: Condvar, started: Instant,
}

impl<R, S, A, T, K, J, Q> SolanaChainAdapter<R, S, A, T, K, J, Q>
where
    R: SolanaRpc, S: RpcSelector, A: AddressCodec, T: TipAccountProvider,
    K: TipTransactionSigner, J: Journal, Q: SecureRandom,
{
    #[doc = "New."] pub fn new(fallback_rpc: Arc<R>, selector: Arc<S>, addresses: Arc<A>, tips: Arc<T>,
        signer: Option<Arc<K>>, jito: Option<Arc<dyn JitoClient>>,
        reconstructor: Option<Arc<dyn TransactionReconstructor>>, journal: Arc<J>,
        random: Arc<Q>, config: SolanaConfig) -> Result<Self, SolanaError>
    {
        Ok(Self { fallback_rpc, selector, addresses, tips, signer, jito, reconstructor,
            journal, random, config: config.validate()?, state: Mutex::new(State {
                healthy: true, shutting_down: false, flush_in_progress: false,
                flushed: false, emergency: VecDeque::new(), tip_cache: TipCache {
                    accounts: Vec::new(), written: None } }), flush_cv: Condvar::new(),
            started: Instant::now() })
    }

    #[doc = "Chain id."] pub fn chain_id(&self) -> &'static str { "solana" }
    #[doc = "Native symbol."] pub fn native_symbol(&self) -> &'static str { "SOL" }
    #[doc = "Native decimals."] pub fn native_decimals(&self) -> u8 { 9 }
    #[doc = "Capabilities."] pub fn capabilities(&self) -> Capabilities {
        Capabilities { svm: true, jito: self.jito.is_some(), tpu: false }
    }
    #[doc = "Normalize address."] pub fn normalize_address(&self, value: &str) -> Result<SolanaAddress, SolanaError> {
        self.addresses.normalize(value.trim())
    }

    #[doc = "Execute transaction."] pub fn execute_transaction(&self, tx: SerializedTransaction,
        correlation_id: Option<&str>) -> Result<TransactionReceipt, SolanaError>
    {
        self.ensure_running()?;
        let correlation_id = correlation_id.map(|x| validated_string(x, self.config.max_identifier_len)).transpose()?;
        self.journal_first(JournalEvent::TransactionIntent { bytes: tx.0.len(),
            correlation_id, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        let started = Instant::now();
        let result = match self.selector.select_for_execution("solana") {
            Ok(rpc) => rpc.send_transaction(&tx, self.config.bundle_timeout),
            Err(_) => self.fallback_rpc.send_transaction(&tx, self.config.bundle_timeout),
        };
        let signature = result.map_err(|error| {
            self.selector.mark_failure("solana", classify_failure(&error)); error
        })?;
        let latency = millis(started.elapsed());
        self.journal_first(JournalEvent::BroadcastCompleted { signature: signature.as_str().to_owned(),
            latency_ms: latency, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        Ok(TransactionReceipt { signature, chain: "solana", status: "broadcast", latency_ms: latency })
    }

    #[doc = "Send bundle."] pub fn send_bundle(&self, user_transactions: Vec<SerializedTransaction>,
        options: BundleOptions) -> Result<BundleReceipt, SolanaError>
    {
        self.ensure_running()?;
        let jito = self.jito.as_ref().ok_or_else(||
            SolanaError::new(ErrorKind::Unsupported, "Jito client is not configured", false))?;
        if user_transactions.is_empty() || user_transactions.len() >= self.config.max_transactions_per_bundle {
            return Err(SolanaError::invalid("bundle transaction count is invalid"));
        }
        let correlation_id = options.correlation_id.as_deref()
            .map(|x| validated_string(x, self.config.max_identifier_len)).transpose()?;
        let tip_lamports = self.tip_for(options.attempt, options.tip_lamports)?;
        let mut bundle = user_transactions;
        let mut tip_account = None;
        if tip_lamports > 0 {
            let build = self.build_tip_transaction(tip_lamports);
            match build {
                Ok((account, tip_tx)) => { bundle.insert(0, tip_tx); tip_account = Some(account); }
                Err(error) if options.require_tip => return Err(error),
                Err(_) => {
                    self.journal_first(JournalEvent::TipFailure { correlation_id: correlation_id.clone(),
                        wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
                }
            }
        }
        if bundle.len() > self.config.max_transactions_per_bundle {
            return Err(SolanaError::new(ErrorKind::Capacity, "bundle transaction limit exceeded", false));
        }
        let total_bytes = bundle.iter().try_fold(0usize, |sum, tx| sum.checked_add(tx.0.len()))
            .ok_or_else(|| SolanaError::new(ErrorKind::Capacity, "bundle size overflow", false))?;
        if total_bytes > self.config.max_bundle_bytes {
            return Err(SolanaError::new(ErrorKind::Capacity, "bundle byte limit exceeded", false));
        }
        self.journal_first(JournalEvent::BundleIntent { count: bundle.len(), total_bytes,
            tip_lamports, tip_account: tip_account.as_ref().map(|x| x.as_str().to_owned()),
            correlation_id: correlation_id.clone(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })?;
        let started = Instant::now();
        let bundle_id = jito.send_bundle(&bundle, self.config.bundle_timeout)?;
        let latency = millis(started.elapsed());
        self.journal_first(JournalEvent::BundleCompleted { bundle_id: bundle_id.as_str().to_owned(),
            latency_ms: latency, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        Ok(BundleReceipt { bundle_id, chain: "solana", status: "broadcast", latency_ms: latency,
            correlation_id, tip_lamports, tip_account })
    }

    #[doc = "Estimate fee."] pub fn estimate_fee(&self, tx: Option<&SerializedTransaction>) -> FeeEstimate {
        let result = self.selector.select_for_execution("solana").ok()
            .map(|rpc| rpc.estimate_fee(tx, self.config.rpc_timeout));
        match result {
            Some(Ok(value)) if value.lamports > 0 => FeeEstimate {
                fee_lamports: value.lamports, confidence: "rpc", strategy: "priority-fee" },
            _ => FeeEstimate { fee_lamports: self.config.fallback_fee_lamports,
                confidence: "fallback", strategy: "static" },
        }
    }

    #[doc = "Health."] pub fn health(&self) -> bool {
        self.selector.select_for_execution("solana").ok()
            .map(|rpc| rpc.health(self.config.rpc_timeout))
            .unwrap_or_else(|| self.fallback_rpc.health(self.config.rpc_timeout)).is_ok()
    }

    #[doc = "Mev strategy."] pub fn mev_strategy(&self, asset_identifier: &str, slot: u64, attempt: u32,
        high_pressure: bool) -> Result<MevStrategy, SolanaError>
    {
        validate_identifier(asset_identifier, self.config.max_identifier_len)?;
        let tip_lamports = self.tip_for(attempt, None)?;
        Ok(MevStrategy { strategy: "jito", tip_lamports,
            pressure_multiplier_milli: if high_pressure { 2_000 } else { 1_000 },
            routing_preference: "private",
            slot_anchor: deterministic_anchor(asset_identifier.as_bytes(), slot), slot,
            monotonic_ms: millis(self.started.elapsed()) })
    }

    #[doc = "Reconstruct transaction."] pub fn reconstruct_transaction(&self, input: &[u8])
        -> Result<SerializedTransaction, SolanaError>
    {
        if input.is_empty() || input.len() > self.config.max_bundle_bytes {
            return Err(SolanaError::invalid("reconstruction input size is invalid"));
        }
        self.reconstructor.as_ref().ok_or_else(||
            SolanaError::new(ErrorKind::Unsupported, "reconstructor is not configured", false))?
            .reconstruct(input, self.config.rpc_timeout)
    }

    #[doc = "Status."] pub fn status(&self) -> AdapterStatus {
        let state = match self.state.lock() { Ok(v) => v, Err(e) => e.into_inner() };
        AdapterStatus { component: "SolanaChainAdapter", version: SCHEMA_VERSION,
            chain: "solana", healthy: state.healthy && !state.shutting_down,
            jito_bundle_capable: self.jito.is_some() && self.signer.is_some(),
            shutting_down: state.shutting_down, emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_clock_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), SolanaError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.flush_in_progress && !state.flushed {
                state = self.flush_cv.wait(state).map_err(poison)?;
            }
            if state.flushed { return Ok(()); }
            state.shutting_down = true; state.flush_in_progress = true;
        }
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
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

    fn build_tip_transaction(&self, lamports: u64)
        -> Result<(SolanaAddress, SerializedTransaction), SolanaError>
    {
        let signer = self.signer.as_ref().ok_or_else(||
            SolanaError::new(ErrorKind::Signing, "tip signer is not configured", false))?;
        let accounts = self.tip_accounts()?;
        let index = self.random.uniform_index(accounts.len())?;
        let account = accounts.get(index).cloned().ok_or_else(||
            SolanaError::new(ErrorKind::InvalidResponse, "random tip index out of range", false))?;
        let blockhash = match self.selector.select_for_execution("solana") {
            Ok(rpc) => rpc.latest_blockhash(self.config.rpc_timeout),
            Err(_) => self.fallback_rpc.latest_blockhash(self.config.rpc_timeout),
        }?;
        validate_base58(&blockhash, 32, 64)?;
        let tx = signer.build_signed_tip_transaction(&account, lamports, &blockhash,
            self.config.rpc_timeout)?;
        Ok((account, tx))
    }

    fn tip_accounts(&self) -> Result<Vec<SolanaAddress>, SolanaError> {
        {
            let state = self.state.lock().map_err(poison)?;
            if state.tip_cache.written.map(|t| t.elapsed() < self.config.tip_cache_ttl).unwrap_or(false)
                && !state.tip_cache.accounts.is_empty()
            { return Ok(state.tip_cache.accounts.clone()); }
        }
        let raw = self.tips.fetch_tip_accounts(self.config.rpc_timeout)?;
        if raw.is_empty() || raw.len() > self.config.max_tip_accounts {
            return Err(SolanaError::new(ErrorKind::InvalidResponse, "invalid Jito tip account list", false));
        }
        let mut accounts = Vec::with_capacity(raw.len());
        for value in raw { accounts.push(self.addresses.normalize(&value)?); }
        let mut state = self.state.lock().map_err(poison)?;
        state.tip_cache.accounts = accounts.clone();
        state.tip_cache.written = Some(Instant::now());
        Ok(accounts)
    }

    fn tip_for(&self, attempt: u32, override_tip: Option<u64>) -> Result<u64, SolanaError> {
        let calculated = self.config.tip_escalation_lamports.checked_mul(u64::from(attempt))
            .and_then(|extra| self.config.base_tip_lamports.checked_add(extra))
            .ok_or_else(|| SolanaError::new(ErrorKind::Capacity, "tip arithmetic overflow", false))?;
        Ok(override_tip.unwrap_or(calculated).min(self.config.max_tip_lamports))
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), SolanaError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.max_emergency_events {
                    state.healthy = false;
                    return Err(SolanaError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), SolanaError> {
        let state = self.state.lock().map_err(poison)?;
        if state.shutting_down { Err(SolanaError::new(ErrorKind::ShuttingDown, "adapter is shut down", false)) }
        else { Ok(()) }
    }
}

#[derive(Clone, Debug, Default)]
#[doc = "Bundle Options."] pub struct BundleOptions {
    #[doc = "Correlation id."] pub correlation_id: Option<String>,
    #[doc = "Attempt."] pub attempt: u32,
    #[doc = "Tip lamports."] pub tip_lamports: Option<u64>,
    #[doc = "Require tip."] pub require_tip: bool,
}

fn deterministic_anchor(payload: &[u8], slot: u64) -> String {
    // Correlation id only. FNV-1a, not SHA-256, and not an Ed25519+ML-DSA-65
    // signature. Collision resistance is not claimed. Desk authenticity is
    // `sign_sha256_hybrid` at the composition root, not this anchor.
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in b"sol|".iter().chain(payload).chain(slot.to_le_bytes().iter()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}
fn classify_failure(error: &SolanaError) -> EndpointFailure {
    match error.kind {
        ErrorKind::Timeout => EndpointFailure::Timeout,
        ErrorKind::InvalidResponse => EndpointFailure::InvalidResponse,
        ErrorKind::Rpc => EndpointFailure::Rpc,
        _ => EndpointFailure::Http,
    }
}
fn validate_base58(value: &str, min: usize, max: usize) -> Result<(), SolanaError> {
    const ALPHABET: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    if value.len() < min || value.len() > max || !value.bytes().all(|b| ALPHABET.contains(&b)) {
        Err(SolanaError::new(ErrorKind::InvalidResponse, "invalid base58 value", false))
    } else { Ok(()) }
}
fn validate_identifier(value: &str, max: usize) -> Result<(), SolanaError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(SolanaError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(()) }
}
fn validated_string(value: &str, max: usize) -> Result<String, SolanaError> {
    validate_identifier(value, max)?;
    Ok(value.trim().to_owned())
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len()); while !value.is_char_boundary(n) { n -= 1; } n
}
fn poison<T>(_e: std::sync::PoisonError<T>) -> SolanaError {
    SolanaError::new(ErrorKind::Poisoned, "adapter state lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
