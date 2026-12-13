//! Hardened Rust rewrite of `domain/regime.js` v2.0.
//!
//! Detects market regime from recent trade outcomes, external pressure, and optional
//! volatility. Uses bounded exponential smoothing, minimum sample requirements, and
//! explicit transition confirmation to prevent flapping. State persistence and time
//! are injected; no process-global singleton is exported.
//!
//! Posture: Classifies a regime from the samples it is given. skye does not call it. The label is not a trade and not a price.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "SCALE."] pub const SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Regime Config."] pub struct RegimeConfig {
    #[doc = "Min trades."] pub min_trades: u64,
    #[doc = "Transition confirmations."] pub transition_confirmations: u32,
    #[doc = "Transition history capacity."] pub transition_history_capacity: usize,
    #[doc = "Pressure alpha ppm."] pub pressure_alpha_ppm: i64,
    #[doc = "Volatility dampen threshold ppm."] pub volatility_dampen_threshold_ppm: i64,
    #[doc = "Volatility pressure multiplier ppm."] pub volatility_pressure_multiplier_ppm: i64,
    #[doc = "Bull win rate ppm."] pub bull_win_rate_ppm: i64,
    #[doc = "Bear win rate ppm."] pub bear_win_rate_ppm: i64,
    #[doc = "Bull pressure ppm."] pub bull_pressure_ppm: i64,
    #[doc = "Bear pressure ppm."] pub bear_pressure_ppm: i64,
    #[doc = "Hot win rate ppm."] pub hot_win_rate_ppm: i64,
    #[doc = "Hot pressure ppm."] pub hot_pressure_ppm: i64,
    #[doc = "Cold win rate ppm."] pub cold_win_rate_ppm: i64,
    #[doc = "Cold pressure ppm."] pub cold_pressure_ppm: i64,
    #[doc = "Unstable high pressure ppm."] pub unstable_high_pressure_ppm: i64,
    #[doc = "Unstable low pressure ppm."] pub unstable_low_pressure_ppm: i64,
    #[doc = "Persistence interval."] pub persistence_interval: Duration,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
}
impl Default for RegimeConfig {
    fn default() -> Self {
        Self {
            min_trades: 10,
            transition_confirmations: 3,
            transition_history_capacity: 20,
            pressure_alpha_ppm: 300_000,
            volatility_dampen_threshold_ppm: 300_000,
            volatility_pressure_multiplier_ppm: 800_000,
            bull_win_rate_ppm: 600_000,
            bear_win_rate_ppm: 400_000,
            bull_pressure_ppm: 600_000,
            bear_pressure_ppm: 300_000,
            hot_win_rate_ppm: 700_000,
            hot_pressure_ppm: 700_000,
            cold_win_rate_ppm: 300_000,
            cold_pressure_ppm: 200_000,
            unstable_high_pressure_ppm: 750_000,
            unstable_low_pressure_ppm: 150_000,
            persistence_interval: Duration::from_secs(30),
            persistence_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
            emergency_capacity: 512,
        }
    }
}
impl RegimeConfig {
    fn validate(mut self) -> Result<Self, RegimeError> {
        let rates = [
            self.pressure_alpha_ppm,
            self.volatility_dampen_threshold_ppm,
            self.volatility_pressure_multiplier_ppm,
            self.bull_win_rate_ppm,
            self.bear_win_rate_ppm,
            self.bull_pressure_ppm,
            self.bear_pressure_ppm,
            self.hot_win_rate_ppm,
            self.hot_pressure_ppm,
            self.cold_win_rate_ppm,
            self.cold_pressure_ppm,
            self.unstable_high_pressure_ppm,
            self.unstable_low_pressure_ppm,
        ];
        if self.min_trades == 0 || self.transition_confirmations == 0
            || rates.iter().any(|value| !(0..=SCALE).contains(value))
            || self.bear_win_rate_ppm >= self.bull_win_rate_ppm
            || self.bear_pressure_ppm >= self.bull_pressure_ppm
            || self.cold_win_rate_ppm >= self.hot_win_rate_ppm
            || self.cold_pressure_ppm >= self.hot_pressure_ppm
            || self.unstable_low_pressure_ppm >= self.unstable_high_pressure_ppm
            || self.persistence_interval.is_zero()
            || self.persistence_timeout.is_zero()
            || self.journal_timeout.is_zero()
        {
            return Err(RegimeError::invalid("invalid regime configuration"));
        }
        self.transition_history_capacity = self.transition_history_capacity.clamp(1, 100_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind { #[doc = "Invalid Input."] InvalidInput, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Arithmetic."] Arithmetic,
    #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned }
#[derive(Clone, Debug)]
#[doc = "Regime Error."] pub struct RegimeError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl RegimeError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for RegimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for RegimeError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[doc = "Regime."] pub enum Regime { #[doc = "Bull."] Bull, #[doc = "Bear."] Bear, #[doc = "Neutral."] Neutral, #[doc = "Hot."] Hot, #[doc = "Cold."] Cold }
#[derive(Clone, Debug)]
#[doc = "Update Input."] pub struct UpdateInput {
    #[doc = "Win."] pub win: Option<bool>,
    #[doc = "Pressure ppm."] pub pressure_ppm: Option<i64>,
    #[doc = "Volatility ppm."] pub volatility_ppm: Option<i64>,
    #[doc = "Observed wall ms."] pub observed_wall_ms: Option<u64>,
}
#[derive(Clone, Debug)]
#[doc = "Transition."] pub struct Transition {
    #[doc = "From."] pub from: Regime,
    #[doc = "To."] pub to: Regime,
    #[doc = "Wall ms."] pub wall_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Stored Regime State."] pub struct StoredRegimeState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Regime."] pub regime: Regime,
    #[doc = "Pressure ppm."] pub pressure_ppm: i64,
    #[doc = "Win rate ppm."] pub win_rate_ppm: i64,
    #[doc = "Trade count."] pub trade_count: u64,
    #[doc = "Transition history."] pub transition_history: Vec<Transition>,
    #[doc = "Last update wall ms."] pub last_update_wall_ms: u64,
    #[doc = "Saved wall ms."] pub saved_wall_ms: u64,
}
#[doc = "Contract for state store."] pub trait StateStore: Send + Sync + 'static {
    #[doc = "Load primary or backup."] fn load_primary_or_backup(&self, timeout: Duration)
        -> Result<Option<StoredRegimeState>, RegimeError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredRegimeState, timeout: Duration)
        -> Result<(), RegimeError>;
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Regime."] regime: Regime, #[doc = "Pressure ppm."] pressure_ppm: i64, #[doc = "Win rate ppm."] win_rate_ppm: i64,
        #[doc = "Trade count."] trade_count: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Transition."] Transition { #[doc = "From."] from: Regime, #[doc = "To."] to: Regime, #[doc = "Pressure ppm."] pressure_ppm: i64,
        #[doc = "Win rate ppm."] win_rate_ppm: i64, #[doc = "Trade count."] trade_count: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Regime."] regime: Regime, #[doc = "Trade count."] trade_count: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), RegimeError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), RegimeError>;
}

#[derive(Clone, Debug)]
#[doc = "Regime Context."] pub struct RegimeContext {
    #[doc = "Regime."] pub regime: Regime,
    #[doc = "Pressure ppm."] pub pressure_ppm: i64,
    #[doc = "Win rate ppm."] pub win_rate_ppm: i64,
    #[doc = "Trade count."] pub trade_count: u64,
    #[doc = "Is unstable."] pub is_unstable: bool,
    #[doc = "Pending regime."] pub pending_regime: Option<Regime>,
    #[doc = "Pending confirmations."] pub pending_confirmations: u32,
}
#[derive(Clone, Debug)]
#[doc = "Regime Status."] pub struct RegimeStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Context."] pub context: RegimeContext,
    #[doc = "Transition history len."] pub transition_history_len: usize,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Last update wall ms."] pub last_update_wall_ms: u64,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
    #[doc = "Monotonic ns."] pub monotonic_ns: u64,
}

struct State {
    regime: Regime,
    pressure_ppm: i64,
    win_rate_ppm: i64,
    trade_count: u64,
    pending_regime: Option<Regime>,
    pending_confirmations: u32,
    transition_history: VecDeque<Transition>,
    last_update_wall_ms: u64,
    last_persist_mono: Instant,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    flush_result: Option<Result<(), RegimeError>>,
}

#[doc = "Regime Detector."] pub struct RegimeDetector<S: StateStore, J: Journal> {
    store: Arc<S>,
    journal: Arc<J>,
    config: RegimeConfig,
    state: Mutex<State>,
    flush_cv: Condvar,
    started: Instant,
}
impl<S: StateStore, J: Journal> RegimeDetector<S, J> {
    #[doc = "New."] pub fn new(store: Arc<S>, journal: Arc<J>, config: RegimeConfig)
        -> Result<Self, RegimeError> {
        let config = config.validate()?;
        let mut state = State {
            regime: Regime::Neutral,
            pressure_ppm: 500_000,
            win_rate_ppm: 500_000,
            trade_count: 0,
            pending_regime: None,
            pending_confirmations: 0,
            transition_history: VecDeque::new(),
            last_update_wall_ms: 0,
            last_persist_mono: Instant::now(),
            emergency: VecDeque::new(),
            healthy: true,
            shutting_down: false,
            flush_in_progress: false,
            flushed: false,
            flush_result: None,
        };
        if let Some(saved) = store.load_primary_or_backup(config.persistence_timeout)? {
            restore(&mut state, saved, &config)?;
        }
        let detector = Self { store, journal, config,
            state: Mutex::new(state), flush_cv: Condvar::new(), started: Instant::now() };
        let context = detector.context();
        detector.journal_first(JournalEvent::Initialized {
            regime: context.regime, pressure_ppm: context.pressure_ppm,
            win_rate_ppm: context.win_rate_ppm, trade_count: context.trade_count,
            wall_ms: unix_ms(), mono_ms: millis(detector.started.elapsed()) })?;
        Ok(detector)
    }

    #[doc = "Update."] pub fn update(&self, input: UpdateInput) -> Result<Regime, RegimeError> {
        self.ensure_running()?;
        if let Some(value) = input.pressure_ppm {
            validate_rate(value, "pressure")?;
        }
        if let Some(value) = input.volatility_ppm {
            validate_rate(value, "volatility")?;
        }
        let observed = input.observed_wall_ms.unwrap_or_else(unix_ms);
        if observed > unix_ms().saturating_add(5 * 60 * 1_000) {
            return Err(RegimeError::invalid("observation timestamp is too far in the future"));
        }
        let transition = {
            let mut state = self.state.lock().map_err(poison)?;
            if let Some(win) = input.win {
                let next_count = state.trade_count.checked_add(1).ok_or_else(|| RegimeError::new(
                    ErrorKind::Arithmetic, "trade counter overflow", false))?;
                let effective_window = next_count.min(30);
                let alpha_ppm = (2 * SCALE) / (effective_window as i64 + 1);
                state.win_rate_ppm = ema(state.win_rate_ppm,
                    if win { SCALE } else { 0 }, alpha_ppm)?;
                state.trade_count = next_count;
            }
            if let Some(pressure) = input.pressure_ppm {
                state.pressure_ppm = ema(state.pressure_ppm, pressure,
                    self.config.pressure_alpha_ppm)?;
            }
            if input.volatility_ppm.unwrap_or(0) > self.config.volatility_dampen_threshold_ppm {
                state.pressure_ppm = checked_scale(state.pressure_ppm,
                    self.config.volatility_pressure_multiplier_ppm)?;
            }
            state.pressure_ppm = state.pressure_ppm.clamp(0, SCALE);
            let candidate = classify(state.trade_count, state.win_rate_ppm,
                state.pressure_ppm, &self.config);
            let old = state.regime;
            let changed = apply_hysteresis(&mut state, candidate,
                self.config.transition_confirmations);
            state.last_update_wall_ms = observed;
            changed.map(|new| {
                let transition = Transition { from: old, to: new, wall_ms: observed };
                if state.transition_history.len() == self.config.transition_history_capacity {
                    state.transition_history.pop_front();
                }
                state.transition_history.push_back(transition.clone());
                transition
            })
        };
        if let Some(transition) = transition {
            let context = self.context();
            self.journal_first(JournalEvent::Transition {
                from: transition.from, to: transition.to,
                pressure_ppm: context.pressure_ppm,
                win_rate_ppm: context.win_rate_ppm,
                trade_count: context.trade_count,
                wall_ms: transition.wall_ms,
                mono_ms: millis(self.started.elapsed()),
            })?;
        }
        self.persist_if_due()?;
        Ok(self.context().regime)
    }

    #[doc = "Regime."] pub fn regime(&self) -> Regime { self.context().regime }

    #[doc = "Context."] pub fn context(&self) -> RegimeContext {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RegimeContext {
            regime: state.regime,
            pressure_ppm: state.pressure_ppm,
            win_rate_ppm: state.win_rate_ppm,
            trade_count: state.trade_count,
            is_unstable: state.pressure_ppm > self.config.unstable_high_pressure_ppm
                || state.pressure_ppm < self.config.unstable_low_pressure_ppm,
            pending_regime: state.pending_regime,
            pending_confirmations: state.pending_confirmations,
        }
    }

    #[doc = "Status."] pub fn status(&self) -> RegimeStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RegimeStatus {
            component: "RegimeDetector",
            version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            context: RegimeContext {
                regime: state.regime,
                pressure_ppm: state.pressure_ppm,
                win_rate_ppm: state.win_rate_ppm,
                trade_count: state.trade_count,
                is_unstable: state.pressure_ppm > self.config.unstable_high_pressure_ppm
                    || state.pressure_ppm < self.config.unstable_low_pressure_ppm,
                pending_regime: state.pending_regime,
                pending_confirmations: state.pending_confirmations,
            },
            transition_history_len: state.transition_history.len(),
            emergency_depth: state.emergency.len(),
            last_update_wall_ms: state.last_update_wall_ms,
            uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms(),
            monotonic_ns: nanos(self.started.elapsed()),
        }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), RegimeError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        drop(state);
        let result = self.persist(true).and_then(|_| self.persist_emergency()).and_then(|_| {
            let context = self.context();
            self.journal.log(&JournalEvent::Flushed {
                regime: context.regime, trade_count: context.trade_count,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed())
            }, self.config.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; } else { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn persist_if_due(&self) -> Result<(), RegimeError> {
        let due = self.state.lock().map_err(poison)?.last_persist_mono.elapsed()
            >= self.config.persistence_interval;
        if due { self.persist(false) } else { Ok(()) }
    }
    fn persist(&self, force: bool) -> Result<(), RegimeError> {
        let snapshot = {
            let mut state = self.state.lock().map_err(poison)?;
            if !force && state.last_persist_mono.elapsed() < self.config.persistence_interval {
                return Ok(());
            }
            state.last_persist_mono = Instant::now();
            StoredRegimeState {
                version: VERSION,
                regime: state.regime,
                pressure_ppm: state.pressure_ppm,
                win_rate_ppm: state.win_rate_ppm,
                trade_count: state.trade_count,
                transition_history: state.transition_history.iter().cloned().collect(),
                last_update_wall_ms: state.last_update_wall_ms,
                saved_wall_ms: unix_ms(),
            }
        };
        if let Err(error) = self.store.save_atomic(&snapshot, self.config.persistence_timeout) {
            self.state.lock().map_err(poison)?.healthy = false;
            return Err(error);
        }
        Ok(())
    }
    fn persist_emergency(&self) -> Result<(), RegimeError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }
    fn journal_first(&self, event: JournalEvent) -> Result<(), RegimeError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(RegimeError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), RegimeError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(RegimeError::new(ErrorKind::ShuttingDown,
                "regime detector is shut down", false))
        } else { Ok(()) }
    }
}

fn classify(trades: u64, win_rate: i64, pressure: i64, config: &RegimeConfig) -> Regime {
    if trades < config.min_trades { return Regime::Neutral; }
    if win_rate > config.hot_win_rate_ppm && pressure > config.hot_pressure_ppm {
        Regime::Hot
    } else if win_rate < config.cold_win_rate_ppm && pressure < config.cold_pressure_ppm {
        Regime::Cold
    } else if win_rate > config.bull_win_rate_ppm && pressure > config.bull_pressure_ppm {
        Regime::Bull
    } else if win_rate < config.bear_win_rate_ppm && pressure < config.bear_pressure_ppm {
        Regime::Bear
    } else { Regime::Neutral }
}
fn apply_hysteresis(state: &mut State, candidate: Regime, confirmations: u32)
    -> Option<Regime> {
    if candidate == state.regime {
        state.pending_regime = None;
        state.pending_confirmations = 0;
        return None;
    }
    if state.pending_regime == Some(candidate) {
        state.pending_confirmations = state.pending_confirmations.saturating_add(1);
    } else {
        state.pending_regime = Some(candidate);
        state.pending_confirmations = 1;
    }
    if state.pending_confirmations >= confirmations {
        state.regime = candidate;
        state.pending_regime = None;
        state.pending_confirmations = 0;
        Some(candidate)
    } else { None }
}
fn ema(current: i64, observed: i64, alpha_ppm: i64) -> Result<i64, RegimeError> {
    let left = i128::from(alpha_ppm).checked_mul(i128::from(observed));
    let right = i128::from(SCALE - alpha_ppm).checked_mul(i128::from(current));
    left.and_then(|value| right.and_then(|other| value.checked_add(other)))
        .map(|value| (value / i128::from(SCALE)) as i64)
        .ok_or_else(|| RegimeError::new(ErrorKind::Arithmetic, "EMA overflow", false))
}
fn checked_scale(value: i64, multiplier_ppm: i64) -> Result<i64, RegimeError> {
    i128::from(value).checked_mul(i128::from(multiplier_ppm))
        .map(|result| (result / i128::from(SCALE)) as i64)
        .ok_or_else(|| RegimeError::new(ErrorKind::Arithmetic,
            "scaled pressure calculation overflow", false))
}
fn restore(state: &mut State, saved: StoredRegimeState,
    config: &RegimeConfig) -> Result<(), RegimeError> {
    validate_rate(saved.pressure_ppm, "stored pressure")?;
    validate_rate(saved.win_rate_ppm, "stored win rate")?;
    if saved.transition_history.len() > config.transition_history_capacity {
        return Err(RegimeError::new(ErrorKind::Persistence,
            "stored transition history exceeds capacity", false));
    }
    state.regime = saved.regime;
    state.pressure_ppm = saved.pressure_ppm;
    state.win_rate_ppm = saved.win_rate_ppm;
    state.trade_count = saved.trade_count;
    state.transition_history = saved.transition_history.into_iter().collect();
    state.last_update_wall_ms = saved.last_update_wall_ms;
    Ok(())
}
fn validate_rate(value: i64, label: &'static str) -> Result<(), RegimeError> {
    if !(0..=SCALE).contains(&value) {
        Err(RegimeError::new(ErrorKind::InvalidInput,
            format!("{label} must be between 0 and 1,000,000"), false))
    } else { Ok(()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> RegimeError {
    RegimeError::new(ErrorKind::Poisoned, "regime-detector lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn nanos(duration: Duration) -> u64 { u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
