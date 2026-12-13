//! Hardened Rust rewrite of `adapters/chain/ChainExecutionAdapter.js`.
//!
//! Intended behavior
//! -----------------
//! Defines the chain-agnostic foundation used by concrete blockchain execution
//! adapters. It centralizes identity, lifecycle state, bounded dual-clock operation
//! monitoring, health/status snapshots, fail-closed interfaces, emergency journaling,
//! and a verifiable flush-checkpoint ledger. Chain-specific transaction construction,
//! validation, broadcasting, fee estimation, status lookup, bundling, and hop
//! execution remain the responsibility of concrete implementations.
//!
//! Runtime characteristics
//! -----------------------
//! Status and health reads are O(1). Guarded operation setup is O(1), excluding the
//! concrete operation. Flush is O(P + C), where P is the bounded deterministic flush
//! payload and C is the bounded checkpoint ring capacity. Memory is O(C + E), where
//! E is the bounded emergency-journal queue. Dependency latency is implementation-
//! dependent and bounded by configured deadlines.
//!
//! Hardening corrections
//! ---------------------
//! The JavaScript timeout raced work against a timer but did not cancel timed-out
//! work and also cleared unrelated flush state. This rewrite supplies cooperative
//! cancellation and never mutates flush state from an operation timeout. The source
//! asked subclasses for deterministic flush output but discarded it before hashing;
//! this rewrite includes that payload in the checkpoint. Live timestamps are kept
//! outside the deterministic leaf hash. Cryptographic hashing is injected instead of
//! substituting a non-cryptographic standard-library hash. Shutdown remains terminal,
//! errors are typed, identifiers/configuration are bounded, journal failures are
//! buffered within strict capacity, and concurrent flush calls share one result.
//!
//! Posture: The default broadcast_transaction returns not implemented. A concrete adapter that overrides it can send. The 32-byte digest requirement is collision resistance, not hybrid authenticity. skye only names this type.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "3.0-rust";
#[doc = "DIGEST BYTES."] pub const DIGEST_BYTES: usize = 32;

#[derive(Clone, Debug)]
#[doc = "Adapter Config."] pub struct AdapterConfig {
    #[doc = "Chain id."] pub chain_id: String,
    #[doc = "Native symbol."] pub native_symbol: String,
    #[doc = "Native decimals."] pub native_decimals: u8,
    #[doc = "Latency budget."] pub latency_budget: Duration,
    #[doc = "Flush timeout."] pub flush_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Checkpoint capacity."] pub checkpoint_capacity: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
    #[doc = "Attributes."] pub attributes: BTreeMap<String, String>,
}
impl AdapterConfig {
    #[doc = "Validate."] pub fn validate(mut self) -> Result<Self, AdapterError> {
        self.chain_id = validate_identifier(&self.chain_id, self.max_identifier_len.max(8))?
            .to_ascii_lowercase();
        self.native_symbol = validate_identifier(&self.native_symbol, 32)?.to_ascii_uppercase();
        if self.native_decimals > 38 {
            return Err(AdapterError::invalid("native decimals exceed supported range"));
        }
        if self.latency_budget.is_zero() || self.flush_timeout.is_zero() || self.journal_timeout.is_zero() {
            return Err(AdapterError::invalid("timeouts must be positive"));
        }
        self.checkpoint_capacity = self.checkpoint_capacity.clamp(1, 16_384);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        if self.attributes.len() > 256 {
            return Err(AdapterError::new(ErrorKind::Capacity, "too many configuration attributes", false));
        }
        for (key, value) in &self.attributes {
            validate_identifier(key, self.max_identifier_len)?;
            if value.len() > 4_096 || value.bytes().any(|b| b.is_ascii_control()) {
                return Err(AdapterError::invalid("configuration attribute is invalid"));
            }
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Not Implemented."] NotImplemented,
    #[doc = "Timeout."] Timeout,
    #[doc = "Cancelled."] Cancelled,
    #[doc = "Persistence."] Persistence,
    #[doc = "Capacity."] Capacity,
    #[doc = "Ledger Drift."] LedgerDrift,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Terminated."] Terminated,
    #[doc = "Poisoned."] Poisoned,
    #[doc = "Internal."] Internal,
}
#[derive(Clone, Debug)]
#[doc = "Adapter Error."] pub struct AdapterError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Operation."] pub operation: Option<String>,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
    #[doc = "Budget ms."] pub budget_ms: Option<u64>,
    #[doc = "Elapsed ms."] pub elapsed_ms: Option<u64>,
}
impl AdapterError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, operation: None, message, retryable, budget_ms: None, elapsed_ms: None }
    }
    #[doc = "Invalid."] pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
    #[doc = "Not implemented."] pub fn not_implemented(operation: &str) -> Self {
        let mut error = Self::new(ErrorKind::NotImplemented,
            format!("chain operation `{operation}` is not implemented"), false);
        error.operation = Some(operation.to_owned());
        error
    }
    #[doc = "Timeout."] pub fn timeout(operation: &str, budget: Duration, elapsed: Duration) -> Self {
        let mut error = Self::new(ErrorKind::Timeout,
            format!("chain operation `{operation}` exceeded its latency budget"), true);
        error.operation = Some(operation.to_owned());
        error.budget_ms = Some(millis(budget));
        error.elapsed_ms = Some(millis(elapsed));
        error
    }
}
impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for AdapterError {}

#[derive(Clone, Debug, Default)]
#[doc = "Cancellation Token."] pub struct CancellationToken(Arc<AtomicBool>);
impl CancellationToken {
    #[doc = "Cancel."] pub fn cancel(&self) { self.0.store(true, Ordering::Release); }
    #[doc = "Is cancelled."] pub fn is_cancelled(&self) -> bool { self.0.load(Ordering::Acquire) }
    #[doc = "Check."] pub fn check(&self) -> Result<(), AdapterError> {
        if self.is_cancelled() {
            Err(AdapterError::new(ErrorKind::Cancelled, "operation was cancelled", true))
        } else { Ok(()) }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[doc = "Digest."] pub struct Digest([u8; DIGEST_BYTES]);
impl Digest {
    #[doc = "Zero."] pub fn zero() -> Self { Self([0; DIGEST_BYTES]) }
    #[doc = "From bytes."] pub fn from_bytes(bytes: [u8; DIGEST_BYTES]) -> Self { Self(bytes) }
    #[doc = "As bytes."] pub fn as_bytes(&self) -> &[u8; DIGEST_BYTES] { &self.0 }
    #[doc = "To hex."] pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut output = String::with_capacity(64);
        for byte in self.0 {
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
        output
    }
}
#[doc = "Contract for cryptographic hasher."] pub trait CryptographicHasher: Send + Sync + 'static {
    /// Must provide a collision-resistant 32-byte digest, such as SHA-256.
    fn digest(&self, payload: &[u8]) -> Result<Digest, AdapterError>;
}

#[derive(Clone, Debug)]
#[doc = "Flush Payload."] pub struct FlushPayload {
    /// Deterministic bytes produced by the concrete adapter. Do not include wall or
    /// monotonic timestamps, random values, memory addresses, or unstable map order.
    pub deterministic_state: Vec<u8>,
}
impl FlushPayload {
    fn validate(&self) -> Result<(), AdapterError> {
        if self.deterministic_state.len() > 4 * 1024 * 1024 {
            Err(AdapterError::new(ErrorKind::Capacity, "flush payload exceeds 4 MiB", false))
        } else { Ok(()) }
    }
}

#[derive(Clone, Debug)]
#[doc = "Flush Checkpoint."] pub struct FlushCheckpoint {
    #[doc = "Sequence."] pub sequence: u64,
    #[doc = "Leaf hash."] pub leaf_hash: Digest,
    #[doc = "Ledger root."] pub ledger_root: Digest,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
    #[doc = "Monotonic ms."] pub monotonic_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Checkpoint Verification."] pub enum CheckpointVerification {
    #[doc = "Match."] Match,
    #[doc = "Recoverable."] Recoverable { #[doc = "Mismatches."] mismatches: u32, #[doc = "Threshold."] threshold: u32 },
    #[doc = "Drift."] Drift { #[doc = "Mismatches."] mismatches: u32 },
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Operation Timeout."] OperationTimeout {
        #[doc = "Chain id."] chain_id: String,
        #[doc = "Operation."] operation: String,
        #[doc = "Budget ms."] budget_ms: u64,
        #[doc = "Elapsed ms."] elapsed_ms: u64,
        #[doc = "Wall clock ms."] wall_clock_ms: u64,
        #[doc = "Monotonic ms."] monotonic_ms: u64,
    },
    #[doc = "Flush Checkpoint."] FlushCheckpoint {
        #[doc = "Chain id."] chain_id: String,
        #[doc = "Component."] component: String,
        #[doc = "Checkpoint."] checkpoint: FlushCheckpoint,
    },
    #[doc = "Adapter Flushed."] AdapterFlushed {
        #[doc = "Chain id."] chain_id: String,
        #[doc = "Component."] component: String,
        #[doc = "Ledger root hex."] ledger_root_hex: String,
        #[doc = "Wall clock ms."] wall_clock_ms: u64,
        #[doc = "Monotonic ms."] monotonic_ms: u64,
    },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), AdapterError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), AdapterError>;
}

#[derive(Clone, Debug)]
#[doc = "Health."] pub struct Health {
    #[doc = "Ok."] pub ok: bool,
    #[doc = "Error."] pub error: Option<&'static str>,
}
#[derive(Clone, Debug)]
#[doc = "Adapter Status."] pub struct AdapterStatus {
    #[doc = "Component."] pub component: String,
    #[doc = "Chain id."] pub chain_id: String,
    #[doc = "Symbol."] pub symbol: String,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Terminated."] pub terminated: bool,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Latency budget ms."] pub latency_budget_ms: u64,
    #[doc = "Flush ledger root hex."] pub flush_ledger_root_hex: String,
    #[doc = "Flush checkpoints."] pub flush_checkpoints: u64,
    #[doc = "Recent checkpoint monotonic ms."] pub recent_checkpoint_monotonic_ms: Vec<u64>,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
    #[doc = "Monotonic ms."] pub monotonic_ms: u64,
}

struct State {
    shutting_down: bool,
    terminated: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), AdapterError>>,
    ledger_root: Digest,
    checkpoints: VecDeque<FlushCheckpoint>,
    checkpoint_count: u64,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
}

#[doc = "Chain Execution Adapter."] pub struct ChainExecutionAdapter<H: CryptographicHasher, J: Journal> {
    component: String,
    config: AdapterConfig,
    hasher: Arc<H>,
    journal: Arc<J>,
    state: Mutex<State>,
    flush_cv: Condvar,
    started: Instant,
}

impl<H: CryptographicHasher, J: Journal> ChainExecutionAdapter<H, J> {
    #[doc = "New."] pub fn new(
        component: impl Into<String>,
        config: AdapterConfig,
        hasher: Arc<H>,
        journal: Arc<J>,
    ) -> Result<Self, AdapterError> {
        let config = config.validate()?;
        let component = validate_identifier(&component.into(), config.max_identifier_len)?;
        Ok(Self {
            component,
            config,
            hasher,
            journal,
            state: Mutex::new(State {
                shutting_down: false,
                terminated: false,
                flush_in_progress: false,
                flush_result: None,
                ledger_root: Digest::zero(),
                checkpoints: VecDeque::new(),
                checkpoint_count: 0,
                emergency: VecDeque::new(),
                healthy: true,
            }),
            flush_cv: Condvar::new(),
            started: Instant::now(),
        })
    }

    #[doc = "Chain id."] pub fn chain_id(&self) -> &str { &self.config.chain_id }
    #[doc = "Native symbol."] pub fn native_symbol(&self) -> &str { &self.config.native_symbol }
    #[doc = "Native decimals."] pub fn native_decimals(&self) -> u8 { self.config.native_decimals }
    #[doc = "Attributes."] pub fn attributes(&self) -> &BTreeMap<String, String> { &self.config.attributes }

    /// Runs owned work behind a latency budget. The work must periodically inspect
    /// the cancellation token. A timed-out OS thread cannot be forcibly terminated.
    pub fn with_dual_clock_guard<T, F>(
        &self,
        operation: &str,
        budget: Option<Duration>,
        work: F,
    ) -> Result<T, AdapterError>
    where
        T: Send + 'static,
        F: FnOnce(CancellationToken) -> Result<T, AdapterError> + Send + 'static,
    {
        self.ensure_operational()?;
        let operation = validate_identifier(operation, self.config.max_identifier_len)?;
        let budget = budget.unwrap_or(self.config.latency_budget);
        if budget.is_zero() || budget > self.config.latency_budget.saturating_mul(16) {
            return Err(AdapterError::invalid("operation budget is invalid"));
        }
        let token = CancellationToken::default();
        let worker_token = token.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let started = Instant::now();
        thread::Builder::new()
            .name(format!("chain-op-{}", operation.chars().take(32).collect::<String>()))
            .spawn(move || { let _ = tx.send(work(worker_token)); })
            .map_err(|error| AdapterError::new(ErrorKind::Internal, error.to_string(), true))?;
        match rx.recv_timeout(budget) {
            Ok(result) => result,
            Err(_) => {
                token.cancel();
                let error = AdapterError::timeout(&operation, budget, started.elapsed());
                let event = JournalEvent::OperationTimeout {
                    chain_id: self.config.chain_id.clone(),
                    operation,
                    budget_ms: millis(budget),
                    elapsed_ms: millis(started.elapsed()),
                    wall_clock_ms: unix_ms(),
                    monotonic_ms: millis(self.started.elapsed()),
                };
                let _ = self.journal_or_buffer(event);
                Err(error)
            }
        }
    }

    #[doc = "Health."] pub fn health(&self) -> Health {
        match self.state.lock() {
            Ok(state) if state.terminated => Health { ok: false, error: Some("terminated") },
            Ok(state) if state.shutting_down => Health { ok: false, error: Some("shutting_down") },
            Ok(state) if !state.healthy => Health { ok: false, error: Some("degraded") },
            Ok(_) => Health { ok: true, error: None },
            Err(_) => Health { ok: false, error: Some("poisoned") },
        }
    }

    #[doc = "Status."] pub fn status(&self) -> AdapterStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        AdapterStatus {
            component: self.component.clone(),
            chain_id: self.config.chain_id.clone(),
            symbol: self.config.native_symbol.clone(),
            healthy: state.healthy && !state.shutting_down && !state.terminated,
            shutting_down: state.shutting_down,
            terminated: state.terminated,
            uptime_ms: millis(self.started.elapsed()),
            latency_budget_ms: millis(self.config.latency_budget),
            flush_ledger_root_hex: state.ledger_root.to_hex(),
            flush_checkpoints: state.checkpoint_count,
            recent_checkpoint_monotonic_ms: state.checkpoints.iter()
                .map(|checkpoint| checkpoint.monotonic_ms).collect(),
            emergency_depth: state.emergency.len(),
            wall_clock_ms: unix_ms(),
            monotonic_ms: millis(self.started.elapsed()),
        }
    }

    /// Performs one terminal flush. Concurrent callers wait for and receive the
    /// same result. `on_flush` must release concrete resources and return a stable
    /// deterministic state payload for the cryptographic ledger.
    pub fn flush<F>(&self, on_flush: F) -> Result<(), AdapterError>
    where
        F: FnOnce(CancellationToken) -> Result<FlushPayload, AdapterError> + Send + 'static,
    {
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.terminated { return state.flush_result.clone().unwrap_or(Ok(())); }
            while state.flush_in_progress {
                state = self.flush_cv.wait(state).map_err(poison)?;
                if let Some(result) = &state.flush_result { return result.clone(); }
            }
            state.shutting_down = true;
            state.flush_in_progress = true;
        }

        let result = (|| {
            let payload = self.run_flush_operation(on_flush)?;
            payload.validate()?;
            let checkpoint = self.build_checkpoint(&payload)?;
            self.journal_or_buffer(JournalEvent::FlushCheckpoint {
                chain_id: self.config.chain_id.clone(),
                component: self.component.clone(),
                checkpoint: checkpoint.clone(),
            })?;
            {
                let mut state = self.state.lock().map_err(poison)?;
                state.ledger_root = checkpoint.ledger_root.clone();
                state.checkpoint_count = checkpoint.sequence;
                if state.checkpoints.len() == self.config.checkpoint_capacity {
                    state.checkpoints.pop_front();
                }
                state.checkpoints.push_back(checkpoint);
            }
            self.persist_emergency()?;
            let root = self.state.lock().map_err(poison)?.ledger_root.to_hex();
            self.journal.log(&JournalEvent::AdapterFlushed {
                chain_id: self.config.chain_id.clone(),
                component: self.component.clone(),
                ledger_root_hex: root,
                wall_clock_ms: unix_ms(),
                monotonic_ms: millis(self.started.elapsed()),
            }, self.config.journal_timeout)
        })();

        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        state.terminated = result.is_ok();
        state.healthy = result.is_ok();
        state.flush_result = Some(result.clone());
        // Shutdown is terminal even when persistence fails.
        state.shutting_down = true;
        self.flush_cv.notify_all();
        result
    }

    #[doc = "Verify checkpoint."] pub fn verify_checkpoint(
        &self,
        expected_root: &Digest,
        recent_mismatches: u32,
        recovery_threshold: u32,
    ) -> CheckpointVerification {
        let matches = self.state.lock().map(|state| state.ledger_root == *expected_root).unwrap_or(false);
        if matches { return CheckpointVerification::Match; }
        let mismatches = recent_mismatches.saturating_add(1);
        if mismatches <= recovery_threshold {
            CheckpointVerification::Recoverable { mismatches, threshold: recovery_threshold }
        } else {
            CheckpointVerification::Drift { mismatches }
        }
    }

    #[doc = "Persist emergency."] pub fn persist_emergency(&self) -> Result<usize, AdapterError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(0); }
        self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?;
        let mut state = self.state.lock().map_err(poison)?;
        for _ in 0..batch.len().min(state.emergency.len()) { state.emergency.pop_front(); }
        Ok(batch.len())
    }

    fn run_flush_operation<F>(&self, on_flush: F) -> Result<FlushPayload, AdapterError>
    where
        F: FnOnce(CancellationToken) -> Result<FlushPayload, AdapterError> + Send + 'static,
    {
        let token = CancellationToken::default();
        let worker_token = token.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || { let _ = tx.send(on_flush(worker_token)); });
        match rx.recv_timeout(self.config.flush_timeout) {
            Ok(result) => result,
            Err(_) => {
                token.cancel();
                Err(AdapterError::timeout("flush", self.config.flush_timeout, self.config.flush_timeout))
            }
        }
    }

    fn build_checkpoint(&self, payload: &FlushPayload) -> Result<FlushCheckpoint, AdapterError> {
        let (previous, sequence) = {
            let state = self.state.lock().map_err(poison)?;
            (state.ledger_root.clone(), state.checkpoint_count.saturating_add(1))
        };
        let mut leaf_data = Vec::with_capacity(
            self.config.chain_id.len() + self.component.len() + payload.deterministic_state.len() + 32,
        );
        append_length_prefixed(&mut leaf_data, b"flush")?;
        append_length_prefixed(&mut leaf_data, self.config.chain_id.as_bytes())?;
        append_length_prefixed(&mut leaf_data, self.component.as_bytes())?;
        append_length_prefixed(&mut leaf_data, &payload.deterministic_state)?;
        leaf_data.extend_from_slice(&sequence.to_le_bytes());
        let leaf_hash = self.hasher.digest(&leaf_data)?;
        let mut fold = Vec::with_capacity(64);
        fold.extend_from_slice(previous.as_bytes());
        fold.extend_from_slice(leaf_hash.as_bytes());
        let ledger_root = self.hasher.digest(&fold)?;
        Ok(FlushCheckpoint {
            sequence,
            leaf_hash,
            ledger_root,
            wall_clock_ms: unix_ms(),
            monotonic_ms: millis(self.started.elapsed()),
        })
    }

    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), AdapterError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(AdapterError::new(ErrorKind::Capacity,
                        "emergency journal full; further operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }

    fn ensure_operational(&self) -> Result<(), AdapterError> {
        let state = self.state.lock().map_err(poison)?;
        if state.terminated {
            Err(AdapterError::new(ErrorKind::Terminated, "adapter is terminated", false))
        } else if state.shutting_down {
            Err(AdapterError::new(ErrorKind::ShuttingDown, "adapter is shutting down", false))
        } else {
            Ok(())
        }
    }
}

/// The fail-closed interface concrete adapters implement. Default methods return a
/// typed `NotImplemented` error instead of silently continuing.
pub trait ChainExecutionOperations: Send + Sync {
    #[doc = "Address."] type Address;
    #[doc = "Transaction Request."] type TransactionRequest;
    #[doc = "Transaction."] type Transaction;
    #[doc = "Status Query."] type StatusQuery;
    #[doc = "Status."] type Status;
    #[doc = "Fee Params."] type FeeParams;
    #[doc = "Fee Estimate."] type FeeEstimate;
    #[doc = "Mev Context."] type MevContext;
    #[doc = "Mev Strategy."] type MevStrategy;
    #[doc = "Mempool Config."] type MempoolConfig;
    #[doc = "Bundle Options."] type BundleOptions;
    #[doc = "Bundle Receipt."] type BundleReceipt;
    #[doc = "Hop."] type Hop;
    #[doc = "Hop Context."] type HopContext;
    #[doc = "Hop Receipt."] type HopReceipt;

    #[doc = "Normalize address."] fn normalize_address(&self, _address: &str, _deadline: Duration)
        -> Result<Option<Self::Address>, AdapterError>
    { Err(AdapterError::not_implemented("normalize_address")) }

    #[doc = "Build transaction."] fn build_transaction(&self, _request: Self::TransactionRequest, _deadline: Duration)
        -> Result<Self::Transaction, AdapterError>
    { Err(AdapterError::not_implemented("build_transaction")) }

    #[doc = "Validate transaction."] fn validate_transaction(&self, _transaction: &Self::Transaction, _deadline: Duration)
        -> Result<(), AdapterError>
    { Err(AdapterError::not_implemented("validate_transaction")) }

    #[doc = "Broadcast transaction."] fn broadcast_transaction(&self, _transaction: Self::Transaction, _deadline: Duration)
        -> Result<String, AdapterError>
    { Err(AdapterError::not_implemented("broadcast_transaction")) }

    #[doc = "Get status."] fn get_status(&self, _query: Self::StatusQuery, _deadline: Duration)
        -> Result<Self::Status, AdapterError>
    { Err(AdapterError::not_implemented("get_status")) }

    #[doc = "Estimate fee."] fn estimate_fee(&self, _params: Self::FeeParams, _deadline: Duration)
        -> Result<Self::FeeEstimate, AdapterError>
    { Err(AdapterError::not_implemented("estimate_fee")) }

    #[doc = "Get price fallback."] fn get_price_fallback(&self) -> Result<u128, AdapterError> {
        Err(AdapterError::not_implemented("get_price_fallback"))
    }

    #[doc = "Get mev strategy."] fn get_mev_strategy(&self, _asset: &str, _context: Self::MevContext, _deadline: Duration)
        -> Result<Self::MevStrategy, AdapterError>
    { Err(AdapterError::not_implemented("get_mev_strategy")) }

    #[doc = "Get mempool config."] fn get_mempool_config(&self) -> Result<Self::MempoolConfig, AdapterError> {
        Err(AdapterError::not_implemented("get_mempool_config"))
    }

    #[doc = "Send bundle."] fn send_bundle(&self, _transactions: Vec<Self::Transaction>, _options: Self::BundleOptions,
        _deadline: Duration) -> Result<Self::BundleReceipt, AdapterError>
    { Err(AdapterError::not_implemented("send_bundle")) }

    #[doc = "Execute hop."] fn execute_hop(&self, _hop: Self::Hop, _context: Self::HopContext, _deadline: Duration)
        -> Result<Self::HopReceipt, AdapterError>
    { Err(AdapterError::not_implemented("execute_hop")) }
}

fn append_length_prefixed(output: &mut Vec<u8>, value: &[u8]) -> Result<(), AdapterError> {
    let length = u32::try_from(value.len()).map_err(|_| {
        AdapterError::new(ErrorKind::Capacity, "checkpoint field exceeds u32 length", false)
    })?;
    output.extend_from_slice(&length.to_le_bytes());
    output.extend_from_slice(value);
    Ok(())
}
fn validate_identifier(value: &str, max: usize) -> Result<String, AdapterError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(AdapterError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> AdapterError {
    AdapterError::new(ErrorKind::Poisoned, "adapter state lock poisoned", false)
}
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)
}
