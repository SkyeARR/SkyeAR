//! Hardened Rust rewrite of `domain/courage.js` v2.1.
//!
//! Manages one bounded exploratory position at a time, evaluates whether a fresh
//! signal may be probed, records outcomes journal-first, and maintains fixed-capacity
//! profit/win histories. Monetary values use native micro-units rather than floats.
//!
//! Hardening changes: chain settings are injected and validated; signal freshness is
//! an explicit duration instead of being inferred from slippage; position IDs and
//! outcomes are idempotent; stale/future timestamps are rejected safely; only the
//! currently open position can be closed; counters use checked/saturating arithmetic;
//! journal failures are buffered within a fixed bound; mutable singleton exports are
//! removed; and shutdown is terminal and idempotent.

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.1-rust";
pub const PROFIT_HISTORY_CAPACITY: usize = 128;
pub const OUTCOME_HISTORY_CAPACITY: usize = 128;
pub const RATE_SCALE: i128 = 1_000_000;

#[derive(Clone, Debug)]
pub struct ExecutionProfile {
    pub native_symbol: String,
    pub native_decimals: u8,
    pub explore_size_native_micro: i128,
    pub max_hold: Duration,
    pub max_signal_age: Duration,
    pub slippage_bps: u16,
}
impl ExecutionProfile {
    fn validate(mut self, max_identifier_len: usize) -> Result<Self, CourageError> {
        self.native_symbol = validated(&self.native_symbol, max_identifier_len)?;
        if self.native_decimals > 38 || self.explore_size_native_micro <= 0
            || self.max_hold.is_zero() || self.max_signal_age.is_zero()
            || self.slippage_bps > 10_000
        {
            return Err(CourageError::invalid("invalid exploratory execution profile"));
        }
        Ok(self)
    }
}
pub trait ExecutionProfileSource: Send + Sync + 'static {
    fn load(&self, timeout: Duration) -> Result<ExecutionProfile, CourageError>;
}

#[derive(Clone, Debug)]
pub struct CourageConfig {
    pub profile_timeout: Duration,
    pub journal_timeout: Duration,
    pub emergency_capacity: usize,
    pub idempotency_capacity: usize,
    pub max_identifier_len: usize,
}
impl Default for CourageConfig {
    fn default() -> Self {
        Self { profile_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2), emergency_capacity: 512,
            idempotency_capacity: 4_096, max_identifier_len: 256 }
    }
}
impl CourageConfig {
    fn validate(mut self) -> Result<Self, CourageError> {
        if self.profile_timeout.is_zero() || self.journal_timeout.is_zero() {
            return Err(CourageError::invalid("timeouts must be positive"));
        }
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.idempotency_capacity = self.idempotency_capacity.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, Profile, Persistence, Capacity, Conflict,
    Arithmetic, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct CourageError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl CourageError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for CourageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for CourageError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Regime { BullYield, Bull, Neutral, Bear, Unknown }
impl Regime {
    fn multiplier_ppm(self) -> i128 {
        match self { Self::BullYield => 2_000_000, Self::Bull => 1_500_000,
            Self::Neutral | Self::Unknown => 1_000_000, Self::Bear => 300_000 }
    }
}
#[derive(Clone, Debug)]
pub struct ExploreSignal {
    pub signal_id: String,
    pub observed_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub enum ExploreReason { Approved, PositionOpen, StaleSignal, FutureSignal }
#[derive(Clone, Debug)]
pub struct ExploreDecision {
    pub proceed: bool,
    pub reason: ExploreReason,
    pub proposed_size_native_micro: i128,
    pub max_hold_ms: u64,
    pub slippage_bps: u16,
    pub native_symbol: String,
    pub regime: Regime,
}
#[derive(Clone, Debug)]
pub struct OpenPosition {
    pub position_id: String,
    pub asset_id: String,
    pub regime: Regime,
    pub size_native_micro: i128,
    pub opened_wall_ms: u64,
    opened_mono: Instant,
}
#[derive(Clone, Debug)]
pub struct ExploreOutcome {
    pub outcome_id: String,
    pub position_id: String,
    pub profit_native_micro: i128,
}
#[derive(Clone, Debug)]
pub enum OutcomeResult { Applied, Duplicate }

#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { native_symbol: String, explore_size_native_micro: i128,
        max_hold_ms: u64, slippage_bps: u16, wall_ms: u64, mono_ms: u64 },
    FreshnessBlocked { signal_id: String, gap_ms: u64,
        reason: ExploreReason, wall_ms: u64, mono_ms: u64 },
    PositionOpened { position_id: String, asset_id: String, regime: Regime,
        size_native_micro: i128, wall_ms: u64, mono_ms: u64 },
    OutcomeRecorded { outcome_id: String, position_id: String,
        profit_native_micro: i128, win: bool, total_explores: u64,
        native_symbol: String, wall_ms: u64, mono_ms: u64 },
    Flushed { total_explores: u64, total_profit_native_micro: i128,
        open_position: bool, wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), CourageError>;
    fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), CourageError>;
}

#[derive(Clone, Debug)]
pub struct CourageStats {
    pub native_symbol: String,
    pub explore_size_native_micro: i128,
    pub max_hold_ms: u64,
    pub total_explores: u64,
    pub total_wins: u64,
    pub total_losses: u64,
    pub total_profit_native_micro: i128,
    pub win_rate_ppm: i128,
    pub average_profit_native_micro: Option<i128>,
    pub median_profit_native_micro: Option<i128>,
    pub has_open_position: bool,
    pub open_position_age_ms: Option<u64>,
}
#[derive(Clone, Debug)]
pub struct CourageStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub stats: CourageStats,
    pub emergency_depth: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    profits: VecDeque<i128>,
    wins: VecDeque<bool>,
    total_explores: u64,
    total_wins: u64,
    total_losses: u64,
    total_profit_native_micro: i128,
    open_position: Option<OpenPosition>,
    idempotency: HashSet<String>,
    idempotency_order: VecDeque<String>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    flush_result: Option<Result<(), CourageError>>,
}

pub struct CourageEngine<J: Journal> {
    profile: ExecutionProfile,
    journal: Arc<J>,
    config: CourageConfig,
    state: Mutex<State>,
    flush_cv: Condvar,
    started: Instant,
}
impl<J: Journal> CourageEngine<J> {
    pub fn new<P: ExecutionProfileSource>(profile_source: &P, journal: Arc<J>,
        config: CourageConfig) -> Result<Self, CourageError> {
        let config = config.validate()?;
        let profile = profile_source.load(config.profile_timeout)?
            .validate(config.max_identifier_len)?;
        let engine = Self { profile, journal, config,
            state: Mutex::new(State { profits: VecDeque::new(), wins: VecDeque::new(),
                total_explores: 0, total_wins: 0, total_losses: 0,
                total_profit_native_micro: 0, open_position: None,
                idempotency: HashSet::new(), idempotency_order: VecDeque::new(),
                emergency: VecDeque::new(), healthy: true, shutting_down: false,
                flush_in_progress: false, flushed: false, flush_result: None }),
            flush_cv: Condvar::new(), started: Instant::now() };
        engine.journal_first(JournalEvent::Initialized {
            native_symbol: engine.profile.native_symbol.clone(),
            explore_size_native_micro: engine.profile.explore_size_native_micro,
            max_hold_ms: millis(engine.profile.max_hold),
            slippage_bps: engine.profile.slippage_bps,
            wall_ms: unix_ms(), mono_ms: millis(engine.started.elapsed()) })?;
        Ok(engine)
    }

    pub fn should_explore(&self, signal: &ExploreSignal, regime: Regime)
        -> Result<ExploreDecision, CourageError> {
        self.ensure_running()?;
        let signal_id = validated(&signal.signal_id, self.config.max_identifier_len)?;
        if self.state.lock().map_err(poison)?.open_position.is_some() {
            return Ok(self.decision(false, ExploreReason::PositionOpen, 0, regime));
        }
        let now = unix_ms();
        let (reason, gap) = if signal.observed_wall_ms > now {
            (Some(ExploreReason::FutureSignal), signal.observed_wall_ms - now)
        } else {
            let gap = now - signal.observed_wall_ms;
            ((gap > millis(self.profile.max_signal_age)).then_some(ExploreReason::StaleSignal), gap)
        };
        if let Some(reason) = reason {
            self.journal_first(JournalEvent::FreshnessBlocked { signal_id,
                gap_ms: gap, reason: reason.clone(), wall_ms: now,
                mono_ms: millis(self.started.elapsed()) })?;
            return Ok(self.decision(false, reason, 0, regime));
        }
        let size = checked_ratio(self.profile.explore_size_native_micro,
            regime.multiplier_ppm())?;
        Ok(self.decision(true, ExploreReason::Approved, size, regime))
    }

    pub fn open_position(&self, position_id: &str, asset_id: &str, regime: Regime,
        size_native_micro: i128) -> Result<(), CourageError> {
        self.ensure_running()?;
        let position_id = validated(position_id, self.config.max_identifier_len)?;
        let asset_id = validated(asset_id, self.config.max_identifier_len)?;
        if size_native_micro <= 0 {
            return Err(CourageError::invalid("position size must be positive"));
        }
        {
            let state = self.state.lock().map_err(poison)?;
            if state.open_position.is_some() {
                return Err(CourageError::new(ErrorKind::Conflict,
                    "an exploratory position is already open", false));
            }
        }
        self.journal_first(JournalEvent::PositionOpened {
            position_id: position_id.clone(), asset_id: asset_id.clone(), regime,
            size_native_micro, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        self.state.lock().map_err(poison)?.open_position = Some(OpenPosition {
            position_id, asset_id, regime, size_native_micro,
            opened_wall_ms: unix_ms(), opened_mono: Instant::now() });
        Ok(())
    }

    pub fn record_outcome(&self, outcome: ExploreOutcome)
        -> Result<OutcomeResult, CourageError> {
        self.ensure_running()?;
        let outcome_id = validated(&outcome.outcome_id, self.config.max_identifier_len)?;
        let position_id = validated(&outcome.position_id, self.config.max_identifier_len)?;
        let total = {
            let state = self.state.lock().map_err(poison)?;
            if state.idempotency.contains(&outcome_id) { return Ok(OutcomeResult::Duplicate); }
            let open = state.open_position.as_ref().ok_or_else(|| CourageError::new(
                ErrorKind::Conflict, "no exploratory position is open", false))?;
            if open.position_id != position_id {
                return Err(CourageError::new(ErrorKind::Conflict,
                    "outcome does not match the open position", false));
            }
            state.total_explores.checked_add(1).ok_or_else(|| CourageError::new(
                ErrorKind::Arithmetic, "explore counter overflow", false))?
        };
        self.journal_first(JournalEvent::OutcomeRecorded {
            outcome_id: outcome_id.clone(), position_id,
            profit_native_micro: outcome.profit_native_micro,
            win: outcome.profit_native_micro > 0, total_explores: total,
            native_symbol: self.profile.native_symbol.clone(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) })?;
        let mut state = self.state.lock().map_err(poison)?;
        if state.profits.len() == PROFIT_HISTORY_CAPACITY { state.profits.pop_front(); }
        if state.wins.len() == OUTCOME_HISTORY_CAPACITY { state.wins.pop_front(); }
        let win = outcome.profit_native_micro > 0;
        state.profits.push_back(outcome.profit_native_micro);
        state.wins.push_back(win);
        state.total_explores = total;
        state.total_profit_native_micro = state.total_profit_native_micro
            .checked_add(outcome.profit_native_micro).ok_or_else(|| CourageError::new(
                ErrorKind::Arithmetic, "total profit overflow", false))?;
        if win { state.total_wins = state.total_wins.saturating_add(1); }
        else { state.total_losses = state.total_losses.saturating_add(1); }
        state.open_position = None;
        insert_idempotency(&mut state, outcome_id, self.config.idempotency_capacity);
        Ok(OutcomeResult::Applied)
    }

    pub fn open_position_expired(&self) -> bool {
        self.state.lock().ok().and_then(|state| state.open_position.as_ref()
            .map(|position| position.opened_mono.elapsed() > self.profile.max_hold)).unwrap_or(false)
    }

    pub fn stats(&self) -> CourageStats {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        stats_from(&state, &self.profile)
    }

    pub fn status(&self) -> CourageStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        CourageStatus { component: "CourageEngine", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, stats: stats_from(&state, &self.profile),
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), CourageError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        let batch: Vec<_> = state.emergency.iter().cloned().collect();
        drop(state);
        let result = if batch.is_empty() { Ok(()) } else {
            self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)
        }.and_then(|_| {
            let stats = self.stats();
            self.journal.log(&JournalEvent::Flushed {
                total_explores: stats.total_explores,
                total_profit_native_micro: stats.total_profit_native_micro,
                open_position: stats.has_open_position,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed())
            }, self.config.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.emergency.clear(); state.flushed = true; }
        else { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn decision(&self, proceed: bool, reason: ExploreReason, size: i128,
        regime: Regime) -> ExploreDecision {
        ExploreDecision { proceed, reason, proposed_size_native_micro: size,
            max_hold_ms: millis(self.profile.max_hold),
            slippage_bps: self.profile.slippage_bps,
            native_symbol: self.profile.native_symbol.clone(), regime }
    }
    fn journal_first(&self, event: JournalEvent) -> Result<(), CourageError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(CourageError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), CourageError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(CourageError::new(ErrorKind::ShuttingDown,
                "courage engine is shut down", false))
        } else { Ok(()) }
    }
}

fn stats_from(state: &State, profile: &ExecutionProfile) -> CourageStats {
    let win_rate_ppm = if state.wins.is_empty() { 0 } else {
        state.wins.iter().filter(|value| **value).count() as i128 * RATE_SCALE
            / state.wins.len() as i128
    };
    let average = if state.profits.is_empty() { None } else {
        Some(state.profits.iter().copied().sum::<i128>() / state.profits.len() as i128)
    };
    let median = if state.profits.is_empty() { None } else {
        let mut values: Vec<_> = state.profits.iter().copied().collect();
        values.sort_unstable();
        let middle = values.len() / 2;
        Some(if values.len() % 2 == 0 {
            values[middle - 1].saturating_add(values[middle]) / 2
        } else { values[middle] })
    };
    CourageStats { native_symbol: profile.native_symbol.clone(),
        explore_size_native_micro: profile.explore_size_native_micro,
        max_hold_ms: millis(profile.max_hold), total_explores: state.total_explores,
        total_wins: state.total_wins, total_losses: state.total_losses,
        total_profit_native_micro: state.total_profit_native_micro,
        win_rate_ppm, average_profit_native_micro: average,
        median_profit_native_micro: median,
        has_open_position: state.open_position.is_some(),
        open_position_age_ms: state.open_position.as_ref()
            .map(|position| millis(position.opened_mono.elapsed())) }
}
fn checked_ratio(value: i128, ppm: i128) -> Result<i128, CourageError> {
    value.checked_mul(ppm).map(|result| result / RATE_SCALE)
        .ok_or_else(|| CourageError::new(ErrorKind::Arithmetic,
            "position-size calculation overflow", false))
}
fn insert_idempotency(state: &mut State, key: String, capacity: usize) {
    if state.idempotency.insert(key.clone()) {
        state.idempotency_order.push_back(key);
        while state.idempotency_order.len() > capacity {
            if let Some(oldest) = state.idempotency_order.pop_front() {
                state.idempotency.remove(&oldest);
            }
        }
    }
}
fn validated(value: &str, max: usize) -> Result<String, CourageError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(CourageError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> CourageError {
    CourageError::new(ErrorKind::Poisoned, "courage-engine lock poisoned", false)
}
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)
}
