//! Hardened Rust rewrite of `domain/obligation/ObligationEngine.js` v2.1.
//!
//! Tracks daily native-unit profit against a capital-aware target, calibrates the
//! target from bounded history, reports sustainability progress, and emits execution
//! multipliers. This module is accounting/policy infrastructure, not financial advice.
//!
//! Hardening changes: configuration is validated; fixed-point micro-units replace
//! floating-point money; prices and percentages use bounded scaled integers; daily
//! rollover is explicit through an injected calendar; evidence is written before
//! mutation; state persistence is atomic through an injected store; migrated state is
//! validated; velocity loss uses USD-normalized values rather than a chain-dependent
//! native threshold; duplicate trades are suppressed; emotion alerts are injected;
//! journal failures are retained in a bounded queue; and shutdown is terminal and
//! idempotent.
//!
//! Posture: Tracks obligations the caller records. skye does not call it. It does not pay an obligation and it does not broadcast.

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.1-rust";
#[doc = "MONEY SCALE."] pub const MONEY_SCALE: i128 = 1_000_000;
#[doc = "RATE SCALE."] pub const RATE_SCALE: i128 = 1_000_000;
#[doc = "VELOCITY RING SIZE."] pub const VELOCITY_RING_SIZE: usize = 16;

#[derive(Clone, Debug)]
#[doc = "Obligation Config."] pub struct ObligationConfig {
    #[doc = "Daily need microusd."] pub daily_need_microusd: i128,
    #[doc = "Achievable return ppm."] pub achievable_return_ppm: i128,
    #[doc = "Initial target ppm."] pub initial_target_ppm: i128,
    #[doc = "Min target ppm."] pub min_target_ppm: i128,
    #[doc = "Max target ppm."] pub max_target_ppm: i128,
    #[doc = "Target adjust ppm."] pub target_adjust_ppm: i128,
    #[doc = "History days."] pub history_days: usize,
    #[doc = "Velocity loss alarm microusd."] pub velocity_loss_alarm_microusd: i128,
    #[doc = "Velocity alarm cooldown."] pub velocity_alarm_cooldown: Duration,
    #[doc = "Idempotency capacity."] pub idempotency_capacity: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for ObligationConfig {
    fn default() -> Self {
        Self {
            daily_need_microusd: 100 * MONEY_SCALE,
            achievable_return_ppm: 50_000,
            initial_target_ppm: 50_000,
            min_target_ppm: 20_000,
            max_target_ppm: 150_000,
            target_adjust_ppm: 100_000,
            history_days: 7,
            velocity_loss_alarm_microusd: 10_000,
            velocity_alarm_cooldown: Duration::from_secs(10 * 60),
            idempotency_capacity: 4_096,
            emergency_capacity: 512,
            persistence_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256,
        }
    }
}
impl ObligationConfig {
    fn validate(mut self) -> Result<Self, ObligationError> {
        if self.daily_need_microusd <= 0 || self.achievable_return_ppm <= 0
            || self.achievable_return_ppm > RATE_SCALE
            || self.initial_target_ppm < self.min_target_ppm
            || self.initial_target_ppm > self.max_target_ppm
            || self.min_target_ppm <= 0 || self.max_target_ppm > RATE_SCALE
            || self.target_adjust_ppm <= 0 || self.target_adjust_ppm > RATE_SCALE
            || self.velocity_loss_alarm_microusd <= 0
            || self.velocity_alarm_cooldown.is_zero()
            || self.persistence_timeout.is_zero() || self.journal_timeout.is_zero()
        {
            return Err(ObligationError::invalid("invalid obligation configuration"));
        }
        self.history_days = self.history_days.clamp(3, 365);
        self.idempotency_capacity = self.idempotency_capacity.clamp(1, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
    #[doc = "Sustainability microusd."] pub fn sustainability_microusd(&self) -> Result<i128, ObligationError> {
        self.daily_need_microusd.checked_mul(RATE_SCALE)
            .map(|value| value / self.achievable_return_ppm)
            .ok_or_else(|| ObligationError::new(ErrorKind::Arithmetic,
                "sustainability calculation overflow", false))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Arithmetic."] Arithmetic, #[doc = "Calendar."] Calendar,
    #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Obligation Error."] pub struct ObligationError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl ObligationError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for ObligationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for ObligationError {}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[doc = "Day Key."] pub struct DayKey(String);
impl DayKey {
    #[doc = "Parse."] pub fn parse(value: impl Into<String>) -> Result<Self, ObligationError> {
        let value = value.into();
        if value.len() != 10 {
            return Err(ObligationError::invalid("day key must use YYYY-MM-DD format"));
        }
        let bytes = value.as_bytes();
        if bytes[4] != b'-' || bytes[7] != b'-'
            || bytes.iter().enumerate().any(|(index, value)| {
                index != 4 && index != 7 && !value.is_ascii_digit()
            })
        {
            return Err(ObligationError::invalid("day key must use YYYY-MM-DD format"));
        }
        Ok(Self(value))
    }
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}
#[doc = "Contract for calendar."] pub trait Calendar: Send + Sync + 'static {
    #[doc = "Current day."] fn current_day(&self) -> Result<DayKey, ObligationError>;
}

#[derive(Clone, Debug)]
#[doc = "History Entry."] pub struct HistoryEntry {
    #[doc = "Day."] pub day: DayKey,
    #[doc = "Profit native micro."] pub profit_native_micro: i128,
    #[doc = "Target native micro."] pub target_native_micro: i128,
    #[doc = "Met."] pub met: bool,
}
#[derive(Clone, Debug)]
#[doc = "Stored State."] pub struct StoredState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Day."] pub day: DayKey,
    #[doc = "Daily profit native micro."] pub daily_profit_native_micro: i128,
    #[doc = "Daily target native micro."] pub daily_target_native_micro: Option<i128>,
    #[doc = "Target ppm."] pub target_ppm: i128,
    #[doc = "History."] pub history: Vec<HistoryEntry>,
    #[doc = "Native price microusd."] pub native_price_microusd: i128,
    #[doc = "Updated wall ms."] pub updated_wall_ms: u64,
}
#[doc = "Contract for state store."] pub trait StateStore: Send + Sync + 'static {
    #[doc = "Load primary or backup."] fn load_primary_or_backup(&self, timeout: Duration)
        -> Result<Option<StoredState>, ObligationError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredState, timeout: Duration)
        -> Result<(), ObligationError>;
}

#[derive(Clone, Debug)]
#[doc = "Emotion Alert."] pub enum EmotionAlert {
    #[doc = "Velocity Danger."] VelocityDanger { #[doc = "Day."] day: String, #[doc = "Recent losses microusd."] recent_losses_microusd: i128 },
}
#[doc = "Contract for emotion sink."] pub trait EmotionSink: Send + Sync + 'static {
    #[doc = "Notify."] fn notify(&self, alert: EmotionAlert, timeout: Duration) -> Result<(), ObligationError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Target ppm."] target_ppm: i128, #[doc = "Sustainability microusd."] sustainability_microusd: i128,
        #[doc = "History days."] history_days: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Day Archived."] DayArchived { #[doc = "Day Archived."] day: String, #[doc = "Profit native micro."] profit_native_micro: i128,
        #[doc = "Target native micro."] target_native_micro: i128, #[doc = "Met."] met: bool, #[doc = "New target ppm."] new_target_ppm: i128, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Target Calibrated."] TargetCalibrated { #[doc = "Previous ppm."] previous_ppm: i128, #[doc = "New ppm."] new_ppm: i128,
        #[doc = "Met rate ppm."] met_rate_ppm: i128, #[doc = "Window."] window: usize, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Trade Recorded."] TradeRecorded { #[doc = "Trade id."] trade_id: String, #[doc = "Profit native micro."] profit_native_micro: i128,
        #[doc = "Daily profit native micro."] daily_profit_native_micro: i128, #[doc = "Capital native micro."] capital_native_micro: i128,
        #[doc = "Progress ppm."] progress_ppm: i128, #[doc = "Phase."] phase: Phase, #[doc = "Status."] status: Status, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Velocity Alarm."] VelocityAlarm { #[doc = "Recent losses microusd."] recent_losses_microusd: i128, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Day."] day: String, #[doc = "Daily profit native micro."] daily_profit_native_micro: i128,
        #[doc = "Target ppm."] target_ppm: i128, #[doc = "History days."] history_days: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), ObligationError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), ObligationError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Phase."] pub enum Phase { #[doc = "Bootstrap."] Bootstrap, #[doc = "Growth."] Growth, #[doc = "Approaching."] Approaching, #[doc = "Sustainable."] Sustainable }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Status."] pub enum Status { #[doc = "Critical."] Critical, #[doc = "Starving."] Starving, #[doc = "Hungry."] Hungry, #[doc = "Working."] Working, #[doc = "Fed."] Fed, #[doc = "Thriving."] Thriving }
#[derive(Clone, Copy, Debug)]
#[doc = "Multipliers."] pub struct Multipliers {
    #[doc = "Min profit ppm."] pub min_profit_ppm: i128,
    #[doc = "Trail ppm."] pub trail_ppm: i128,
    #[doc = "Size ppm."] pub size_ppm: i128,
    #[doc = "Confidence points."] pub confidence_points: i16,
}
#[derive(Clone, Debug)]
#[doc = "Trade Outcome."] pub struct TradeOutcome {
    #[doc = "Duplicate."] pub duplicate: bool,
    #[doc = "Phase."] pub phase: Phase,
    #[doc = "Status."] pub status: Status,
    #[doc = "Progress ppm."] pub progress_ppm: i128,
    #[doc = "Velocity danger."] pub velocity_danger: bool,
}
#[derive(Clone, Debug)]
#[doc = "Obligation Summary."] pub struct ObligationSummary {
    #[doc = "Day."] pub day: String,
    #[doc = "Daily profit native micro."] pub daily_profit_native_micro: i128,
    #[doc = "Daily target native micro."] pub daily_target_native_micro: Option<i128>,
    #[doc = "Target ppm."] pub target_ppm: i128,
    #[doc = "Progress ppm."] pub progress_ppm: i128,
    #[doc = "Capital gap microusd."] pub capital_gap_microusd: i128,
    #[doc = "Phase."] pub phase: Phase,
    #[doc = "Status."] pub status: Status,
    #[doc = "Velocity danger."] pub velocity_danger: bool,
    #[doc = "History days."] pub history_days: usize,
}
#[derive(Clone, Debug)]
#[doc = "Obligation Status."] pub struct ObligationStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Summary."] pub summary: ObligationSummary,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    day: DayKey,
    daily_profit_native_micro: i128,
    daily_target_native_micro: Option<i128>,
    target_ppm: i128,
    history: VecDeque<HistoryEntry>,
    native_price_microusd: i128,
    velocity: [i128; VELOCITY_RING_SIZE],
    velocity_head: usize,
    velocity_count: usize,
    last_velocity_alarm: Option<Instant>,
    idempotency: HashSet<String>,
    idempotency_order: VecDeque<String>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
}

#[doc = "Obligation Engine."] pub struct ObligationEngine<C, S, E, J>
where C: Calendar, S: StateStore, E: EmotionSink, J: Journal
{
    calendar: Arc<C>, store: Arc<S>, emotions: Arc<E>, journal: Arc<J>,
    config: ObligationConfig, state: Mutex<State>, flush_cv: Condvar,
    started: Instant,
}

impl<C, S, E, J> ObligationEngine<C, S, E, J>
where C: Calendar, S: StateStore, E: EmotionSink, J: Journal
{
    #[doc = "New."] pub fn new(calendar: Arc<C>, store: Arc<S>, emotions: Arc<E>, journal: Arc<J>,
        config: ObligationConfig) -> Result<Self, ObligationError>
    {
        let config = config.validate()?;
        let today = calendar.current_day()?;
        let mut state = State {
            day: today.clone(),
            daily_profit_native_micro: 0,
            daily_target_native_micro: None,
            target_ppm: config.initial_target_ppm,
            history: VecDeque::new(),
            native_price_microusd: 0,
            velocity: [0; VELOCITY_RING_SIZE],
            velocity_head: 0,
            velocity_count: 0,
            last_velocity_alarm: None,
            idempotency: HashSet::new(),
            idempotency_order: VecDeque::new(),
            emergency: VecDeque::new(),
            healthy: true,
            shutting_down: false,
            flush_in_progress: false,
            flushed: false,
        };
        if let Some(saved) = store.load_primary_or_backup(config.persistence_timeout)? {
            restore_state(&mut state, saved, &today, &config)?;
        }
        let engine = Self { calendar, store, emotions, journal, config,
            state: Mutex::new(state), flush_cv: Condvar::new(),
            started: Instant::now() };
        let history_days = engine.state.lock().map_err(poison)?.history.len();
        engine.journal_first(JournalEvent::Initialized {
            target_ppm: engine.state.lock().map_err(poison)?.target_ppm,
            sustainability_microusd: engine.config.sustainability_microusd()?,
            history_days,
            wall_ms: unix_ms(),
            mono_ms: millis(engine.started.elapsed()),
        })?;
        Ok(engine)
    }

    #[doc = "Set native price microusd."] pub fn set_native_price_microusd(&self, price: i128) -> Result<(), ObligationError> {
        if price <= 0 { return Err(ObligationError::invalid("native price must be positive")); }
        self.ensure_running()?;
        self.state.lock().map_err(poison)?.native_price_microusd = price;
        Ok(())
    }

    #[doc = "Record trade."] pub fn record_trade(&self, trade_id: &str, profit_native_micro: i128,
        capital_native_micro: i128) -> Result<TradeOutcome, ObligationError>
    {
        self.ensure_running()?;
        let trade_id = validated(trade_id, self.config.max_identifier_len)?;
        if capital_native_micro < 0 {
            return Err(ObligationError::invalid("capital cannot be negative"));
        }
        self.rollover_if_needed(capital_native_micro)?;
        {
            let state = self.state.lock().map_err(poison)?;
            if state.idempotency.contains(&trade_id) {
                let summary = summary_from(&state, &self.config, capital_native_micro)?;
                return Ok(TradeOutcome { duplicate: true, phase: summary.phase,
                    status: summary.status, progress_ppm: summary.progress_ppm,
                    velocity_danger: velocity_danger(&state, &self.config) });
            }
        }
        let preview = {
            let state = self.state.lock().map_err(poison)?;
            let next_profit = state.daily_profit_native_micro.checked_add(profit_native_micro)
                .ok_or_else(|| ObligationError::new(ErrorKind::Arithmetic,
                    "daily profit overflow", false))?;
            let mut clone = StatePreview::from_state(&state);
            clone.daily_profit_native_micro = next_profit;
            preview_summary(&clone, &self.config, capital_native_micro)?
        };
        self.journal_first(JournalEvent::TradeRecorded {
            trade_id: trade_id.clone(),
            profit_native_micro,
            daily_profit_native_micro: preview.daily_profit_native_micro,
            capital_native_micro,
            progress_ppm: preview.progress_ppm,
            phase: preview.phase,
            status: preview.status,
            wall_ms: unix_ms(),
        })?;
        let mut alarm = None;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.daily_profit_native_micro = preview.daily_profit_native_micro;
            let velocity_slot = state.velocity_head & (VELOCITY_RING_SIZE - 1);
            state.velocity[velocity_slot] = profit_native_micro;
            state.velocity_head = state.velocity_head.wrapping_add(1);
            state.velocity_count = state.velocity_count.saturating_add(1).min(VELOCITY_RING_SIZE);
            insert_idempotency(&mut state, trade_id, self.config.idempotency_capacity);
            if velocity_danger(&state, &self.config)
                && state.last_velocity_alarm.map(|value| value.elapsed() >= self.config.velocity_alarm_cooldown).unwrap_or(true)
            {
                let losses = recent_loss_microusd(&state);
                state.last_velocity_alarm = Some(Instant::now());
                alarm = Some(losses);
            }
        }
        self.persist()?;
        if let Some(losses) = alarm {
            self.journal_first(JournalEvent::VelocityAlarm {
                recent_losses_microusd: losses, wall_ms: unix_ms() })?;
            let day = self.state.lock().map_err(poison)?.day.as_str().to_owned();
            self.emotions.notify(EmotionAlert::VelocityDanger {
                day, recent_losses_microusd: losses }, self.config.journal_timeout)?;
        }
        Ok(TradeOutcome { duplicate: false, phase: preview.phase, status: preview.status,
            progress_ppm: preview.progress_ppm,
            velocity_danger: self.is_velocity_danger() })
    }

    #[doc = "Phase."] pub fn phase(&self, capital_native_micro: i128) -> Result<Phase, ObligationError> {
        let state = self.state.lock().map_err(poison)?;
        phase_from(&state, &self.config, capital_native_micro)
    }
    #[doc = "Status level."] pub fn status_level(&self, capital_native_micro: i128) -> Result<Status, ObligationError> {
        let state = self.state.lock().map_err(poison)?;
        Ok(status_from(progress_ppm(&state, capital_native_micro)?))
    }
    #[doc = "Progress ppm."] pub fn progress_ppm(&self, capital_native_micro: i128) -> Result<i128, ObligationError> {
        let state = self.state.lock().map_err(poison)?;
        progress_ppm(&state, capital_native_micro)
    }
    #[doc = "Capital gap microusd."] pub fn capital_gap_microusd(&self, capital_native_micro: i128)
        -> Result<i128, ObligationError>
    {
        let state = self.state.lock().map_err(poison)?;
        capital_gap(&state, &self.config, capital_native_micro)
    }

    #[doc = "Multipliers."] pub fn multipliers(&self, capital_native_micro: i128) -> Result<Multipliers, ObligationError> {
        let state = self.state.lock().map_err(poison)?;
        let phase = phase_from(&state, &self.config, capital_native_micro)?;
        let status = status_from(progress_ppm(&state, capital_native_micro)?);
        Ok(multiplier_table(phase, status))
    }

    #[doc = "Max trade risk native micro."] pub fn max_trade_risk_native_micro(&self, capital_native_micro: i128)
        -> Result<i128, ObligationError>
    {
        if capital_native_micro < 0 { return Err(ObligationError::invalid("capital cannot be negative")); }
        let state = self.state.lock().map_err(poison)?;
        let phase = phase_from(&state, &self.config, capital_native_micro)?;
        let status = status_from(progress_ppm(&state, capital_native_micro)?);
        let cap_ppm: i128 = match phase {
            Phase::Bootstrap => 50_000,
            Phase::Growth => 80_000,
            Phase::Approaching => 90_000,
            Phase::Sustainable => 100_000,
        };
        let modifier_ppm: i128 = match status {
            Status::Critical => 600_000,
            Status::Starving => 750_000,
            _ => RATE_SCALE,
        };
        checked_ratio(checked_ratio(capital_native_micro, cap_ppm)?, modifier_ppm)
    }

    #[doc = "Is velocity danger."] pub fn is_velocity_danger(&self) -> bool {
        self.state.lock().map(|state| velocity_danger(&state, &self.config)).unwrap_or(true)
    }

    #[doc = "Summary."] pub fn summary(&self, capital_native_micro: i128)
        -> Result<ObligationSummary, ObligationError>
    {
        let state = self.state.lock().map_err(poison)?;
        summary_from(&state, &self.config, capital_native_micro)
    }

    #[doc = "Status."] pub fn status(&self, capital_native_micro: i128)
        -> Result<ObligationStatus, ObligationError>
    {
        let state = self.state.lock().map_err(poison)?;
        Ok(ObligationStatus {
            component: "ObligationEngine",
            version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            summary: summary_from(&state, &self.config, capital_native_micro)?,
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms(),
        })
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), ObligationError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.flushed { return Ok(()); }
        while state.flush_in_progress { state = self.flush_cv.wait(state).map_err(poison)?; }
        state.shutting_down = true;
        state.flush_in_progress = true;
        drop(state);
        let result = self.persist().and_then(|_| self.persist_emergency()).and_then(|_| {
            let state = self.state.lock().map_err(poison)?;
            self.journal.log(&JournalEvent::Flushed {
                day: state.day.as_str().to_owned(),
                daily_profit_native_micro: state.daily_profit_native_micro,
                target_ppm: state.target_ppm,
                history_days: state.history.len(),
                wall_ms: unix_ms(),
                mono_ms: millis(self.started.elapsed()),
            }, self.config.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; } else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn rollover_if_needed(&self, capital_native_micro: i128) -> Result<(), ObligationError> {
        let today = self.calendar.current_day()?;
        let archive = {
            let state = self.state.lock().map_err(poison)?;
            if state.day == today { None } else {
                state.daily_target_native_micro.map(|target| HistoryEntry {
                    day: state.day.clone(),
                    profit_native_micro: state.daily_profit_native_micro,
                    target_native_micro: target,
                    met: state.daily_profit_native_micro >= target,
                })
            }
        };
        if let Some(entry) = archive {
            let (history, target_ppm) = {
                let state = self.state.lock().map_err(poison)?;
                (state.history.clone(), state.target_ppm)
            };
            let new_target = preview_calibration(&history, Some(&entry), &self.config, target_ppm);
            self.journal_first(JournalEvent::DayArchived {
                day: entry.day.as_str().to_owned(),
                profit_native_micro: entry.profit_native_micro,
                target_native_micro: entry.target_native_micro,
                met: entry.met,
                new_target_ppm: new_target,
                wall_ms: unix_ms(),
            })?;
            let mut state = self.state.lock().map_err(poison)?;
            state.history.push_back(entry);
            while state.history.len() > self.config.history_days { state.history.pop_front(); }
            let previous = state.target_ppm;
            state.target_ppm = calibrate(&state.history, &self.config, state.target_ppm);
            if previous != state.target_ppm {
                let met = state.history.iter().filter(|entry| entry.met).count() as i128;
                let rate = met * RATE_SCALE / state.history.len() as i128;
                drop(state);
                self.journal_first(JournalEvent::TargetCalibrated {
                    previous_ppm: previous, new_ppm: new_target,
                    met_rate_ppm: rate, window: self.config.history_days,
                    wall_ms: unix_ms(),
                })?;
                state = self.state.lock().map_err(poison)?;
            }
            state.day = today;
            state.daily_profit_native_micro = 0;
            state.daily_target_native_micro = None;
        }
        let mut state = self.state.lock().map_err(poison)?;
        if state.daily_target_native_micro.is_none() && capital_native_micro > 0 {
            state.daily_target_native_micro = Some(checked_ratio(capital_native_micro, state.target_ppm)?);
        }
        drop(state);
        self.persist()
    }

    fn persist(&self) -> Result<(), ObligationError> {
        let snapshot = {
            let state = self.state.lock().map_err(poison)?;
            StoredState {
                version: VERSION,
                day: state.day.clone(),
                daily_profit_native_micro: state.daily_profit_native_micro,
                daily_target_native_micro: state.daily_target_native_micro,
                target_ppm: state.target_ppm,
                history: state.history.iter().cloned().collect(),
                native_price_microusd: state.native_price_microusd,
                updated_wall_ms: unix_ms(),
            }
        };
        self.store.save_atomic(&snapshot, self.config.persistence_timeout)
    }

    fn persist_emergency(&self) -> Result<(), ObligationError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), ObligationError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(ObligationError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }

    fn ensure_running(&self) -> Result<(), ObligationError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(ObligationError::new(ErrorKind::ShuttingDown,
                "obligation engine is shut down", false))
        } else { Ok(()) }
    }
}

struct StatePreview {
    daily_profit_native_micro: i128,
    daily_target_native_micro: Option<i128>,
    target_ppm: i128,
    native_price_microusd: i128,
}
impl StatePreview {
    fn from_state(state: &State) -> Self {
        Self { daily_profit_native_micro: state.daily_profit_native_micro,
            daily_target_native_micro: state.daily_target_native_micro,
            target_ppm: state.target_ppm, native_price_microusd: state.native_price_microusd }
    }
}
struct PreviewSummary { daily_profit_native_micro: i128, phase: Phase, status: Status, progress_ppm: i128 }
fn preview_summary(state: &StatePreview, config: &ObligationConfig,
    capital: i128) -> Result<PreviewSummary, ObligationError> {
    let target = state.daily_target_native_micro
        .or_else(|| (capital > 0).then(|| capital * state.target_ppm / RATE_SCALE));
    let progress = match target { Some(value) if value > 0 => state.daily_profit_native_micro
        .checked_mul(RATE_SCALE).map(|p| p / value).ok_or_else(|| ObligationError::new(
            ErrorKind::Arithmetic, "progress overflow", false))?, _ => 0 };
    let sustainability = config.sustainability_microusd()?;
    let capital_usd = checked_native_to_usd(capital, state.native_price_microusd)?;
    let ratio = if sustainability > 0 { capital_usd * RATE_SCALE / sustainability } else { 0 };
    Ok(PreviewSummary { daily_profit_native_micro: state.daily_profit_native_micro,
        phase: phase_from_ratio(ratio, state.native_price_microusd),
        status: status_from(progress), progress_ppm: progress })
}
fn restore_state(state: &mut State, saved: StoredState, today: &DayKey,
    config: &ObligationConfig) -> Result<(), ObligationError> {
    if saved.target_ppm < config.min_target_ppm || saved.target_ppm > config.max_target_ppm
        || saved.history.len() > config.history_days
        || saved.native_price_microusd < 0
        || saved.history.iter().any(|entry| entry.target_native_micro <= 0)
    { return Err(ObligationError::new(ErrorKind::Persistence, "stored obligation state failed validation", false)); }
    state.target_ppm = saved.target_ppm;
    state.history = saved.history.into_iter().collect();
    state.native_price_microusd = saved.native_price_microusd;
    if &saved.day == today {
        state.day = saved.day;
        state.daily_profit_native_micro = saved.daily_profit_native_micro;
        state.daily_target_native_micro = saved.daily_target_native_micro;
    }
    Ok(())
}
fn summary_from(state: &State, config: &ObligationConfig, capital: i128)
    -> Result<ObligationSummary, ObligationError> {
    Ok(ObligationSummary { day: state.day.as_str().to_owned(),
        daily_profit_native_micro: state.daily_profit_native_micro,
        daily_target_native_micro: state.daily_target_native_micro,
        target_ppm: state.target_ppm,
        progress_ppm: progress_ppm(state, capital)?,
        capital_gap_microusd: capital_gap(state, config, capital)?,
        phase: phase_from(state, config, capital)?,
        status: status_from(progress_ppm(state, capital)?),
        velocity_danger: velocity_danger(state, config),
        history_days: state.history.len() })
}
fn progress_ppm(state: &State, capital: i128) -> Result<i128, ObligationError> {
    let target = state.daily_target_native_micro
        .or_else(|| (capital > 0).then(|| capital * state.target_ppm / RATE_SCALE));
    match target {
        Some(value) if value > 0 => state.daily_profit_native_micro.checked_mul(RATE_SCALE)
            .map(|profit| profit / value).ok_or_else(|| ObligationError::new(
                ErrorKind::Arithmetic, "progress calculation overflow", false)),
        _ => Ok(0),
    }
}
fn phase_from(state: &State, config: &ObligationConfig, capital: i128)
    -> Result<Phase, ObligationError> {
    if state.native_price_microusd <= 0 { return Ok(Phase::Bootstrap); }
    let usd = checked_native_to_usd(capital, state.native_price_microusd)?;
    let sustain = config.sustainability_microusd()?;
    let ratio = usd.checked_mul(RATE_SCALE).map(|value| value / sustain)
        .ok_or_else(|| ObligationError::new(ErrorKind::Arithmetic, "phase calculation overflow", false))?;
    Ok(phase_from_ratio(ratio, state.native_price_microusd))
}
fn phase_from_ratio(ratio: i128, price: i128) -> Phase {
    if price <= 0 || ratio < 100_000 { Phase::Bootstrap }
    else if ratio < 500_000 { Phase::Growth }
    else if ratio < 900_000 { Phase::Approaching }
    else { Phase::Sustainable }
}
fn status_from(progress: i128) -> Status {
    if progress < 0 { Status::Critical }
    else if progress < 250_000 { Status::Starving }
    else if progress < 600_000 { Status::Hungry }
    else if progress < 900_000 { Status::Working }
    else if progress < 1_200_000 { Status::Fed }
    else { Status::Thriving }
}
fn capital_gap(state: &State, config: &ObligationConfig, capital: i128)
    -> Result<i128, ObligationError> {
    let current = checked_native_to_usd(capital, state.native_price_microusd)?;
    Ok(config.sustainability_microusd()?.saturating_sub(current).max(0))
}
fn checked_native_to_usd(native_micro: i128, price_microusd: i128)
    -> Result<i128, ObligationError> {
    if native_micro < 0 || price_microusd < 0 { return Err(ObligationError::invalid("native value and price must be nonnegative")); }
    native_micro.checked_mul(price_microusd).map(|value| value / MONEY_SCALE)
        .ok_or_else(|| ObligationError::new(ErrorKind::Arithmetic, "currency conversion overflow", false))
}
fn checked_ratio(value: i128, ppm: i128) -> Result<i128, ObligationError> {
    value.checked_mul(ppm).map(|result| result / RATE_SCALE)
        .ok_or_else(|| ObligationError::new(ErrorKind::Arithmetic, "scaled multiplication overflow", false))
}
fn multiplier_table(phase: Phase, status: Status) -> Multipliers {
    if phase == Phase::Bootstrap {
        return match status {
            Status::Critical => Multipliers { min_profit_ppm:150_000,trail_ppm:350_000,size_ppm:550_000,confidence_points:-10 },
            Status::Starving => Multipliers { min_profit_ppm:250_000,trail_ppm:400_000,size_ppm:600_000,confidence_points:5 },
            Status::Hungry => Multipliers { min_profit_ppm:350_000,trail_ppm:500_000,size_ppm:700_000,confidence_points:5 },
            _ => Multipliers { min_profit_ppm:500_000,trail_ppm:650_000,size_ppm:800_000,confidence_points:3 },
        };
    }
    match status {
        Status::Critical => Multipliers { min_profit_ppm:200_000,trail_ppm:400_000,size_ppm:550_000,confidence_points:-10 },
        Status::Starving => Multipliers { min_profit_ppm:300_000,trail_ppm:500_000,size_ppm:700_000,confidence_points:5 },
        Status::Hungry => Multipliers { min_profit_ppm:550_000,trail_ppm:700_000,size_ppm:850_000,confidence_points:3 },
        Status::Working => Multipliers { min_profit_ppm:1_000_000,trail_ppm:1_000_000,size_ppm:1_000_000,confidence_points:0 },
        Status::Fed => Multipliers { min_profit_ppm:1_200_000,trail_ppm:1_100_000,size_ppm:1_000_000,confidence_points:0 },
        Status::Thriving => Multipliers { min_profit_ppm:1_600_000,trail_ppm:1_300_000,size_ppm:1_050_000,confidence_points:-5 },
    }
}
fn velocity_danger(state: &State, config: &ObligationConfig) -> bool {
    if state.velocity_count < 3 || state.native_price_microusd <= 0 { return false; }
    let count = state.velocity_count.min(5);
    let mut losses = 0usize;
    let mut total_native = 0i128;
    for index in 0..count {
        let value = state.velocity[(state.velocity_head + VELOCITY_RING_SIZE - 1 - index) & (VELOCITY_RING_SIZE - 1)];
        if value < 0 { losses += 1; total_native = total_native.saturating_add(value); }
    }
    let usd_loss = checked_native_to_usd(total_native.saturating_neg(), state.native_price_microusd).unwrap_or(i128::MAX);
    losses >= 4 || usd_loss > config.velocity_loss_alarm_microusd
}
fn recent_loss_microusd(state: &State) -> i128 {
    let count = state.velocity_count.min(5);
    let mut total = 0i128;
    for index in 0..count {
        let value = state.velocity[(state.velocity_head + VELOCITY_RING_SIZE - 1 - index) & (VELOCITY_RING_SIZE - 1)];
        if value < 0 { total = total.saturating_add(value); }
    }
    checked_native_to_usd(total.saturating_neg(), state.native_price_microusd).unwrap_or(i128::MAX)
}
fn calibrate(history: &VecDeque<HistoryEntry>, config: &ObligationConfig, current: i128) -> i128 {
    if history.len() < 3 { return current; }
    let met = history.iter().filter(|entry| entry.met).count() as i128;
    let rate = met * RATE_SCALE / history.len() as i128;
    if rate >= 750_000 {
        current.saturating_mul(RATE_SCALE + config.target_adjust_ppm) / RATE_SCALE
    } else if rate <= 300_000 {
        current.saturating_mul(RATE_SCALE - config.target_adjust_ppm) / RATE_SCALE
    } else { current }.clamp(config.min_target_ppm, config.max_target_ppm)
}
fn preview_calibration(history: &VecDeque<HistoryEntry>, entry: Option<&HistoryEntry>,
    config: &ObligationConfig, current: i128) -> i128 {
    let mut copy = history.clone();
    if let Some(value) = entry { copy.push_back(value.clone()); }
    while copy.len() > config.history_days { copy.pop_front(); }
    calibrate(&copy, config, current)
}
fn insert_idempotency(state: &mut State, key: String, capacity: usize) {
    if state.idempotency.insert(key.clone()) {
        state.idempotency_order.push_back(key);
        while state.idempotency_order.len() > capacity {
            if let Some(oldest) = state.idempotency_order.pop_front() { state.idempotency.remove(&oldest); }
        }
    }
}
fn validated(value: &str, max: usize) -> Result<String, ObligationError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(ObligationError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize { let mut n=max.min(value.len()); while !value.is_char_boundary(n){n-=1;} n }
fn poison<T>(_error: std::sync::PoisonError<T>) -> ObligationError {
    ObligationError::new(ErrorKind::Poisoned, "obligation-engine lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;

    struct TestCalendar(Mutex<DayKey>);
    impl Calendar for TestCalendar {
        fn current_day(&self) -> Result<DayKey, ObligationError> {
            Ok(self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone())
        }
    }
    struct TestStore;
    impl StateStore for TestStore {
        fn load_primary_or_backup(&self, _: Duration) -> Result<Option<StoredState>, ObligationError> {
            Ok(None)
        }
        fn save_atomic(&self, _: &StoredState, _: Duration) -> Result<(), ObligationError> { Ok(()) }
    }
    struct TestEmotions;
    impl EmotionSink for TestEmotions {
        fn notify(&self, _: EmotionAlert, _: Duration) -> Result<(), ObligationError> { Ok(()) }
    }
    struct TestJournal;
    impl Journal for TestJournal {
        fn log(&self, _: &JournalEvent, _: Duration) -> Result<(), ObligationError> { Ok(()) }
        fn persist_emergency_atomic(&self, _: &[JournalEvent], _: Duration) -> Result<(), ObligationError> { Ok(()) }
    }

    #[test]
    fn daily_rollover_reads_history_and_target_under_one_lock() {
        let calendar = Arc::new(TestCalendar(Mutex::new(DayKey::parse("2025-01-01").unwrap())));
        let engine = ObligationEngine::new(
            calendar.clone(),
            Arc::new(TestStore),
            Arc::new(TestEmotions),
            Arc::new(TestJournal),
            ObligationConfig::default(),
        ).unwrap();
        engine.record_trade("first-trade", 1, 100_000).unwrap();
        *calendar.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = DayKey::parse("2025-01-02").unwrap();
        engine.record_trade("next-day-trade", 1, 100_000).unwrap();
        assert_eq!(engine.status(100_000).unwrap().summary.day, "2025-01-02");
    }
}
