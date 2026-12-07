//! Hardened Rust rewrite of `core/reputation.js` v2.4.
//!
//! Maintains bounded, chain-normalized wallet reputation scores. Every accepted
//! update is journaled before it becomes visible and then persisted atomically as a
//! complete snapshot. Updates are idempotent, score bounds are enforced, eviction is
//! deterministic, loaded state is validated, and shutdown is terminal/idempotent.
//!
//! Complexity: score lookup/update is expected O(1). Eviction is O(W), where W is
//! bounded by `max_wallets`. Snapshot persistence is O(W). Memory is O(W + I + E),
//! where I and E are bounded idempotency and emergency-journal capacities.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: &str = "2.4-rust";
pub const SCORE_SCALE: i32 = 1_000_000;

#[derive(Clone, Debug)]
pub struct ReputationConfig {
    pub max_wallets: usize,
    pub idempotency_capacity: usize,
    pub emergency_capacity: usize,
    pub smart_money_threshold: i32,
    pub threat_threshold: i32,
    pub min_score: i32,
    pub max_score: i32,
    pub journal_timeout: Duration,
    pub persistence_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for ReputationConfig {
    fn default() -> Self {
        Self {
            max_wallets: 10_000,
            idempotency_capacity: 2_000,
            emergency_capacity: 512,
            smart_money_threshold: 700_000,
            threat_threshold: -400_000,
            min_score: -SCORE_SCALE,
            max_score: SCORE_SCALE,
            journal_timeout: Duration::from_secs(2),
            persistence_timeout: Duration::from_secs(5),
            max_identifier_len: 256,
        }
    }
}
impl ReputationConfig {
    fn validate(mut self) -> Result<Self, ReputationError> {
        self.max_wallets = self.max_wallets.clamp(1, 1_000_000);
        self.idempotency_capacity = self.idempotency_capacity.clamp(1, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        if self.journal_timeout.is_zero() || self.persistence_timeout.is_zero()
            || self.min_score >= self.max_score
            || self.threat_threshold < self.min_score
            || self.smart_money_threshold > self.max_score
            || self.threat_threshold >= self.smart_money_threshold
        {
            return Err(ReputationError::invalid("invalid reputation configuration"));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput,
    Address,
    Persistence,
    Capacity,
    Conflict,
    ShuttingDown,
    Poisoned,
}
#[derive(Clone, Debug)]
pub struct ReputationError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
}
impl ReputationError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for ReputationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for ReputationError {}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct WalletAddress(String);
impl WalletAddress { pub fn as_str(&self) -> &str { &self.0 } }

pub trait AddressNormalizer: Send + Sync + 'static {
    fn normalize(&self, address: &str) -> Result<WalletAddress, ReputationError>;
    fn native_symbol(&self) -> Result<String, ReputationError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Classification { SmartMoney, Neutral, Threat }
#[derive(Clone, Debug)]
pub struct ReputationRecord {
    pub address: WalletAddress,
    pub score_micros: i32,
    pub activity: u64,
    pub last_seen_wall_ms: u64,
    pub classification: Classification,
}
#[derive(Clone, Debug)]
pub struct StoredRecord {
    pub address: String,
    pub score_micros: i32,
    pub activity: u64,
    pub last_seen_wall_ms: u64,
    pub lru_sequence: u64,
}
#[derive(Clone, Debug)]
pub struct ReputationSnapshot {
    pub version: &'static str,
    pub native_symbol: String,
    pub records: Vec<StoredRecord>,
    pub total_recorded: u64,
    pub total_evicted: u64,
    pub next_lru_sequence: u64,
    pub saved_wall_ms: u64,
}
pub trait StateStore: Send + Sync + 'static {
    fn load_primary_or_backup(&self, timeout: Duration)
        -> Result<Option<ReputationSnapshot>, ReputationError>;
    /// Must atomically persist the complete snapshot before returning success.
    fn save_atomic(&self, snapshot: &ReputationSnapshot, timeout: Duration)
        -> Result<(), ReputationError>;
}

#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { native_symbol: String, tracked_wallets: usize, wall_ms: u64 },
    ScoreUpdated {
        address: String,
        previous_score_micros: i32,
        delta_micros: i32,
        new_score_micros: i32,
        reason: String,
        correlation_id: String,
        wall_ms: u64,
    },
    Flushed {
        tracked_wallets: usize,
        total_recorded: u64,
        total_evicted: u64,
        uptime_ms: u64,
        wall_ms: u64,
    },
}
pub trait Journal: Send + Sync + 'static {
    fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ReputationError>;
    fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), ReputationError>;
}

#[derive(Clone, Debug)]
pub struct RecordActivity {
    pub address: String,
    pub delta_micros: i32,
    pub reason: String,
    pub idempotency_key: Option<String>,
    pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
pub enum RecordOutcome {
    Applied(ReputationRecord),
    Duplicate,
}
#[derive(Clone, Debug)]
pub struct ReputationStats {
    pub tracked_wallets: usize,
    pub max_tracked_wallets: usize,
    pub total_recorded: u64,
    pub total_evicted: u64,
    pub native_symbol: String,
}
#[derive(Clone, Debug)]
pub struct ReputationStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub tracked_wallets: usize,
    pub emergency_depth: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

#[derive(Clone)]
struct Entry {
    score_micros: i32,
    activity: u64,
    last_seen_wall_ms: u64,
    lru_sequence: u64,
}
struct State {
    scores: HashMap<WalletAddress, Entry>,
    idempotency_set: HashSet<String>,
    idempotency_order: VecDeque<String>,
    emergency: VecDeque<JournalEvent>,
    native_symbol: String,
    total_recorded: u64,
    total_evicted: u64,
    next_lru_sequence: u64,
    next_correlation_sequence: u64,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
}

pub struct ReputationEngine<N, S, J>
where N: AddressNormalizer, S: StateStore, J: Journal
{
    normalizer: Arc<N>,
    store: Arc<S>,
    journal: Arc<J>,
    config: ReputationConfig,
    state: Mutex<State>,
    flush_cv: Condvar,
    started: Instant,
}

impl<N, S, J> ReputationEngine<N, S, J>
where N: AddressNormalizer, S: StateStore, J: Journal
{
    pub fn new(normalizer: Arc<N>, store: Arc<S>, journal: Arc<J>,
        config: ReputationConfig) -> Result<Self, ReputationError>
    {
        let config = config.validate()?;
        let native_symbol = validated_identifier(&normalizer.native_symbol()?, 32)?;
        let mut state = State {
            scores: HashMap::new(),
            idempotency_set: HashSet::new(),
            idempotency_order: VecDeque::new(),
            emergency: VecDeque::new(),
            native_symbol,
            total_recorded: 0,
            total_evicted: 0,
            next_lru_sequence: 0,
            next_correlation_sequence: 0,
            healthy: true,
            shutting_down: false,
            flush_in_progress: false,
            flushed: false,
        };
        if let Some(snapshot) = store.load_primary_or_backup(config.persistence_timeout)? {
            restore_snapshot(&mut state, snapshot, &config, normalizer.as_ref())?;
        }
        let engine = Self { normalizer, store, journal, config,
            state: Mutex::new(state), flush_cv: Condvar::new(), started: Instant::now() };
        let tracked = engine.state.lock().map_err(poison)?.scores.len();
        let event = JournalEvent::Initialized { native_symbol: engine.state.lock().map_err(poison)?.native_symbol.clone(),
            tracked_wallets: tracked, wall_ms: unix_ms() };
        engine.journal_or_buffer(event)?;
        Ok(engine)
    }

    pub fn record_activity(&self, request: RecordActivity)
        -> Result<RecordOutcome, ReputationError>
    {
        self.ensure_running()?;
        let address = self.normalizer.normalize(request.address.trim())?;
        validate_address(&address, self.config.max_identifier_len)?;
        let reason = validated_identifier(&request.reason, self.config.max_identifier_len)?;
        let idempotency_key = request.idempotency_key.as_deref()
            .or(request.correlation_id.as_deref())
            .map(|value| validated_identifier(value, self.config.max_identifier_len))
            .transpose()?;

        let mut state = self.state.lock().map_err(poison)?;
        if let Some(key) = &idempotency_key {
            if state.idempotency_set.contains(key) { return Ok(RecordOutcome::Duplicate); }
        }
        let current = state.scores.get(&address).cloned().unwrap_or(Entry {
            score_micros: 0, activity: 0, last_seen_wall_ms: unix_ms(), lru_sequence: 0 });
        let new_score = current.score_micros.saturating_add(request.delta_micros)
            .clamp(self.config.min_score, self.config.max_score);
        state.next_correlation_sequence = state.next_correlation_sequence.saturating_add(1);
        let correlation_id = request.correlation_id
            .map(|value| validated_identifier(&value, self.config.max_identifier_len))
            .transpose()?
            .unwrap_or_else(|| format!("rep-{}-{}", unix_ms(), state.next_correlation_sequence));
        let event = JournalEvent::ScoreUpdated {
            address: address.as_str().to_owned(),
            previous_score_micros: current.score_micros,
            delta_micros: request.delta_micros,
            new_score_micros: new_score,
            reason,
            correlation_id,
            wall_ms: unix_ms(),
        };
        drop(state);
        self.journal_or_buffer(event)?;

        let record = {
            let mut state = self.state.lock().map_err(poison)?;
            if !state.scores.contains_key(&address) && state.scores.len() >= self.config.max_wallets {
                evict_oldest(&mut state);
            }
            state.next_lru_sequence = state.next_lru_sequence.saturating_add(1);
            let next_lru = state.next_lru_sequence;
            let entry = Entry { score_micros: new_score,
                activity: current.activity.saturating_add(1),
                last_seen_wall_ms: unix_ms(), lru_sequence: next_lru };
            state.scores.insert(address.clone(), entry.clone());
            state.total_recorded = state.total_recorded.saturating_add(1);
            if let Some(key) = idempotency_key { insert_idempotency(&mut state, key, self.config.idempotency_capacity); }
            build_record(&address, &entry, &self.config)
        };

        let snapshot = self.snapshot()?;
        if let Err(error) = self.store.save_atomic(&snapshot, self.config.persistence_timeout) {
            self.state.lock().map_err(poison)?.healthy = false;
            return Err(error);
        }
        Ok(RecordOutcome::Applied(record))
    }

    pub fn get_score_micros(&self, address: &str) -> Result<i32, ReputationError> {
        let key = self.normalizer.normalize(address)?;
        Ok(self.state.lock().map_err(poison)?.scores.get(&key)
            .map(|entry| entry.score_micros).unwrap_or(0))
    }

    pub fn get_record(&self, address: &str)
        -> Result<Option<ReputationRecord>, ReputationError>
    {
        let key = self.normalizer.normalize(address)?;
        let state = self.state.lock().map_err(poison)?;
        Ok(state.scores.get(&key).map(|entry| build_record(&key, entry, &self.config)))
    }

    pub fn stats(&self) -> ReputationStats {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ReputationStats { tracked_wallets: state.scores.len(),
            max_tracked_wallets: self.config.max_wallets,
            total_recorded: state.total_recorded,
            total_evicted: state.total_evicted,
            native_symbol: state.native_symbol.clone() }
    }

    pub fn status(&self) -> ReputationStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ReputationStatus { component: "ReputationEngine", version: SCHEMA_VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            tracked_wallets: state.scores.len(), emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), ReputationError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.flushed { return Ok(()); }
        while state.flush_in_progress { state = self.flush_cv.wait(state).map_err(poison)?; }
        state.shutting_down = true;
        state.flush_in_progress = true;
        drop(state);
        let snapshot = self.snapshot()?;
        let result = self.store.save_atomic(&snapshot, self.config.persistence_timeout)
            .and_then(|_| self.persist_emergency())
            .and_then(|_| {
                let stats = self.stats();
                self.journal.log(&JournalEvent::Flushed {
                    tracked_wallets: stats.tracked_wallets,
                    total_recorded: stats.total_recorded,
                    total_evicted: stats.total_evicted,
                    uptime_ms: millis(self.started.elapsed()),
                    wall_ms: unix_ms(),
                }, self.config.journal_timeout)
            });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; } else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn snapshot(&self) -> Result<ReputationSnapshot, ReputationError> {
        let state = self.state.lock().map_err(poison)?;
        let mut records: Vec<_> = state.scores.iter().map(|(address, entry)| StoredRecord {
            address: address.as_str().to_owned(), score_micros: entry.score_micros,
            activity: entry.activity, last_seen_wall_ms: entry.last_seen_wall_ms,
            lru_sequence: entry.lru_sequence }).collect();
        records.sort_by(|left, right| left.address.cmp(&right.address));
        Ok(ReputationSnapshot { version: SCHEMA_VERSION,
            native_symbol: state.native_symbol.clone(), records,
            total_recorded: state.total_recorded, total_evicted: state.total_evicted,
            next_lru_sequence: state.next_lru_sequence, saved_wall_ms: unix_ms() })
    }

    fn persist_emergency(&self) -> Result<(), ReputationError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }

    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), ReputationError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(ReputationError::new(ErrorKind::Capacity,
                        "emergency journal full; update blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }

    fn ensure_running(&self) -> Result<(), ReputationError> {
        let state = self.state.lock().map_err(poison)?;
        if state.shutting_down {
            Err(ReputationError::new(ErrorKind::ShuttingDown, "engine is shut down", false))
        } else { Ok(()) }
    }
}

fn restore_snapshot<N: AddressNormalizer>(state: &mut State, snapshot: ReputationSnapshot,
    config: &ReputationConfig, normalizer: &N) -> Result<(), ReputationError>
{
    if snapshot.records.len() > config.max_wallets {
        return Err(ReputationError::new(ErrorKind::Capacity, "stored wallet count exceeds capacity", false));
    }
    let mut records = snapshot.records;
    records.sort_by_key(|record| record.lru_sequence);
    for record in records {
        if record.score_micros < config.min_score || record.score_micros > config.max_score
            || record.activity == 0 || record.last_seen_wall_ms == 0 {
            return Err(ReputationError::new(ErrorKind::Persistence, "stored reputation record is invalid", false));
        }
        let address = normalizer.normalize(&record.address)?;
        state.scores.insert(address, Entry { score_micros: record.score_micros,
            activity: record.activity, last_seen_wall_ms: record.last_seen_wall_ms,
            lru_sequence: record.lru_sequence });
    }
    state.total_recorded = snapshot.total_recorded;
    state.total_evicted = snapshot.total_evicted;
    state.next_lru_sequence = snapshot.next_lru_sequence;
    Ok(())
}
fn insert_idempotency(state: &mut State, key: String, capacity: usize) {
    if state.idempotency_set.insert(key.clone()) {
        state.idempotency_order.push_back(key);
        while state.idempotency_order.len() > capacity {
            if let Some(oldest) = state.idempotency_order.pop_front() {
                state.idempotency_set.remove(&oldest);
            }
        }
    }
}
fn evict_oldest(state: &mut State) {
    if let Some(key) = state.scores.iter()
        .min_by_key(|(address, entry)| (entry.last_seen_wall_ms, entry.lru_sequence, address.as_str()))
        .map(|(address, _)| address.clone())
    {
        state.scores.remove(&key);
        state.total_evicted = state.total_evicted.saturating_add(1);
    }
}
fn build_record(address: &WalletAddress, entry: &Entry,
    config: &ReputationConfig) -> ReputationRecord
{
    ReputationRecord { address: address.clone(), score_micros: entry.score_micros,
        activity: entry.activity, last_seen_wall_ms: entry.last_seen_wall_ms,
        classification: if entry.score_micros >= config.smart_money_threshold {
            Classification::SmartMoney
        } else if entry.score_micros <= config.threat_threshold {
            Classification::Threat
        } else { Classification::Neutral } }
}
fn validate_address(address: &WalletAddress, max: usize) -> Result<(), ReputationError> {
    validated_identifier(address.as_str(), max).map(|_| ())
}
fn validated_identifier(value: &str, max: usize) -> Result<String, ReputationError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(ReputationError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> ReputationError {
    ReputationError::new(ErrorKind::Poisoned, "reputation engine lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
