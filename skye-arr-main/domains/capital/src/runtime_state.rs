//! Canonical runtime state with journal-first, single-writer mutations.
//!
//! All monetary values use unsigned atomic units. Persistence and journaling are
//! injected ports. Position, pending-evaluation, and nonce mutations use the same
//! serialized path as capital mutations, preserving the zero-loss invariant.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "3.0-rust";

#[derive(Clone, Debug)]
pub struct StatePolicy {
    pub history_capacity: usize,
    pub closed_capacity: usize,
    pub position_capacity: usize,
    pub pending_capacity: usize,
    pub journal_timeout: Duration,
    pub persistence_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for StatePolicy {
    fn default() -> Self {
        Self { history_capacity: 100, closed_capacity: 500,
            position_capacity: 10_000, pending_capacity: 100_000,
            journal_timeout: Duration::from_secs(2),
            persistence_timeout: Duration::from_secs(5),
            max_identifier_len: 256 }
    }
}
impl StatePolicy {
    fn validate(mut self) -> Result<Self, StateError> {
        if self.journal_timeout.is_zero() || self.persistence_timeout.is_zero() {
            return Err(StateError::invalid("state timeouts must be positive"));
        }
        self.history_capacity = self.history_capacity.clamp(1, 100_000);
        self.closed_capacity = self.closed_capacity.clamp(1, 1_000_000);
        self.position_capacity = self.position_capacity.clamp(1, 1_000_000);
        self.pending_capacity = self.pending_capacity.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase { Idle, Scanning, Trading, Paused, Halted }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, InsufficientCapital, Capacity, Persistence,
    ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct StateError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl StateError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for StateError {}

#[derive(Clone, Debug)]
pub struct Position {
    pub asset_id: String,
    pub quantity_atomic: u128,
    pub cost_atomic: u128,
    pub attributes: BTreeMap<String, String>,
    pub opened_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct ClosedTrade {
    pub asset_id: String,
    pub pnl_atomic: i128,
    pub proceeds_atomic: u128,
    pub closed_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct PendingEvaluation {
    pub evaluation_id: String,
    pub payload_digest: [u8; 32],
    pub created_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct PendingNonce {
    pub operation_id: String,
    pub nonce: u64,
    pub created_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub operation: String,
    pub reason: String,
    pub detail: BTreeMap<String, String>,
    pub wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct StoredRuntimeState {
    pub version: &'static str,
    pub phase: Phase,
    pub starting_capital_atomic: u128,
    pub trade_capital_atomic: u128,
    pub total_bought_atomic: u128,
    pub total_returned_atomic: u128,
    pub total_paid_out_atomic: u128,
    pub daily_loss_atomic: u128,
    pub daily_loss_day: Option<u64>,
    pub closed: Vec<ClosedTrade>,
    pub saved_wall_ms: u64,
}
pub trait StateStore: Send + Sync + 'static {
    fn load(&self, timeout: Duration) -> Result<Option<StoredRuntimeState>, StateError>;
    fn save_atomic(&self, state: &StoredRuntimeState, timeout: Duration)
        -> Result<(), StateError>;
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { phase: Phase, trade_capital_atomic: u128,
        position_count: usize, init_ms: u64, wall_ms: u64, mono_ms: u64 },
    Mutation { operation: String, reason: String,
        detail: BTreeMap<String, String>, wall_ms: u64, mono_ms: u64 },
    PositionOpened { asset_id: String, wall_ms: u64, mono_ms: u64 },
    PositionClosed { asset_id: String, pnl_atomic: Option<i128>,
        wall_ms: u64, mono_ms: u64 },
    Flushed { phase: Phase, trade_capital_atomic: u128,
        positions: usize, wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), StateError>;
}

#[derive(Clone, Debug)]
pub struct StateSnapshot {
    pub phase: Phase,
    pub running: bool,
    pub start_wall_ms: Option<u64>,
    pub starting_capital_atomic: u128,
    pub trade_capital_atomic: u128,
    pub capital_in_use_atomic: u128,
    pub total_bought_atomic: u128,
    pub total_returned_atomic: u128,
    pub total_paid_out_atomic: u128,
    pub daily_loss_atomic: u128,
    pub position_count: usize,
    pub closed_count: usize,
    pub pending_evaluations: usize,
    pub pending_nonces: usize,
    pub pnl_atomic: i128,
    pub history_size: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct RuntimeStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub phase: Phase,
    pub running: bool,
    pub healthy: bool,
    pub shutting_down: bool,
    pub trade_capital_atomic: u128,
    pub capital_in_use_atomic: u128,
    pub positions: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    phase: Phase,
    running: bool,
    start_wall_ms: Option<u64>,
    starting_capital: u128,
    trade_capital: u128,
    capital_in_use: u128,
    total_bought: u128,
    total_returned: u128,
    total_paid_out: u128,
    daily_loss: u128,
    daily_loss_day: Option<u64>,
    positions: HashMap<String, Position>,
    closed: VecDeque<ClosedTrade>,
    pending_evaluations: HashMap<String, PendingEvaluation>,
    pending_nonces: HashMap<String, PendingNonce>,
    history: VecDeque<HistoryEntry>,
    mutating: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), StateError>>,
}

pub struct RuntimeState {
    store: Arc<dyn StateStore>,
    journal: Arc<dyn Journal>,
    policy: StatePolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl RuntimeState {
    pub fn new(store: Arc<dyn StateStore>, journal: Arc<dyn Journal>,
        policy: StatePolicy) -> Result<Self, StateError> {
        let policy = policy.validate()?;
        let started = Instant::now();
        let saved = store.load(policy.persistence_timeout)?;
        let runtime = Self { store, journal, policy: policy.clone(),
            state: Mutex::new(State {
                phase: saved.as_ref().map(|value| value.phase).unwrap_or(Phase::Idle),
                running: false, start_wall_ms: None,
                starting_capital: saved.as_ref().map(|v| v.starting_capital_atomic).unwrap_or(0),
                trade_capital: saved.as_ref().map(|v| v.trade_capital_atomic).unwrap_or(0),
                capital_in_use: 0,
                total_bought: saved.as_ref().map(|v| v.total_bought_atomic).unwrap_or(0),
                total_returned: saved.as_ref().map(|v| v.total_returned_atomic).unwrap_or(0),
                total_paid_out: saved.as_ref().map(|v| v.total_paid_out_atomic).unwrap_or(0),
                daily_loss: saved.as_ref().map(|v| v.daily_loss_atomic).unwrap_or(0),
                daily_loss_day: saved.as_ref().and_then(|v| v.daily_loss_day),
                positions: HashMap::new(),
                closed: saved.map(|v| v.closed.into_iter().rev()
                    .take(policy.closed_capacity).collect::<Vec<_>>().into_iter().rev().collect())
                    .unwrap_or_default(),
                pending_evaluations: HashMap::new(), pending_nonces: HashMap::new(),
                history: VecDeque::with_capacity(policy.history_capacity),
                mutating: false, shutting_down: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started };
        let snapshot = runtime.snapshot();
        runtime.journal.append(&JournalEvent::Initialized { phase: snapshot.phase,
            trade_capital_atomic: snapshot.trade_capital_atomic,
            position_count: snapshot.position_count, init_ms: millis(started.elapsed()),
            wall_ms: unix_ms(), mono_ms: millis(started.elapsed()) },
            runtime.policy.journal_timeout)?;
        Ok(runtime)
    }

    pub fn boot(&self, capital: u128) -> Result<(), StateError> {
        self.mutate("boot", "runtime_boot", |state| {
            state.running = true; state.start_wall_ms = Some(unix_ms());
            state.starting_capital = capital; state.trade_capital = capital;
            state.capital_in_use = 0; state.phase = Phase::Idle; Ok(())
        })
    }
    pub fn set_phase(&self, phase: Phase) -> Result<(), StateError> {
        self.mutate("set_phase", "phase_change", |state| { state.phase = phase; Ok(()) })
    }
    pub fn set_capital(&self, amount: u128, reason: &str) -> Result<(), StateError> {
        self.mutate("set_capital", reason, |state| { state.trade_capital = amount; Ok(()) })
    }
    pub fn debit_capital(&self, amount: u128, reason: &str) -> Result<(), StateError> {
        if amount == 0 { return Err(StateError::invalid("debit amount must be positive")); }
        self.mutate("debit_capital", reason, |state| {
            state.trade_capital = state.trade_capital.checked_sub(amount)
                .ok_or_else(|| StateError::new(ErrorKind::InsufficientCapital,
                    "insufficient trade capital", false))?;
            state.capital_in_use = state.capital_in_use.checked_add(amount)
                .ok_or_else(|| StateError::new(ErrorKind::InvalidInput, "capital-in-use overflow", false))?;
            state.total_bought = state.total_bought.checked_add(amount)
                .ok_or_else(|| StateError::new(ErrorKind::InvalidInput, "total-bought overflow", false))?;
            Ok(())
        })
    }
    pub fn credit_capital(&self, amount: u128, reason: &str) -> Result<(), StateError> {
        self.mutate("credit_capital", reason, |state| {
            state.trade_capital = state.trade_capital.checked_add(amount)
                .ok_or_else(|| StateError::new(ErrorKind::InvalidInput, "trade-capital overflow", false))?;
            state.capital_in_use = state.capital_in_use.saturating_sub(amount);
            state.total_returned = state.total_returned.checked_add(amount)
                .ok_or_else(|| StateError::new(ErrorKind::InvalidInput, "total-returned overflow", false))?;
            Ok(())
        })
    }
    pub fn record_payout(&self, amount: u128) -> Result<(), StateError> {
        self.mutate("record_payout", "payout", |state| {
            state.total_paid_out = state.total_paid_out.checked_add(amount)
                .ok_or_else(|| StateError::new(ErrorKind::InvalidInput, "payout overflow", false))?; Ok(())
        })
    }
    pub fn record_daily_loss(&self, amount: u128, utc_day: u64) -> Result<(), StateError> {
        self.mutate("record_daily_loss", "loss", |state| {
            state.daily_loss = if state.daily_loss_day == Some(utc_day) {
                state.daily_loss.checked_add(amount).ok_or_else(||
                    StateError::new(ErrorKind::InvalidInput, "daily-loss overflow", false))?
            } else { amount };
            state.daily_loss_day = Some(utc_day); Ok(())
        })
    }

    pub fn add_position(&self, position: Position) -> Result<(), StateError> {
        let asset = validated(&position.asset_id, self.policy.max_identifier_len)?;
        let asset_for_event = asset.clone();
        self.mutate_with_event("add_position", "position_opened", |state| {
            if !state.positions.contains_key(&asset)
                && state.positions.len() >= self.policy.position_capacity {
                return Err(StateError::new(ErrorKind::Capacity, "position capacity exceeded", false));
            }
            state.positions.insert(asset.clone(), position); Ok(())
        }, |now, mono| JournalEvent::PositionOpened { asset_id: asset_for_event, wall_ms: now, mono_ms: mono })
    }
    pub fn update_position(&self, asset_id: &str, quantity: u128,
        cost: u128, attributes: BTreeMap<String,String>) -> Result<bool, StateError> {
        let asset = validated(asset_id, self.policy.max_identifier_len)?;
        let mut updated = false;
        self.mutate("update_position", "position_update", |state| {
            if let Some(position) = state.positions.get_mut(&asset) {
                position.quantity_atomic = quantity; position.cost_atomic = cost;
                position.attributes = attributes; updated = true;
            }
            Ok(())
        })?;
        Ok(updated)
    }
    pub fn remove_position(&self, asset_id: &str,
        trade: Option<ClosedTrade>) -> Result<bool, StateError> {
        let asset = validated(asset_id, self.policy.max_identifier_len)?;
        let asset_for_event = asset.clone();
        let pnl = trade.as_ref().map(|value| value.pnl_atomic);
        let mut removed = false;
        self.mutate_with_event("remove_position", "position_closed", |state| {
            removed = state.positions.remove(&asset).is_some();
            if let Some(record) = trade {
                state.closed.push_back(record);
                while state.closed.len() > self.policy.closed_capacity { state.closed.pop_front(); }
            }
            Ok(())
        }, |now, mono| JournalEvent::PositionClosed {
            asset_id: asset_for_event, pnl_atomic: pnl, wall_ms: now, mono_ms: mono })?;
        Ok(removed)
    }

    pub fn put_pending_evaluation(&self, value: PendingEvaluation) -> Result<(), StateError> {
        let id = validated(&value.evaluation_id, self.policy.max_identifier_len)?;
        self.mutate("put_pending_evaluation", "pending_evaluation", |state| {
            if !state.pending_evaluations.contains_key(&id)
                && state.pending_evaluations.len() >= self.policy.pending_capacity {
                return Err(StateError::new(ErrorKind::Capacity, "pending evaluation capacity exceeded", false));
            }
            state.pending_evaluations.insert(id, value); Ok(())
        })
    }
    pub fn remove_pending_evaluation(&self, id: &str) -> Result<bool, StateError> {
        let id = validated(id, self.policy.max_identifier_len)?; let mut removed = false;
        self.mutate("remove_pending_evaluation", "pending_evaluation_complete", |state| {
            removed = state.pending_evaluations.remove(&id).is_some(); Ok(())
        })?; Ok(removed)
    }
    pub fn put_pending_nonce(&self, value: PendingNonce) -> Result<(), StateError> {
        let id = validated(&value.operation_id, self.policy.max_identifier_len)?;
        self.mutate("put_pending_nonce", "pending_nonce", |state| {
            if !state.pending_nonces.contains_key(&id)
                && state.pending_nonces.len() >= self.policy.pending_capacity {
                return Err(StateError::new(ErrorKind::Capacity, "pending nonce capacity exceeded", false));
            }
            state.pending_nonces.insert(id, value); Ok(())
        })
    }
    pub fn remove_pending_nonce(&self, id: &str) -> Result<bool, StateError> {
        let id = validated(id, self.policy.max_identifier_len)?; let mut removed = false;
        self.mutate("remove_pending_nonce", "nonce_complete", |state| {
            removed = state.pending_nonces.remove(&id).is_some(); Ok(())
        })?; Ok(removed)
    }
    pub fn stop(&self) -> Result<(), StateError> {
        self.mutate("stop", "runtime_stop", |state| {
            state.running = false; state.phase = Phase::Halted; Ok(())
        })
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        let pnl = i128::try_from(state.total_returned).unwrap_or(i128::MAX)
            .saturating_sub(i128::try_from(state.total_bought).unwrap_or(i128::MAX));
        StateSnapshot { phase: state.phase, running: state.running,
            start_wall_ms: state.start_wall_ms,
            starting_capital_atomic: state.starting_capital,
            trade_capital_atomic: state.trade_capital,
            capital_in_use_atomic: state.capital_in_use,
            total_bought_atomic: state.total_bought,
            total_returned_atomic: state.total_returned,
            total_paid_out_atomic: state.total_paid_out,
            daily_loss_atomic: state.daily_loss,
            position_count: state.positions.len(), closed_count: state.closed.len(),
            pending_evaluations: state.pending_evaluations.len(),
            pending_nonces: state.pending_nonces.len(), pnl_atomic: pnl,
            history_size: state.history.len(),
            uptime_ms: state.start_wall_ms.map(|start| unix_ms().saturating_sub(start)).unwrap_or(0),
            wall_ms: unix_ms() }
    }
    pub fn positions(&self) -> Vec<Position> {
        self.state.lock().map(|state| state.positions.values().cloned().collect()).unwrap_or_default()
    }
    pub fn closed(&self) -> Vec<ClosedTrade> {
        self.state.lock().map(|state| state.closed.iter().cloned().collect()).unwrap_or_default()
    }
    pub fn history(&self) -> Vec<HistoryEntry> {
        self.state.lock().map(|state| state.history.iter().cloned().collect()).unwrap_or_default()
    }
    pub fn status(&self) -> RuntimeStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        RuntimeStatus { component: "RuntimeState", version: VERSION,
            phase: state.phase, running: state.running,
            healthy: !state.shutting_down, shutting_down: state.shutting_down,
            trade_capital_atomic: state.trade_capital,
            capital_in_use_atomic: state.capital_in_use,
            positions: state.positions.len(), uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), StateError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true; state.flush_in_progress = true;
        while state.mutating { state = self.state_cv.wait(state).map_err(poison)?; }
        let event = JournalEvent::Flushed { phase: state.phase,
            trade_capital_atomic: state.trade_capital, positions: state.positions.len(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) };
        let snapshot = stored(&state);
        drop(state);
        let result = self.journal.append(&event, self.policy.journal_timeout)
            .and_then(|_| self.store.save_atomic(&snapshot, self.policy.persistence_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false; state.flush_result = Some(result.clone());
        self.flush_cv.notify_all(); result
    }

    fn mutate<F>(&self, operation: &str, reason: &str, change: F) -> Result<(), StateError>
    where F: FnOnce(&mut State) -> Result<(), StateError> {
        self.mutate_with_event(operation, reason, change, |now, mono| JournalEvent::Mutation {
            operation: operation.into(), reason: reason.into(), detail: BTreeMap::new(),
            wall_ms: now, mono_ms: mono })
    }
    fn mutate_with_event<F,E>(&self, operation: &str, reason: &str,
        change: F, event: E) -> Result<(), StateError>
    where F: FnOnce(&mut State) -> Result<(), StateError>,
          E: FnOnce(u64,u64) -> JournalEvent {
        let mut state = self.state.lock().map_err(poison)?;
        while state.mutating && !state.shutting_down {
            state = self.state_cv.wait(state).map_err(poison)?;
        }
        if state.shutting_down { return Err(StateError::new(ErrorKind::ShuttingDown,
            "runtime state is shutting down", false)); }
        state.mutating = true;
        let journal_event = event(unix_ms(), millis(self.started.elapsed()));
        drop(state);
        if let Err(error) = self.journal.append(&journal_event, self.policy.journal_timeout) {
            let mut state = self.state.lock().map_err(poison)?;
            state.mutating = false; self.state_cv.notify_all(); return Err(error);
        }
        let mut state = self.state.lock().map_err(poison)?;
        if let Err(error) = change(&mut state) {
            state.mutating = false; self.state_cv.notify_all(); return Err(error);
        }
        push_history(&mut state, HistoryEntry { operation: operation.into(),
            reason: reason.into(), detail: BTreeMap::new(), wall_ms: unix_ms() },
            self.policy.history_capacity);
        let snapshot = stored(&state);
        drop(state);
        let result = self.store.save_atomic(&snapshot, self.policy.persistence_timeout);
        let mut state = self.state.lock().map_err(poison)?;
        state.mutating = false; self.state_cv.notify_all();
        result
    }
}

fn stored(state: &State) -> StoredRuntimeState {
    StoredRuntimeState { version: VERSION, phase: state.phase,
        starting_capital_atomic: state.starting_capital,
        trade_capital_atomic: state.trade_capital,
        total_bought_atomic: state.total_bought,
        total_returned_atomic: state.total_returned,
        total_paid_out_atomic: state.total_paid_out,
        daily_loss_atomic: state.daily_loss, daily_loss_day: state.daily_loss_day,
        closed: state.closed.iter().cloned().collect(), saved_wall_ms: unix_ms() }
}
fn push_history(state: &mut State, value: HistoryEntry, capacity: usize) {
    state.history.push_back(value); while state.history.len() > capacity { state.history.pop_front(); }
}
fn validated(value: &str, max: usize) -> Result<String, StateError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(StateError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max; while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end); value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> StateError {
    StateError::new(ErrorKind::Poisoned, "runtime-state lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
