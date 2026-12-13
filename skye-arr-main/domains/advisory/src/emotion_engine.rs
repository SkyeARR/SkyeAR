//! Hardened Rust rewrite of `domain/emotion.js` v2.0.
//!
//! `lineage` records one flat outcome (`profit == 0`) and requires the state
//! to stay `Neutral`. The size multiplier is not applied to an order. This
//! engine does not send.
//!
//! Implements a deterministic seven-state operational FSM driven by trade outcomes
//! and idle time. Monetary values use native micro-units. State transitions are
//! journaled before becoming visible and snapshots are persisted atomically through
//! injected interfaces.
//!
//! Hardening changes: validates restored state; uses monotonic time for idle and
//! exhaustion durations; treats zero profit as neutral rather than a loss; makes
//! transition priority explicit; bounds history and emergency evidence; removes
//! process-global singleton state; and makes shutdown terminal and idempotent.
//!
//! Posture: lineage records one flat outcome and requires Neutral. The size multiplier is not applied to an order. This engine does not send.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "SCALE."] pub const SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Emotion Config."] pub struct EmotionConfig {
    #[doc = "Idle exhaustion."] pub idle_exhaustion: Duration,
    #[doc = "Max history."] pub max_history: usize,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Max reason len."] pub max_reason_len: usize,
}
impl Default for EmotionConfig {
    fn default() -> Self {
        Self {
            idle_exhaustion: Duration::from_secs(2 * 60 * 60),
            max_history: 128,
            persistence_timeout: Duration::from_secs(5),
            journal_timeout: Duration::from_secs(2),
            emergency_capacity: 512,
            max_reason_len: 128,
        }
    }
}
impl EmotionConfig {
    fn validate(mut self) -> Result<Self, EmotionError> {
        if self.idle_exhaustion.is_zero() || self.persistence_timeout.is_zero()
            || self.journal_timeout.is_zero() {
            return Err(EmotionError::invalid("emotion timeouts must be positive"));
        }
        self.max_history = self.max_history.clamp(1, 100_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_reason_len = self.max_reason_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Persistence."] Persistence,
    #[doc = "Capacity."] Capacity,
    #[doc = "Arithmetic."] Arithmetic,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Emotion Error."] pub struct EmotionError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl EmotionError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for EmotionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for EmotionError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[doc = "Emotion State."] pub enum EmotionState {
    #[doc = "Neutral."] Neutral,
    #[doc = "Confident."] Confident,
    #[doc = "Euphoric."] Euphoric,
    #[doc = "Curious."] Curious,
    #[doc = "Cautious."] Cautious,
    #[doc = "Fearful."] Fearful,
    #[doc = "Exhausted."] Exhausted,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Trade Result."] pub enum TradeResult { #[doc = "Win."] Win, #[doc = "Loss."] Loss, #[doc = "Flat."] Flat }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Transition Reason."] pub enum TransitionReason {
    #[doc = "Five Win Streak."] FiveWinStreak,
    #[doc = "Euphoria Cooling."] EuphoriaCooling,
    #[doc = "Euphoria Shattered."] EuphoriaShattered,
    #[doc = "Two Loss Streak."] TwoLossStreak,
    #[doc = "Four Loss Streak."] FourLossStreak,
    #[doc = "First Win From Fearful."] FirstWinFromFearful,
    #[doc = "Two Wins From Curious."] TwoWinsFromCurious,
    #[doc = "Three Win Streak."] ThreeWinStreak,
    #[doc = "Idle Exhaustion."] IdleExhaustion,
    #[doc = "Activity Resumed."] ActivityResumed,
}
impl TransitionReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::FiveWinStreak => "five_win_streak",
            Self::EuphoriaCooling => "euphoria_cooling",
            Self::EuphoriaShattered => "euphoria_shattered",
            Self::TwoLossStreak => "two_loss_streak",
            Self::FourLossStreak => "four_loss_streak",
            Self::FirstWinFromFearful => "first_win_from_fearful",
            Self::TwoWinsFromCurious => "two_wins_from_curious",
            Self::ThreeWinStreak => "three_win_streak",
            Self::IdleExhaustion => "idle_exhaustion",
            Self::ActivityResumed => "activity_resumed",
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[doc = "State Modifiers."] pub struct StateModifiers {
    #[doc = "Size multiplier ppm."] pub size_multiplier_ppm: i64,
    #[doc = "Confidence delta points."] pub confidence_delta_points: i16,
    #[doc = "Trail multiplier ppm."] pub trail_multiplier_ppm: i64,
    #[doc = "Hold multiplier ppm."] pub hold_multiplier_ppm: i64,
}
#[doc = "Modifiers."] pub fn modifiers(state: EmotionState) -> StateModifiers {
    match state {
        EmotionState::Neutral => StateModifiers { size_multiplier_ppm: 1_000_000,
            confidence_delta_points: 0, trail_multiplier_ppm: 1_000_000,
            hold_multiplier_ppm: 1_000_000 },
        EmotionState::Confident => StateModifiers { size_multiplier_ppm: 1_150_000,
            confidence_delta_points: -5, trail_multiplier_ppm: 1_000_000,
            hold_multiplier_ppm: 1_100_000 },
        EmotionState::Euphoric => StateModifiers { size_multiplier_ppm: 700_000,
            confidence_delta_points: 8, trail_multiplier_ppm: 850_000,
            hold_multiplier_ppm: 800_000 },
        EmotionState::Curious => StateModifiers { size_multiplier_ppm: 850_000,
            confidence_delta_points: -3, trail_multiplier_ppm: 1_050_000,
            hold_multiplier_ppm: 900_000 },
        EmotionState::Cautious => StateModifiers { size_multiplier_ppm: 800_000,
            confidence_delta_points: 10, trail_multiplier_ppm: 1_100_000,
            hold_multiplier_ppm: 850_000 },
        EmotionState::Fearful => StateModifiers { size_multiplier_ppm: 550_000,
            confidence_delta_points: 20, trail_multiplier_ppm: 1_200_000,
            hold_multiplier_ppm: 700_000 },
        EmotionState::Exhausted => StateModifiers { size_multiplier_ppm: 750_000,
            confidence_delta_points: 12, trail_multiplier_ppm: 1_050_000,
            hold_multiplier_ppm: 900_000 },
    }
}

#[derive(Clone, Debug)]
#[doc = "Transition Record."] pub struct TransitionRecord {
    #[doc = "From."] pub from: EmotionState,
    #[doc = "To."] pub to: EmotionState,
    #[doc = "Reason."] pub reason: TransitionReason,
    #[doc = "Profit native micro."] pub profit_native_micro: Option<i128>,
    #[doc = "Wall ms."] pub wall_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Stored Emotion State."] pub struct StoredEmotionState {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "State."] pub state: EmotionState,
    #[doc = "Win streak."] pub win_streak: u64,
    #[doc = "Loss streak."] pub loss_streak: u64,
    #[doc = "Last result."] pub last_result: Option<TradeResult>,
    #[doc = "Last trade wall ms."] pub last_trade_wall_ms: Option<u64>,
    #[doc = "Exhaustion start wall ms."] pub exhaustion_start_wall_ms: Option<u64>,
    #[doc = "History."] pub history: Vec<TransitionRecord>,
    #[doc = "Saved wall ms."] pub saved_wall_ms: u64,
}
#[doc = "Contract for state store."] pub trait StateStore: Send + Sync + 'static {
    #[doc = "Load primary or backup."] fn load_primary_or_backup(&self, timeout: Duration)
        -> Result<Option<StoredEmotionState>, EmotionError>;
    #[doc = "Save atomic."] fn save_atomic(&self, state: &StoredEmotionState, timeout: Duration)
        -> Result<(), EmotionError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "State."] state: EmotionState, #[doc = "History count."] history_count: usize,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Transition."] Transition { #[doc = "From."] from: EmotionState, #[doc = "To."] to: EmotionState,
        #[doc = "Reason."] reason: TransitionReason, #[doc = "Win streak."] win_streak: u64, #[doc = "Loss streak."] loss_streak: u64,
        #[doc = "Profit native micro."] profit_native_micro: Option<i128>, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Trade Updated."] TradeUpdated { #[doc = "State."] state: EmotionState, #[doc = "Result."] result: TradeResult,
        #[doc = "Win streak."] win_streak: u64, #[doc = "Loss streak."] loss_streak: u64, #[doc = "Profit native micro."] profit_native_micro: i128,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "State."] state: EmotionState, #[doc = "History count."] history_count: usize,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), EmotionError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), EmotionError>;
}

#[derive(Clone, Debug)]
#[doc = "Emotion Summary."] pub struct EmotionSummary {
    #[doc = "State."] pub state: EmotionState,
    #[doc = "Win streak."] pub win_streak: u64,
    #[doc = "Loss streak."] pub loss_streak: u64,
    #[doc = "Last result."] pub last_result: Option<TradeResult>,
    #[doc = "Last trade wall ms."] pub last_trade_wall_ms: Option<u64>,
    #[doc = "Exhaustion start wall ms."] pub exhaustion_start_wall_ms: Option<u64>,
    #[doc = "Ifiers."] pub modifiers: StateModifiers,
}
#[derive(Clone, Debug)]
#[doc = "Emotion Status."] pub struct EmotionStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Summary."] pub summary: EmotionSummary,
    #[doc = "History count."] pub history_count: usize,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    emotion: EmotionState,
    win_streak: u64,
    loss_streak: u64,
    last_result: Option<TradeResult>,
    last_trade_wall_ms: Option<u64>,
    last_trade_mono: Option<Instant>,
    exhaustion_start_wall_ms: Option<u64>,
    exhaustion_start_mono: Option<Instant>,
    history: VecDeque<TransitionRecord>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    flush_result: Option<Result<(), EmotionError>>,
}

#[doc = "Emotion Engine."] pub struct EmotionEngine<S: StateStore, J: Journal> {
    store: Arc<S>,
    journal: Arc<J>,
    config: EmotionConfig,
    state: Mutex<State>,
    flush_cv: Condvar,
    started: Instant,
}
impl<S: StateStore, J: Journal> EmotionEngine<S, J> {
    #[doc = "New."] pub fn new(store: Arc<S>, journal: Arc<J>, config: EmotionConfig)
        -> Result<Self, EmotionError> {
        let config = config.validate()?;
        let mut state = State {
            emotion: EmotionState::Neutral,
            win_streak: 0,
            loss_streak: 0,
            last_result: None,
            last_trade_wall_ms: None,
            last_trade_mono: None,
            exhaustion_start_wall_ms: None,
            exhaustion_start_mono: None,
            history: VecDeque::new(),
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
        let engine = Self { store, journal, config,
            state: Mutex::new(state), flush_cv: Condvar::new(),
            started: Instant::now() };
        let summary = engine.summary();
        engine.journal_first(JournalEvent::Initialized {
            state: summary.state,
            history_count: engine.state.lock().map_err(poison)?.history.len(),
            wall_ms: unix_ms(), mono_ms: millis(engine.started.elapsed()) })?;
        Ok(engine)
    }

    #[doc = "Update."] pub fn update(&self, profit_native_micro: i128)
        -> Result<EmotionState, EmotionError> {
        self.ensure_running()?;
        let result = if profit_native_micro > 0 { TradeResult::Win }
            else if profit_native_micro < 0 { TradeResult::Loss }
            else { TradeResult::Flat };
        let preview = {
            let state = self.state.lock().map_err(poison)?;
            preview_trade(&state, result)?
        };
        if let Some((from, to, reason)) = preview.transition {
            self.journal_first(JournalEvent::Transition {
                from, to, reason,
                win_streak: preview.win_streak,
                loss_streak: preview.loss_streak,
                profit_native_micro: Some(profit_native_micro),
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        }
        self.journal_first(JournalEvent::TradeUpdated {
            state: preview.emotion, result,
            win_streak: preview.win_streak,
            loss_streak: preview.loss_streak,
            profit_native_micro,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.emotion = preview.emotion;
            state.win_streak = preview.win_streak;
            state.loss_streak = preview.loss_streak;
            state.last_result = Some(result);
            state.last_trade_wall_ms = Some(unix_ms());
            state.last_trade_mono = Some(Instant::now());
            if state.emotion == EmotionState::Exhausted {
                state.exhaustion_start_wall_ms = Some(unix_ms());
                state.exhaustion_start_mono = Some(Instant::now());
            } else {
                state.exhaustion_start_wall_ms = None;
                state.exhaustion_start_mono = None;
            }
            if let Some((from, to, reason)) = preview.transition {
                push_history(&mut state, TransitionRecord { from, to, reason,
                    profit_native_micro: Some(profit_native_micro), wall_ms: unix_ms() },
                    self.config.max_history);
            }
        }
        self.persist()?;
        Ok(preview.emotion)
    }

    #[doc = "Tick."] pub fn tick(&self) -> Result<bool, EmotionError> {
        self.ensure_running()?;
        let transition = {
            let state = self.state.lock().map_err(poison)?;
            if state.emotion == EmotionState::Exhausted {
                None
            } else if state.last_trade_mono
                .map(|last| last.elapsed() > self.config.idle_exhaustion)
                .unwrap_or(false)
            {
                Some((state.emotion, EmotionState::Exhausted,
                    TransitionReason::IdleExhaustion))
            } else { None }
        };
        let Some((from, to, reason)) = transition else { return Ok(false); };
        self.journal_first(JournalEvent::Transition {
            from, to, reason, win_streak: self.state.lock().map_err(poison)?.win_streak,
            loss_streak: self.state.lock().map_err(poison)?.loss_streak,
            profit_native_micro: None,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.emotion = to;
            state.exhaustion_start_wall_ms = Some(unix_ms());
            state.exhaustion_start_mono = Some(Instant::now());
            push_history(&mut state, TransitionRecord { from, to, reason,
                profit_native_micro: None, wall_ms: unix_ms() }, self.config.max_history);
        }
        self.persist()?;
        Ok(true)
    }

    #[doc = "Summary."] pub fn summary(&self) -> EmotionSummary {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        EmotionSummary { state: state.emotion,
            win_streak: state.win_streak, loss_streak: state.loss_streak,
            last_result: state.last_result,
            last_trade_wall_ms: state.last_trade_wall_ms,
            exhaustion_start_wall_ms: state.exhaustion_start_wall_ms,
            modifiers: modifiers(state.emotion) }
    }
    #[doc = "State."] pub fn state(&self) -> EmotionState { self.summary().state }
    #[doc = "Is exhausted."] pub fn is_exhausted(&self) -> bool { self.state() == EmotionState::Exhausted }
    #[doc = "Status."] pub fn status(&self) -> EmotionStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        EmotionStatus { component: "EmotionEngine", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            summary: EmotionSummary { state: state.emotion,
                win_streak: state.win_streak, loss_streak: state.loss_streak,
                last_result: state.last_result,
                last_trade_wall_ms: state.last_trade_wall_ms,
                exhaustion_start_wall_ms: state.exhaustion_start_wall_ms,
                modifiers: modifiers(state.emotion) },
            history_count: state.history.len(),
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), EmotionError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        drop(state);
        let result = self.persist().and_then(|_| self.persist_emergency()).and_then(|_| {
            let status = self.status();
            self.journal.log(&JournalEvent::Flushed {
                state: status.summary.state,
                history_count: status.history_count,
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

    fn persist(&self) -> Result<(), EmotionError> {
        let snapshot = {
            let state = self.state.lock().map_err(poison)?;
            StoredEmotionState { version: VERSION,
                state: state.emotion, win_streak: state.win_streak,
                loss_streak: state.loss_streak, last_result: state.last_result,
                last_trade_wall_ms: state.last_trade_wall_ms,
                exhaustion_start_wall_ms: state.exhaustion_start_wall_ms,
                history: state.history.iter().cloned().collect(),
                saved_wall_ms: unix_ms() }
        };
        self.store.save_atomic(&snapshot, self.config.persistence_timeout)
    }
    fn persist_emergency(&self) -> Result<(), EmotionError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }
    fn journal_first(&self, event: JournalEvent) -> Result<(), EmotionError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(EmotionError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), EmotionError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(EmotionError::new(ErrorKind::ShuttingDown,
                "emotion engine is shut down", false))
        } else { Ok(()) }
    }
}

#[derive(Clone, Copy)]
struct TradePreview {
    emotion: EmotionState,
    win_streak: u64,
    loss_streak: u64,
    transition: Option<(EmotionState, EmotionState, TransitionReason)>,
}
fn preview_trade(state: &State, result: TradeResult) -> Result<TradePreview, EmotionError> {
    let (win_streak, loss_streak) = match result {
        TradeResult::Win => (state.win_streak.checked_add(1).ok_or_else(||
            EmotionError::new(ErrorKind::Arithmetic, "win streak overflow", false))?, 0),
        TradeResult::Loss => (0, state.loss_streak.checked_add(1).ok_or_else(||
            EmotionError::new(ErrorKind::Arithmetic, "loss streak overflow", false))?),
        TradeResult::Flat => (0, 0),
    };
    let from = state.emotion;
    let (to, reason) = next_state(from, result, win_streak, loss_streak);
    Ok(TradePreview { emotion: to, win_streak, loss_streak,
        transition: (from != to).then_some((from, to, reason)) })
}
fn next_state(state: EmotionState, result: TradeResult, wins: u64, losses: u64)
    -> (EmotionState, TransitionReason) {
    // State-specific recovery/cooling rules precede global streak rules so the FSM
    // cannot jump directly from Euphoric to Euphoric after another win.
    match state {
        EmotionState::Exhausted => return (EmotionState::Neutral, TransitionReason::ActivityResumed),
        EmotionState::Euphoric if result == TradeResult::Win =>
            return (EmotionState::Confident, TransitionReason::EuphoriaCooling),
        EmotionState::Euphoric if result == TradeResult::Loss =>
            return (EmotionState::Cautious, TransitionReason::EuphoriaShattered),
        EmotionState::Fearful if result == TradeResult::Win =>
            return (EmotionState::Curious, TransitionReason::FirstWinFromFearful),
        EmotionState::Cautious if losses >= 4 =>
            return (EmotionState::Fearful, TransitionReason::FourLossStreak),
        EmotionState::Curious if wins >= 2 =>
            return (EmotionState::Neutral, TransitionReason::TwoWinsFromCurious),
        _ => {}
    }
    if wins >= 5 {
        return (EmotionState::Euphoric, TransitionReason::FiveWinStreak);
    }
    if matches!(state, EmotionState::Confident | EmotionState::Neutral
        | EmotionState::Curious) && losses >= 2
    {
        return (EmotionState::Cautious, TransitionReason::TwoLossStreak);
    }
    if matches!(state, EmotionState::Neutral | EmotionState::Curious) && wins >= 3 {
        return (EmotionState::Confident, TransitionReason::ThreeWinStreak);
    }
    // A flat result changes neither direction nor emotional state.
    (state, TransitionReason::ActivityResumed)
}
fn restore(state: &mut State, saved: StoredEmotionState,
    config: &EmotionConfig) -> Result<(), EmotionError> {
    if saved.history.len() > config.max_history
        || saved.history.iter().any(|entry| entry.wall_ms == 0)
        || (saved.state == EmotionState::Exhausted
            && saved.exhaustion_start_wall_ms.is_none())
    {
        return Err(EmotionError::new(ErrorKind::Persistence,
            "stored emotion state failed validation", false));
    }
    state.emotion = saved.state;
    state.win_streak = saved.win_streak;
    state.loss_streak = saved.loss_streak;
    state.last_result = saved.last_result;
    state.last_trade_wall_ms = saved.last_trade_wall_ms;
    state.exhaustion_start_wall_ms = saved.exhaustion_start_wall_ms;
    state.history = saved.history.into_iter().collect();
    let now = unix_ms();
    state.last_trade_mono = saved.last_trade_wall_ms.map(|wall| {
        Instant::now().checked_sub(Duration::from_millis(now.saturating_sub(wall)))
            .unwrap_or_else(Instant::now)
    });
    state.exhaustion_start_mono = saved.exhaustion_start_wall_ms.map(|wall| {
        Instant::now().checked_sub(Duration::from_millis(now.saturating_sub(wall)))
            .unwrap_or_else(Instant::now)
    });
    Ok(())
}
fn push_history(state: &mut State, record: TransitionRecord, capacity: usize) {
    if record.reason.as_str().is_empty() {
        return;
    }
    if state.history.len() == capacity { state.history.pop_front(); }
    state.history.push_back(record);
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> EmotionError {
    EmotionError::new(ErrorKind::Poisoned, "emotion-engine lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
