//! Venue-neutral position exit manager.
//!
//! Evaluates tracked positions against take-profit ladders, trailing stops,
//! volatility and time exits, hard stops, creator risk, migration progress, and
//! crowding signals. Execution, price discovery, balances, risk monitoring,
//! persistence, and event delivery are injected ports.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.0-rust";
pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
pub struct ExitPolicy {
    pub enabled: bool,
    pub position_capacity: usize,
    pub history_capacity: usize,
    pub trailing_activation_ppm: i64,
    pub trailing_drawdown_ppm: i64,
    pub promoted_drawdown_ppm: i64,
    pub stable_time_limit: Duration,
    pub stable_minimum_gain_ppm: i64,
    pub hard_stop_loss_ppm: i64,
    pub creator_sale_threshold_ppm: i64,
    pub balance_drift_threshold_ppm: i64,
    pub migration_hold_threshold_ppm: i64,
    pub crowding_threshold_ppm: i64,
    pub crowding_minimum_gain_ppm: i64,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for ExitPolicy {
    fn default() -> Self {
        Self { enabled: true, position_capacity: 50, history_capacity: 512,
            trailing_activation_ppm: 500_000, trailing_drawdown_ppm: 200_000,
            promoted_drawdown_ppm: 150_000,
            stable_time_limit: Duration::from_secs(5 * 60),
            stable_minimum_gain_ppm: 1_000_000,
            hard_stop_loss_ppm: -500_000,
            creator_sale_threshold_ppm: 100_000,
            balance_drift_threshold_ppm: 50_000,
            migration_hold_threshold_ppm: 950_000,
            crowding_threshold_ppm: 850_000,
            crowding_minimum_gain_ppm: 300_000,
            journal_timeout: Duration::from_secs(2), max_identifier_len: 256 }
    }
}
impl ExitPolicy {
    fn validate(mut self) -> Result<Self, ExitError> {
        let rates = [self.trailing_activation_ppm, self.trailing_drawdown_ppm,
            self.promoted_drawdown_ppm, self.stable_minimum_gain_ppm,
            self.creator_sale_threshold_ppm, self.balance_drift_threshold_ppm,
            self.migration_hold_threshold_ppm, self.crowding_threshold_ppm,
            self.crowding_minimum_gain_ppm];
        if rates.iter().any(|v| !(0..=PPM_SCALE).contains(v))
            || !(-PPM_SCALE..=0).contains(&self.hard_stop_loss_ppm)
            || self.stable_time_limit.is_zero() || self.journal_timeout.is_zero() {
            return Err(ExitError::invalid("invalid position-exit policy"));
        }
        self.position_capacity = self.position_capacity.clamp(1, 100_000);
        self.history_capacity = self.history_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, Pricing, Balance, Risk, Routing, Execution,
    Persistence, Capacity, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct ExitError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl ExitError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for ExitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for ExitError {}

#[derive(Clone, Debug)]
pub struct TakeProfitLevel {
    pub target_multiple_ppm: i64,
    pub quantity_atomic: u128,
    pub triggered: bool,
}
#[derive(Clone, Debug)]
pub struct Position {
    pub position_id: String,
    pub asset_id: String,
    pub symbol: String,
    pub creator_id: Option<String>,
    pub entry_price_atomic: u128,
    pub quantity_atomic: u128,
    pub cost_atomic: u128,
    pub entered_wall_ms: u64,
    pub promoted: bool,
    pub highest_price_atomic: u128,
    pub take_profit_levels: Vec<TakeProfitLevel>,
    pub creator_last_balance_atomic: Option<u128>,
    pub last_sequence: u64,
}
#[derive(Clone, Debug)]
pub struct TrackPositionRequest {
    pub position_id: String,
    pub asset_id: String,
    pub symbol: String,
    pub creator_id: Option<String>,
    pub entry_price_atomic: u128,
    pub quantity_atomic: u128,
    pub cost_atomic: u128,
    pub entered_wall_ms: u64,
    pub promoted: bool,
}
#[derive(Clone, Debug)]
pub struct MarketSnapshot {
    pub price_atomic: u128,
    pub migration_progress_ppm: i64,
    pub crowding_score_ppm: i64,
    pub sequence: u64,
    pub observed_wall_ms: u64,
}
pub trait MarketMonitor: Send + Sync + 'static {
    fn snapshot(&self, asset_id: &str) -> Result<MarketSnapshot, ExitError>;
}
#[derive(Clone, Debug)]
pub struct RiskSnapshot {
    pub liquidity_removed: bool,
    pub creator_balance_atomic: Option<u128>,
    pub creator_sale_ppm: Option<i64>,
    pub transaction_id: Option<String>,
}
pub trait CreatorRiskMonitor: Send + Sync + 'static {
    fn subscribe(&self, creator_id: &str, asset_id: &str) -> Result<(), ExitError>;
    fn unsubscribe(&self, creator_id: &str, asset_id: &str) -> Result<(), ExitError>;
    fn snapshot(&self, position: &Position) -> Result<RiskSnapshot, ExitError>;
}
pub trait BalanceVerifier: Send + Sync + 'static {
    fn position_balance(&self, asset_id: &str) -> Result<u128, ExitError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitReason {
    TakeProfit,
    TrailingStop,
    Volatility,
    TimeLimit,
    HardStop,
    CreatorSale,
    LiquidityRemoved,
    Crowding,
}
#[derive(Clone, Debug)]
pub struct ExitIntent {
    pub operation_id: String,
    pub position_id: String,
    pub asset_id: String,
    pub quantity_atomic: u128,
    pub observed_price_atomic: u128,
    pub reason: ExitReason,
}
#[derive(Clone, Debug)]
pub struct ExitReceipt {
    pub transaction_id: String,
    pub sold_quantity_atomic: u128,
    pub proceeds_atomic: u128,
    pub fee_atomic: u128,
    pub confirmed: bool,
}
pub trait ExitExecutor: Send + Sync + 'static {
    fn execute(&self, intent: &ExitIntent) -> Result<ExitReceipt, ExitError>;
}
pub trait ExitSink: Send + Sync + 'static {
    fn exited(&self, position: &Position, intent: &ExitIntent,
        receipt: &ExitReceipt, pnl_atomic: i128) -> Result<(), ExitError>;
}

#[derive(Clone, Debug, Default)]
pub struct ExitStats {
    pub tracked: u64,
    pub evaluations: u64,
    pub total_exits: u64,
    pub total_profit_atomic: u128,
    pub total_loss_atomic: u128,
    pub threats_detected: u64,
    pub errors: u64,
}
#[derive(Clone, Debug)]
pub enum EvaluationOutcome {
    Held,
    Exited { reason: ExitReason, receipt: ExitReceipt },
    Missing,
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { enabled: bool, wall_ms: u64, mono_ms: u64 },
    PositionTracked { position_id: String, asset_id: String,
        quantity_atomic: u128, cost_atomic: u128, wall_ms: u64, mono_ms: u64 },
    ExitIntent { intent: ExitIntent, wall_ms: u64, mono_ms: u64 },
    ExitCompleted { intent: ExitIntent, receipt: ExitReceipt,
        pnl_atomic: i128, latency_ms: u64, wall_ms: u64, mono_ms: u64 },
    Flushed { stats: ExitStats, wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ExitError>;
}
#[derive(Clone, Debug)]
pub struct ExitManagerStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub enabled: bool,
    pub shutting_down: bool,
    pub positions: usize,
    pub active_exits: usize,
    pub stats: ExitStats,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    positions: HashMap<String, Position>,
    active_exits: HashSet<String>,
    history: VecDeque<EvaluationOutcome>,
    stats: ExitStats,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), ExitError>>,
}

pub struct PositionExitManager {
    market: Arc<dyn MarketMonitor>,
    creator_risk: Arc<dyn CreatorRiskMonitor>,
    balances: Arc<dyn BalanceVerifier>,
    executor: Arc<dyn ExitExecutor>,
    sink: Arc<dyn ExitSink>,
    journal: Arc<dyn Journal>,
    policy: ExitPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl PositionExitManager {
    pub fn new(market: Arc<dyn MarketMonitor>, creator_risk: Arc<dyn CreatorRiskMonitor>,
        balances: Arc<dyn BalanceVerifier>, executor: Arc<dyn ExitExecutor>,
        sink: Arc<dyn ExitSink>, journal: Arc<dyn Journal>, policy: ExitPolicy)
        -> Result<Self, ExitError> {
        let policy = policy.validate()?;
        let manager = Self { market, creator_risk, balances, executor, sink, journal,
            policy: policy.clone(), state: Mutex::new(State {
                positions: HashMap::with_capacity(policy.position_capacity),
                active_exits: HashSet::new(),
                history: VecDeque::with_capacity(policy.history_capacity),
                stats: ExitStats::default(), healthy: true, shutting_down: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() };
        manager.journal.append(&JournalEvent::Initialized { enabled: manager.policy.enabled,
            wall_ms: unix_ms(), mono_ms: millis(manager.started.elapsed()) },
            manager.policy.journal_timeout)?;
        Ok(manager)
    }

    pub fn track(&self, request: TrackPositionRequest) -> Result<bool, ExitError> {
        self.ensure_running()?;
        validate_track(&request, &self.policy)?;
        if !self.policy.enabled { return Ok(false); }
        let position = Position { position_id: request.position_id.clone(),
            asset_id: request.asset_id.clone(), symbol: request.symbol,
            creator_id: request.creator_id.clone(),
            entry_price_atomic: request.entry_price_atomic,
            quantity_atomic: request.quantity_atomic, cost_atomic: request.cost_atomic,
            entered_wall_ms: request.entered_wall_ms, promoted: request.promoted,
            highest_price_atomic: request.entry_price_atomic,
            take_profit_levels: build_ladder(request.quantity_atomic),
            creator_last_balance_atomic: None, last_sequence: 0 };
        {
            let mut state = self.state.lock().map_err(poison)?;
            if !state.positions.contains_key(&request.asset_id)
                && state.positions.len() >= self.policy.position_capacity { return Ok(false); }
            state.positions.insert(request.asset_id.clone(), position.clone());
            state.stats.tracked = state.stats.tracked.saturating_add(1);
        }
        if let Some(creator) = &request.creator_id {
            self.creator_risk.subscribe(creator, &request.asset_id)?;
        }
        self.journal.append(&JournalEvent::PositionTracked {
            position_id: request.position_id, asset_id: request.asset_id,
            quantity_atomic: request.quantity_atomic, cost_atomic: request.cost_atomic,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        Ok(true)
    }

    pub fn evaluate_all(&self) -> Result<Vec<EvaluationOutcome>, ExitError> {
        self.ensure_running()?;
        let assets: Vec<String> = self.state.lock().map_err(poison)?
            .positions.keys().cloned().collect();
        assets.into_iter().map(|asset| self.evaluate(&asset)).collect()
    }

    pub fn evaluate(&self, asset_id: &str) -> Result<EvaluationOutcome, ExitError> {
        self.ensure_running()?;
        let asset_id = validated(asset_id, self.policy.max_identifier_len)?;
        let mut position = match self.state.lock().map_err(poison)?
            .positions.get(&asset_id).cloned() {
            Some(value) => value,
            None => return Ok(EvaluationOutcome::Missing),
        };
        let market = self.market.snapshot(&asset_id)?;
        validate_market(&market)?;
        if market.sequence < position.last_sequence { return Ok(EvaluationOutcome::Held); }
        position.last_sequence = market.sequence;
        position.highest_price_atomic = position.highest_price_atomic.max(market.price_atomic);
        let actual_balance = self.balances.position_balance(&asset_id)?;
        if position.quantity_atomic > 0 {
            let drift = ratio_ppm(position.quantity_atomic.abs_diff(actual_balance),
                position.quantity_atomic);
            if drift > self.policy.balance_drift_threshold_ppm {
                position.quantity_atomic = actual_balance;
                rebalance_ladder(&mut position);
            }
        }
        if position.quantity_atomic == 0 {
            self.remove_position(&position)?;
            return Ok(EvaluationOutcome::Missing);
        }
        let risk = self.creator_risk.snapshot(&position)?;
        let (reason, quantity) = self.choose_exit(&position, &market, &risk)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.evaluations = state.stats.evaluations.saturating_add(1);
            state.positions.insert(asset_id.clone(), position.clone());
        }
        let Some((reason, quantity)) = reason.zip(quantity) else {
            return self.record_outcome(EvaluationOutcome::Held);
        };
        self.execute_exit(position, quantity, market.price_atomic, reason)
    }

    fn choose_exit(&self, position: &Position, market: &MarketSnapshot,
        risk: &RiskSnapshot) -> Result<(Option<ExitReason>, Option<u128>), ExitError> {
        if risk.liquidity_removed {
            return Ok((Some(ExitReason::LiquidityRemoved), Some(position.quantity_atomic)));
        }
        if risk.creator_sale_ppm.unwrap_or(0) > self.policy.creator_sale_threshold_ppm {
            return Ok((Some(ExitReason::CreatorSale), Some(position.quantity_atomic)));
        }
        for level in &position.take_profit_levels {
            if !level.triggered && ratio_ppm(market.price_atomic, position.entry_price_atomic)
                >= level.target_multiple_ppm {
                return Ok((Some(ExitReason::TakeProfit), Some(level.quantity_atomic)));
            }
        }
        let gain = signed_ratio_ppm(market.price_atomic, position.entry_price_atomic);
        let peak_drop = if market.price_atomic >= position.highest_price_atomic { 0 }
            else { ratio_ppm(position.highest_price_atomic - market.price_atomic, position.highest_price_atomic) };
        if gain > self.policy.trailing_activation_ppm
            && peak_drop >= self.policy.trailing_drawdown_ppm {
            return Ok((Some(ExitReason::TrailingStop), Some(position.quantity_atomic)));
        }
        if position.promoted && gain > 0 && peak_drop >= self.policy.promoted_drawdown_ppm {
            return Ok((Some(ExitReason::Volatility), Some(position.quantity_atomic)));
        }
        if !position.promoted
            && unix_ms().saturating_sub(position.entered_wall_ms)
                > millis(self.policy.stable_time_limit)
            && gain < self.policy.stable_minimum_gain_ppm {
            return Ok((Some(ExitReason::TimeLimit), Some(position.quantity_atomic)));
        }
        if gain < self.policy.hard_stop_loss_ppm {
            return Ok((Some(ExitReason::HardStop), Some(position.quantity_atomic)));
        }
        if market.migration_progress_ppm >= self.policy.migration_hold_threshold_ppm {
            return Ok((None, None));
        }
        if market.crowding_score_ppm > self.policy.crowding_threshold_ppm
            && gain > self.policy.crowding_minimum_gain_ppm {
            return Ok((Some(ExitReason::Crowding), Some(position.quantity_atomic)));
        }
        Ok((None, None))
    }

    fn execute_exit(&self, position: Position, quantity: u128,
        price: u128, reason: ExitReason) -> Result<EvaluationOutcome, ExitError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            if !state.active_exits.insert(position.asset_id.clone()) {
                return Err(ExitError::new(ErrorKind::Capacity,
                    "exit already active for asset", true));
            }
            if matches!(reason, ExitReason::CreatorSale | ExitReason::LiquidityRemoved) {
                state.stats.threats_detected = state.stats.threats_detected.saturating_add(1);
            }
        }
        let _guard = ExitGuard { asset_id: position.asset_id.clone(),
            state: &self.state, cv: &self.state_cv };
        let started = Instant::now();
        let intent = ExitIntent { operation_id: format!("exit:{}:{}", position.position_id, unix_ms()),
            position_id: position.position_id.clone(), asset_id: position.asset_id.clone(),
            quantity_atomic: quantity.min(position.quantity_atomic),
            observed_price_atomic: price, reason };
        self.journal.append(&JournalEvent::ExitIntent { intent: intent.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        let receipt = self.executor.execute(&intent)?;
        if !receipt.confirmed || receipt.sold_quantity_atomic == 0
            || receipt.sold_quantity_atomic > position.quantity_atomic {
            return Err(ExitError::new(ErrorKind::Execution,
                "exit receipt failed validation", true));
        }
        let allocated_cost = position.cost_atomic.checked_mul(receipt.sold_quantity_atomic)
            .map(|value| value / position.quantity_atomic).ok_or_else(||
                ExitError::new(ErrorKind::Persistence, "allocated cost overflow", false))?;
        let pnl = i128::try_from(receipt.proceeds_atomic).unwrap_or(i128::MAX)
            .saturating_sub(i128::try_from(allocated_cost).unwrap_or(i128::MAX));
        self.sink.exited(&position, &intent, &receipt, pnl)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.total_exits = state.stats.total_exits.saturating_add(1);
            if pnl >= 0 {
                state.stats.total_profit_atomic = state.stats.total_profit_atomic
                    .saturating_add(u128::try_from(pnl).unwrap_or(u128::MAX));
            } else {
                state.stats.total_loss_atomic = state.stats.total_loss_atomic
                    .saturating_add(pnl.unsigned_abs());
            }
            if receipt.sold_quantity_atomic >= position.quantity_atomic {
                state.positions.remove(&position.asset_id);
            } else if let Some(stored) = state.positions.get_mut(&position.asset_id) {
                stored.quantity_atomic -= receipt.sold_quantity_atomic;
                stored.cost_atomic = stored.cost_atomic.saturating_sub(allocated_cost);
                if reason == ExitReason::TakeProfit {
                    if let Some(level) = stored.take_profit_levels.iter_mut()
                        .find(|level| !level.triggered && level.quantity_atomic == intent.quantity_atomic) {
                        level.triggered = true;
                    }
                }
            }
        }
        if receipt.sold_quantity_atomic >= position.quantity_atomic {
            if let Some(creator) = &position.creator_id {
                let _ = self.creator_risk.unsubscribe(creator, &position.asset_id);
            }
        }
        self.journal.append(&JournalEvent::ExitCompleted { intent: intent.clone(),
            receipt: receipt.clone(), pnl_atomic: pnl, latency_ms: millis(started.elapsed()),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        self.record_outcome(EvaluationOutcome::Exited { reason, receipt })
    }

    fn remove_position(&self, position: &Position) -> Result<(), ExitError> {
        self.state.lock().map_err(poison)?.positions.remove(&position.asset_id);
        if let Some(creator) = &position.creator_id {
            self.creator_risk.unsubscribe(creator, &position.asset_id)?;
        }
        Ok(())
    }
    fn record_outcome(&self, outcome: EvaluationOutcome)
        -> Result<EvaluationOutcome, ExitError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.history.len() == self.policy.history_capacity { state.history.pop_front(); }
        state.history.push_back(outcome.clone());
        Ok(outcome)
    }
    pub fn status(&self) -> ExitManagerStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ExitManagerStatus { component: "PositionExitManager", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            enabled: self.policy.enabled, shutting_down: state.shutting_down,
            positions: state.positions.len(), active_exits: state.active_exits.len(),
            stats: state.stats.clone(), uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms() }
    }
    pub fn flush(&self) -> Result<(), ExitError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while !state.active_exits.is_empty() { state = self.state_cv.wait(state).map_err(poison)?; }
        let stats = state.stats.clone();
        drop(state);
        let result = self.journal.append(&JournalEvent::Flushed { stats,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout);
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }
    fn ensure_running(&self) -> Result<(), ExitError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(ExitError::new(ErrorKind::ShuttingDown,
                "position exit manager is shut down", false))
        } else { Ok(()) }
    }
}

struct ExitGuard<'a> { asset_id: String, state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for ExitGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.active_exits.remove(&self.asset_id);
            self.cv.notify_all();
        }
    }
}
fn build_ladder(quantity: u128) -> Vec<TakeProfitLevel> {
    let quarter = quantity / 4;
    let remainder = quantity - quarter * 3;
    vec![
        TakeProfitLevel { target_multiple_ppm: 2_000_000, quantity_atomic: quarter, triggered: false },
        TakeProfitLevel { target_multiple_ppm: 3_000_000, quantity_atomic: quarter, triggered: false },
        TakeProfitLevel { target_multiple_ppm: 5_000_000, quantity_atomic: quarter, triggered: false },
        TakeProfitLevel { target_multiple_ppm: 10_000_000, quantity_atomic: remainder, triggered: false },
    ]
}
fn rebalance_ladder(position: &mut Position) {
    let triggered: Vec<bool> = position.take_profit_levels.iter().map(|level| level.triggered).collect();
    position.take_profit_levels = build_ladder(position.quantity_atomic);
    for (level, was_triggered) in position.take_profit_levels.iter_mut().zip(triggered) {
        level.triggered = was_triggered;
    }
}
fn ratio_ppm(numerator: u128, denominator: u128) -> i64 {
    if denominator == 0 { return 0; }
    i64::try_from(numerator.saturating_mul(PPM_SCALE as u128) / denominator)
        .unwrap_or(i64::MAX)
}
fn signed_ratio_ppm(value: u128, base: u128) -> i64 {
    if base == 0 { return 0; }
    if value >= base { ratio_ppm(value - base, base) }
    else { -ratio_ppm(base - value, base) }
}
fn validate_track(request: &TrackPositionRequest, policy: &ExitPolicy) -> Result<(), ExitError> {
    validated(&request.position_id, policy.max_identifier_len)?;
    validated(&request.asset_id, policy.max_identifier_len)?;
    validated(&request.symbol, policy.max_identifier_len)?;
    if let Some(creator) = &request.creator_id { validated(creator, policy.max_identifier_len)?; }
    if request.entry_price_atomic == 0 || request.quantity_atomic == 0
        || request.cost_atomic == 0 || request.entered_wall_ms == 0
        || request.entered_wall_ms > unix_ms().saturating_add(300_000) {
        Err(ExitError::invalid("position failed validation"))
    } else { Ok(()) }
}
fn validate_market(market: &MarketSnapshot) -> Result<(), ExitError> {
    if market.price_atomic == 0
        || !(0..=PPM_SCALE).contains(&market.migration_progress_ppm)
        || !(0..=PPM_SCALE).contains(&market.crowding_score_ppm)
        || market.observed_wall_ms == 0 {
        Err(ExitError::invalid("market snapshot failed validation"))
    } else { Ok(()) }
}
fn validated(value: &str, max: usize) -> Result<String, ExitError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(ExitError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> ExitError {
    ExitError::new(ErrorKind::Poisoned, "position-exit-manager lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;
    struct Noop;
    impl MarketMonitor for Noop {
        fn snapshot(&self, _: &str) -> Result<MarketSnapshot, ExitError> { unreachable!() }
    }
    impl CreatorRiskMonitor for Noop {
        fn subscribe(&self, _: &str, _: &str) -> Result<(), ExitError> { Ok(()) }
        fn unsubscribe(&self, _: &str, _: &str) -> Result<(), ExitError> { Ok(()) }
        fn snapshot(&self, _: &Position) -> Result<RiskSnapshot, ExitError> { unreachable!() }
    }
    impl BalanceVerifier for Noop {
        fn position_balance(&self, _: &str) -> Result<u128, ExitError> { Ok(1) }
    }
    impl ExitExecutor for Noop {
        fn execute(&self, _: &ExitIntent) -> Result<ExitReceipt, ExitError> { unreachable!() }
    }
    impl ExitSink for Noop {
        fn exited(&self, _: &Position, _: &ExitIntent, _: &ExitReceipt, _: i128) -> Result<(), ExitError> { Ok(()) }
    }
    impl Journal for Noop {
        fn append(&self, _: &JournalEvent, _: Duration) -> Result<(), ExitError> { Ok(()) }
    }
    #[test]
    fn a_drop_from_the_peak_can_trip_the_trailing_stop() {
        let manager = PositionExitManager::new(Arc::new(Noop), Arc::new(Noop), Arc::new(Noop),
            Arc::new(Noop), Arc::new(Noop), Arc::new(Noop), ExitPolicy::default()).unwrap();
        let position = Position { position_id: "p".into(), asset_id: "a".into(), symbol: "s".into(),
            creator_id: None, entry_price_atomic: 1_000, quantity_atomic: 10, cost_atomic: 10_000,
            entered_wall_ms: unix_ms(), promoted: false, highest_price_atomic: 2_000,
            take_profit_levels: Vec::new(), creator_last_balance_atomic: None, last_sequence: 1 };
        let market = MarketSnapshot { price_atomic: 1_600, migration_progress_ppm: 0,
            crowding_score_ppm: 0, sequence: 2, observed_wall_ms: unix_ms() };
        let risk = RiskSnapshot { liquidity_removed: false, creator_balance_atomic: None,
            creator_sale_ppm: None, transaction_id: None };
        let (reason, _) = manager.choose_exit(&position, &market, &risk).unwrap();
        assert_eq!(reason, Some(ExitReason::TrailingStop));
    }
}
