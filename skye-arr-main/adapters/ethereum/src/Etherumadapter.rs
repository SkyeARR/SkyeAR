//! Hardened Rust rewrite of `infra/adapters/ethereum/EthereumAdapter.js` v1.1.
//!
//! Intended behavior
//! -----------------
//! Provides Ethereum identity and address normalization, EIP-1559-style fee estimates,
//! private-routing metadata, execution and mempool profiles, max-hold exposure tracking,
//! health/status reporting, journal-first evidence, and terminal idempotent shutdown.
//! Transaction execution remains fail-closed until a concrete executor is injected.
//!
//! Runtime characteristics
//! -----------------------
//! Address normalization, cached fee lookup, status, and exposure registration are
//! expected O(1). Hold-covenant enforcement is O(H), where H is bounded by
//! `hold_capacity`. RPC and journal latency are dependency-dependent and bounded by
//! configuration. Memory is O(H + U + E), where U is bounded fee-cache entries and E
//! is the bounded emergency-journal queue.
//!
//! Hardening corrections
//! ---------------------
//! The source called fee estimation a possible exposure increase and opened a hold
//! covenant on every estimate. This rewrite separates fee estimation from explicit
//! exposure registration. A covenant breach invokes an injected unwind executor rather
//! than merely flushing the adapter. Address handling is delegated to a network-aware
//! codec, because lowercasing alone does not validate checksum or chain context. RPC
//! responses, fee caps, hold IDs, timestamps, and cache cardinality are validated.
//! Stale fee fallback is bounded, endpoint credentials are not stored here, journal
//! failures are retained in a bounded queue, and shutdown is terminal/idempotent.
//!
//! Posture: Ethereum identity, address checks, and fee estimates. It does not broadcast unless an injected executor is called, and skye does not inject one. The historical file name stays.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "1.1-rust";
#[doc = "WEI PER ETH."] pub const WEI_PER_ETH: u128 = 1_000_000_000_000_000_000;

#[derive(Clone, Debug)]
#[doc = "Ethereum Config."] pub struct EthereumConfig {
    #[doc = "Rpc timeout."] pub rpc_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Fee cache ttl."] pub fee_cache_ttl: Duration,
    #[doc = "Stale fee ttl."] pub stale_fee_ttl: Duration,
    #[doc = "Max hold."] pub max_hold: Duration,
    #[doc = "Hold capacity."] pub hold_capacity: usize,
    #[doc = "Fee cache capacity."] pub fee_cache_capacity: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Max fee per gas wei."] pub max_fee_per_gas_wei: u128,
    #[doc = "Fallback base fee wei."] pub fallback_base_fee_wei: u128,
    #[doc = "Fallback priority fee wei."] pub fallback_priority_fee_wei: u128,
    #[doc = "Fallback price microusd."] pub fallback_price_microusd: u128,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for EthereumConfig {
    fn default() -> Self {
        Self {
            rpc_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
            fee_cache_ttl: Duration::from_secs(30),
            stale_fee_ttl: Duration::from_secs(120),
            max_hold: Duration::from_secs(120),
            hold_capacity: 256,
            fee_cache_capacity: 8,
            emergency_capacity: 512,
            max_fee_per_gas_wei: 1_000_000_000_000,
            fallback_base_fee_wei: 14_000_000_000,
            fallback_priority_fee_wei: 2_000_000_000,
            fallback_price_microusd: 3_000_000_000,
            max_identifier_len: 128,
        }
    }
}
impl EthereumConfig {
    fn validate(mut self) -> Result<Self, EthereumError> {
        if self.rpc_timeout.is_zero() || self.journal_timeout.is_zero()
            || self.fee_cache_ttl.is_zero() || self.stale_fee_ttl < self.fee_cache_ttl
            || self.max_hold.is_zero()
        { return Err(EthereumError::invalid("invalid timeout configuration")); }
        self.hold_capacity = self.hold_capacity.clamp(1, 100_000);
        self.fee_cache_capacity = self.fee_cache_capacity.clamp(1, 64);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 1_024);
        if self.max_fee_per_gas_wei == 0 || self.fallback_base_fee_wei == 0
            || self.fallback_priority_fee_wei == 0 || self.fallback_price_microusd == 0
        { return Err(EthereumError::invalid("fee and price fallbacks must be positive")); }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Invalid Address."] InvalidAddress, #[doc = "Unsupported."] Unsupported, #[doc = "Rpc."] Rpc, #[doc = "Timeout."] Timeout, #[doc = "Persistence."] Persistence,
    #[doc = "Capacity."] Capacity, #[doc = "Hold Breach."] HoldBreach, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned, #[doc = "Arithmetic."] Arithmetic,
}
#[derive(Clone, Debug)]
#[doc = "Ethereum Error."] pub struct EthereumError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl EthereumError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for EthereumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for EthereumError {}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Ethereum Address."] pub struct EthereumAddress(String);
impl EthereumAddress { #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 } }

#[doc = "Contract for address codec."] pub trait AddressCodec: Send + Sync + 'static {
    /// Validates network/address syntax and returns a canonical representation.
    fn normalize(&self, value: &str) -> Result<EthereumAddress, EthereumError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[doc = "Urgency."] pub enum Urgency { #[doc = "Low."] Low, #[doc = "Normal."] Normal, #[doc = "High."] High, #[doc = "Urgent."] Urgent }
impl Urgency {
    fn multiplier(self) -> u128 {
        match self { Self::Low => 1, Self::Normal => 2, Self::High => 3, Self::Urgent => 5 }
    }
}
#[derive(Clone, Debug)]
#[doc = "Fee Estimate."] pub struct FeeEstimate {
    #[doc = "Max fee per gas wei."] pub max_fee_per_gas_wei: u128,
    #[doc = "Max priority fee per gas wei."] pub max_priority_fee_per_gas_wei: u128,
    #[doc = "Base fee per gas wei."] pub base_fee_per_gas_wei: u128,
    #[doc = "Source."] pub source: &'static str,
    #[doc = "Stale."] pub stale: bool,
}
#[derive(Clone, Debug)]
#[doc = "Rpc Fee Data."] pub struct RpcFeeData { #[doc = "Base fee per gas wei."] pub base_fee_per_gas_wei: u128 }
#[doc = "Contract for ethereum rpc."] pub trait EthereumRpc: Send + Sync + 'static {
    #[doc = "Latest fee data."] fn latest_fee_data(&self, timeout: Duration) -> Result<RpcFeeData, EthereumError>;
    #[doc = "Health."] fn health(&self, timeout: Duration) -> Result<(), EthereumError>;
}

#[derive(Clone, Debug)]
#[doc = "Execution Profile."] pub struct ExecutionProfile {
    #[doc = "Max hold sec."] pub max_hold_sec: u64,
    #[doc = "Slippage bps."] pub slippage_bps: u16,
    #[doc = "Explore size wei."] pub explore_size_wei: u128,
    #[doc = "Latency tax millionths."] pub latency_tax_millionths: u32,
    #[doc = "Max escalation steps."] pub max_escalation_steps: u8,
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
#[doc = "Unwind Reason."] pub enum UnwindReason { #[doc = "Max Hold Exceeded."] MaxHoldExceeded }
#[derive(Clone, Debug)]
#[doc = "Exposure."] pub struct Exposure {
    #[doc = "Id."] pub id: String,
    #[doc = "Asset."] pub asset: EthereumAddress,
    #[doc = "Opened wall ms."] pub opened_wall_ms: u64,
    opened_mono: Instant,
}
#[doc = "Contract for forced unwind executor."] pub trait ForcedUnwindExecutor: Send + Sync + 'static {
    #[doc = "Force unwind."] fn force_unwind(&self, exposure: &Exposure, reason: UnwindReason, timeout: Duration)
        -> Result<(), EthereumError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Version."] version: &'static str, #[doc = "Max hold sec."] max_hold_sec: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Exposure Opened."] ExposureOpened { #[doc = "Id."] id: String, #[doc = "Asset."] asset: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Exposure Closed."] ExposureClosed { #[doc = "Id."] id: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Hold Breach."] HoldBreach { #[doc = "Id."] id: String, #[doc = "Asset."] asset: String, #[doc = "Age ms."] age_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Unwind Completed."] UnwindCompleted { #[doc = "Id."] id: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flush."] Flush { #[doc = "Open exposures."] open_exposures: usize, #[doc = "Emergency depth."] emergency_depth: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), EthereumError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), EthereumError>;
}

#[derive(Clone, Debug)]
#[doc = "Adapter Status."] pub struct AdapterStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Chain."] pub chain: &'static str,
    #[doc = "Native symbol."] pub native_symbol: &'static str,
    #[doc = "Max hold sec."] pub max_hold_sec: u64,
    #[doc = "Private routing."] pub private_routing: bool,
    #[doc = "Open exposures."] pub open_exposures: usize,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
    #[doc = "Monotonic ms."] pub monotonic_ms: u64,
}

#[derive(Clone)]
struct FeeCacheEntry { value: FeeEstimate, written: Instant }
struct State {
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    fee_cache: HashMap<Urgency, FeeCacheEntry>,
    exposures: VecDeque<Exposure>,
    emergency: VecDeque<JournalEvent>,
}

#[doc = "Ethereum Adapter."] pub struct EthereumAdapter<R, A, U, J>
where
    R: EthereumRpc,
    A: AddressCodec,
    U: ForcedUnwindExecutor,
    J: Journal,
{
    rpc: Arc<R>, addresses: Arc<A>, unwind: Arc<U>, journal: Arc<J>,
    config: EthereumConfig, profile: ExecutionProfile,
    state: Mutex<State>, flush_cv: Condvar, started: Instant,
}

impl<R, A, U, J> EthereumAdapter<R, A, U, J>
where
    R: EthereumRpc, A: AddressCodec, U: ForcedUnwindExecutor, J: Journal,
{
    #[doc = "New."] pub fn new(rpc: Arc<R>, addresses: Arc<A>, unwind: Arc<U>, journal: Arc<J>,
        config: EthereumConfig, explore_size_wei: u128) -> Result<Self, EthereumError>
    {
        let config = config.validate()?;
        let adapter = Self {
            rpc, addresses, unwind, journal,
            profile: ExecutionProfile { max_hold_sec: config.max_hold.as_secs(),
                slippage_bps: 30, explore_size_wei, latency_tax_millionths: 1_500,
                max_escalation_steps: 4 },
            config,
            state: Mutex::new(State { healthy: true, shutting_down: false,
                flush_in_progress: false, flushed: false, fee_cache: HashMap::new(),
                exposures: VecDeque::new(), emergency: VecDeque::new() }),
            flush_cv: Condvar::new(), started: Instant::now(),
        };
        adapter.journal_first(JournalEvent::Initialized { version: SCHEMA_VERSION,
            max_hold_sec: adapter.profile.max_hold_sec, wall_ms: unix_ms(),
            mono_ms: millis(adapter.started.elapsed()) })?;
        Ok(adapter)
    }

    #[doc = "Chain id."] pub fn chain_id(&self) -> &'static str { "ethereum" }
    #[doc = "Native symbol."] pub fn native_symbol(&self) -> &'static str { "ETH" }
    #[doc = "Native decimals."] pub fn native_decimals(&self) -> u8 { 18 }
    #[doc = "Normalize address."] pub fn normalize_address(&self, value: Option<&str>)
        -> Result<Option<EthereumAddress>, EthereumError>
    {
        let Some(value) = value else { return Ok(None) };
        let value = value.trim();
        if value.is_empty() { return Ok(None); }
        self.addresses.normalize(value).map(Some)
    }
    #[doc = "Execution profile."] pub fn execution_profile(&self) -> &ExecutionProfile { &self.profile }
    #[doc = "Mev strategy."] pub fn mev_strategy(&self) -> MevStrategy {
        MevStrategy { strategy: "flashbots_bundle", tip_native_wei: 0,
            fragment_threshold_wei: 5 * WEI_PER_ETH,
            pressure_multiplier_milli: 1_000, routing_preference: "PRIVATE" }
    }
    #[doc = "Mempool config."] pub fn mempool_config(&self) -> MempoolConfig {
        MempoolConfig { kind: "evm", websocket_capable: true,
            block_time_ms: 12_000, private_routing: true }
    }
    #[doc = "Price fallback microusd."] pub fn price_fallback_microusd(&self) -> u128 { self.config.fallback_price_microusd }

    #[doc = "Estimate fee."] pub fn estimate_fee(&self, urgency: Urgency) -> FeeEstimate {
        let cached = self.state.lock().ok().and_then(|state| state.fee_cache.get(&urgency).cloned());
        if let Some(entry) = &cached {
            if entry.written.elapsed() <= self.config.fee_cache_ttl { return entry.value.clone(); }
        }
        match self.rpc.latest_fee_data(self.config.rpc_timeout) {
            Ok(data) if data.base_fee_per_gas_wei > 0 => {
                let priority = self.config.fallback_priority_fee_wei
                    .checked_mul(urgency.multiplier()).unwrap_or(self.config.max_fee_per_gas_wei)
                    .min(self.config.max_fee_per_gas_wei);
                let max_fee = data.base_fee_per_gas_wei.checked_mul(2)
                    .and_then(|value| value.checked_add(priority))
                    .unwrap_or(self.config.max_fee_per_gas_wei)
                    .min(self.config.max_fee_per_gas_wei);
                let value = FeeEstimate { max_fee_per_gas_wei: max_fee,
                    max_priority_fee_per_gas_wei: priority.min(max_fee),
                    base_fee_per_gas_wei: data.base_fee_per_gas_wei,
                    source: "rpc", stale: false };
                if let Ok(mut state) = self.state.lock() {
                    if state.fee_cache.len() >= self.config.fee_cache_capacity {
                        if let Some(key) = state.fee_cache.keys().next().copied() { state.fee_cache.remove(&key); }
                    }
                    state.fee_cache.insert(urgency, FeeCacheEntry { value: value.clone(), written: Instant::now() });
                }
                value
            }
            _ => {
                if let Some(entry) = cached {
                    if entry.written.elapsed() <= self.config.stale_fee_ttl {
                        let mut value = entry.value; value.source = "stale-cache"; value.stale = true; return value;
                    }
                }
                let priority = self.config.fallback_priority_fee_wei
                    .checked_mul(urgency.multiplier()).unwrap_or(self.config.max_fee_per_gas_wei);
                FeeEstimate { max_fee_per_gas_wei: self.config.fallback_base_fee_wei
                        .saturating_mul(2).saturating_add(priority).min(self.config.max_fee_per_gas_wei),
                    max_priority_fee_per_gas_wei: priority.min(self.config.max_fee_per_gas_wei),
                    base_fee_per_gas_wei: self.config.fallback_base_fee_wei,
                    source: "fallback", stale: false }
            }
        }
    }

    #[doc = "Register exposure."] pub fn register_exposure(&self, id: &str, asset: EthereumAddress) -> Result<(), EthereumError> {
        self.ensure_running()?;
        validate_identifier(id, self.config.max_identifier_len)?;
        self.enforce_hold_covenant()?;
        let mut state = self.state.lock().map_err(poison)?;
        if state.exposures.len() >= self.config.hold_capacity {
            return Err(EthereumError::new(ErrorKind::Capacity, "exposure capacity reached", false));
        }
        if state.exposures.iter().any(|value| value.id == id) {
            return Err(EthereumError::invalid("duplicate exposure id"));
        }
        let exposure = Exposure { id: id.to_owned(), asset: asset.clone(),
            opened_wall_ms: unix_ms(), opened_mono: Instant::now() };
        state.exposures.push_back(exposure);
        drop(state);
        self.journal_first(JournalEvent::ExposureOpened { id: id.to_owned(),
            asset: asset.as_str().to_owned(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })
    }

    #[doc = "Close exposure."] pub fn close_exposure(&self, id: &str) -> Result<bool, EthereumError> {
        validate_identifier(id, self.config.max_identifier_len)?;
        let removed = {
            let mut state = self.state.lock().map_err(poison)?;
            if let Some(index) = state.exposures.iter().position(|value| value.id == id) {
                state.exposures.remove(index); true
            } else { false }
        };
        if removed {
            self.journal_first(JournalEvent::ExposureClosed { id: id.to_owned(),
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        }
        Ok(removed)
    }

    #[doc = "Enforce hold covenant."] pub fn enforce_hold_covenant(&self) -> Result<usize, EthereumError> {
        let breached: Vec<_> = {
            let state = self.state.lock().map_err(poison)?;
            state.exposures.iter().filter(|value| value.opened_mono.elapsed() > self.config.max_hold)
                .cloned().collect()
        };
        for exposure in &breached {
            let age = exposure.opened_mono.elapsed();
            self.journal_first(JournalEvent::HoldBreach { id: exposure.id.clone(),
                asset: exposure.asset.as_str().to_owned(), age_ms: millis(age),
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
            self.unwind.force_unwind(exposure, UnwindReason::MaxHoldExceeded, self.config.rpc_timeout)?;
            self.close_exposure(&exposure.id)?;
            self.journal_first(JournalEvent::UnwindCompleted { id: exposure.id.clone(),
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        }
        Ok(breached.len())
    }

    #[doc = "Execute psbt order."] pub fn execute_psbt_order(&self) -> Result<(), EthereumError> {
        Err(EthereumError::new(ErrorKind::Unsupported, "PSBT is not an Ethereum transaction format", false))
    }
    #[doc = "Execute versioned transaction."] pub fn execute_versioned_transaction(&self) -> Result<(), EthereumError> {
        Err(EthereumError::new(ErrorKind::Unsupported, "Solana versioned transactions are unsupported", false))
    }
    #[doc = "Execute swap."] pub fn execute_swap(&self) -> Result<(), EthereumError> {
        Err(EthereumError::new(ErrorKind::Unsupported,
            "swap execution requires an injected EVM executor", false))
    }

    #[doc = "Status."] pub fn status(&self) -> AdapterStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        AdapterStatus { component: "EthereumAdapter", version: SCHEMA_VERSION,
            healthy: state.healthy && !state.shutting_down,
            chain: "ethereum", native_symbol: "ETH",
            max_hold_sec: self.config.max_hold.as_secs(), private_routing: true,
            open_exposures: state.exposures.len(), emergency_depth: state.emergency.len(),
            shutting_down: state.shutting_down, uptime_ms: millis(self.started.elapsed()),
            wall_clock_ms: unix_ms(), monotonic_ms: millis(self.started.elapsed()) }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), EthereumError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.flush_in_progress && !state.flushed {
                state = self.flush_cv.wait(state).map_err(poison)?;
            }
            if state.flushed { return Ok(()); }
            state.shutting_down = true; state.flush_in_progress = true;
        }
        let (batch, exposures) = {
            let state = self.state.lock().map_err(poison)?;
            (state.emergency.iter().cloned().collect::<Vec<_>>(), state.exposures.len())
        };
        let result = if batch.is_empty() { Ok(()) } else {
            self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)
        }.and_then(|_| self.journal.log(&JournalEvent::Flush { open_exposures: exposures,
            emergency_depth: batch.len(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.config.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.emergency.clear(); state.flushed = true; }
        else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), EthereumError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(EthereumError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), EthereumError> {
        let state = self.state.lock().map_err(poison)?;
        if state.shutting_down {
            Err(EthereumError::new(ErrorKind::ShuttingDown, "adapter is shut down", false))
        } else { Ok(()) }
    }
}

fn validate_identifier(value: &str, max: usize) -> Result<(), EthereumError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(EthereumError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(()) }
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> EthereumError {
    EthereumError::new(ErrorKind::Poisoned, "Ethereum adapter lock poisoned", false)
}
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)
}
