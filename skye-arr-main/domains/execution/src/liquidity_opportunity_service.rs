//! Venue-neutral liquidity opportunity service.
//!
//! Discovers liquid opportunities, executes a confirmed entry, monitors the position
//! with profit-target, stop-loss, trailing-stop and maximum-hold rules, then performs
//! a confirmed exit. Discovery, balances, routing, execution, persistence and sleep
//! behavior are injected ports. Monetary values use atomic integers.
//!
//! Posture: Scores a liquidity opportunity from injected books. skye does not call it. A score is not an order.

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Opportunity Policy."] pub struct OpportunityPolicy {
    #[doc = "Minimum liquidity atomic."] pub minimum_liquidity_atomic: u128,
    #[doc = "Maximum liquidity atomic."] pub maximum_liquidity_atomic: u128,
    #[doc = "Minimum volume atomic."] pub minimum_volume_atomic: u128,
    #[doc = "Discovery limit."] pub discovery_limit: usize,
    #[doc = "Cooldown."] pub cooldown: Duration,
    #[doc = "Minimum hold."] pub minimum_hold: Duration,
    #[doc = "Maximum hold."] pub maximum_hold: Duration,
    #[doc = "Monitoring interval."] pub monitoring_interval: Duration,
    #[doc = "Profit target ppm."] pub profit_target_ppm: i64,
    #[doc = "Stop loss ppm."] pub stop_loss_ppm: i64,
    #[doc = "Trailing activation ppm."] pub trailing_activation_ppm: i64,
    #[doc = "Trailing distance ppm."] pub trailing_distance_ppm: i64,
    #[doc = "Entry slippage bps."] pub entry_slippage_bps: u16,
    #[doc = "Exit slippage bps."] pub exit_slippage_bps: u16,
    #[doc = "Confirmation timeout."] pub confirmation_timeout: Duration,
    #[doc = "Processed capacity."] pub processed_capacity: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for OpportunityPolicy {
    fn default() -> Self {
        Self {
            minimum_liquidity_atomic: 100_000,
            maximum_liquidity_atomic: 2_000_000,
            minimum_volume_atomic: 20_000,
            discovery_limit: 8,
            cooldown: Duration::from_secs(60),
            minimum_hold: Duration::from_secs(15),
            maximum_hold: Duration::from_secs(120),
            monitoring_interval: Duration::from_secs(10),
            profit_target_ppm: 20_000,
            stop_loss_ppm: -10_000,
            trailing_activation_ppm: 10_000,
            trailing_distance_ppm: 10_000,
            entry_slippage_bps: 100,
            exit_slippage_bps: 150,
            confirmation_timeout: Duration::from_secs(30),
            processed_capacity: 20,
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256,
        }
    }
}
impl OpportunityPolicy {
    fn validate(mut self) -> Result<Self, ServiceError> {
        if self.minimum_liquidity_atomic == 0
            || self.minimum_liquidity_atomic >= self.maximum_liquidity_atomic
            || self.minimum_volume_atomic == 0 || self.discovery_limit == 0
            || self.cooldown.is_zero() || self.minimum_hold.is_zero()
            || self.maximum_hold <= self.minimum_hold || self.monitoring_interval.is_zero()
            || !(0..=PPM_SCALE).contains(&self.profit_target_ppm)
            || !(-PPM_SCALE..=0).contains(&self.stop_loss_ppm)
            || !(0..=PPM_SCALE).contains(&self.trailing_activation_ppm)
            || !(0..=PPM_SCALE).contains(&self.trailing_distance_ppm)
            || self.entry_slippage_bps > 10_000 || self.exit_slippage_bps > 10_000
            || self.confirmation_timeout.is_zero() || self.journal_timeout.is_zero()
        {
            return Err(ServiceError::invalid("invalid opportunity-service policy"));
        }
        self.discovery_limit = self.discovery_limit.clamp(1, 1_000);
        self.processed_capacity = self.processed_capacity.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Discovery."] Discovery, #[doc = "Balance."] Balance, #[doc = "Routing."] Routing, #[doc = "Execution."] Execution, #[doc = "Confirmation."] Confirmation,
    #[doc = "Monitoring."] Monitoring, #[doc = "Arithmetic."] Arithmetic, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Service Error."] pub struct ServiceError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl ServiceError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for ServiceError {}

#[derive(Clone, Debug)]
#[doc = "Opportunity."] pub struct Opportunity {
    #[doc = "Opportunity id."] pub opportunity_id: String,
    #[doc = "Venue id."] pub venue_id: String,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Symbol."] pub symbol: String,
    #[doc = "Liquidity atomic."] pub liquidity_atomic: u128,
    #[doc = "Volume atomic."] pub volume_atomic: u128,
    #[doc = "Route hint."] pub route_hint: String,
}
#[doc = "Contract for opportunity source."] pub trait OpportunitySource: Send + Sync + 'static {
    #[doc = "Discover."] fn discover(&self, base_asset_id: &str, limit: usize)
        -> Result<Vec<Opportunity>, ServiceError>;
}
#[derive(Clone, Debug)]
#[doc = "Balance Snapshot."] pub struct BalanceSnapshot {
    #[doc = "Available atomic."] pub available_atomic: u128,
    #[doc = "Account creation reserve atomic."] pub account_creation_reserve_atomic: u128,
}
#[doc = "Contract for balance port."] pub trait BalancePort: Send + Sync + 'static {
    #[doc = "Snapshot."] fn snapshot(&self) -> Result<BalanceSnapshot, ServiceError>;
    #[doc = "Has asset account."] fn has_asset_account(&self, asset_id: &str) -> Result<bool, ServiceError>;
    #[doc = "Asset balance."] fn asset_balance(&self, asset_id: &str) -> Result<u128, ServiceError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Order Side."] pub enum OrderSide { #[doc = "Enter."] Enter, #[doc = "Exit."] Exit }
#[derive(Clone, Debug)]
#[doc = "Order Request."] pub struct OrderRequest {
    #[doc = "Operation id."] pub operation_id: String,
    #[doc = "Side."] pub side: OrderSide,
    #[doc = "Opportunity."] pub opportunity: Opportunity,
    #[doc = "Amount atomic."] pub amount_atomic: u128,
    #[doc = "Slippage bps."] pub slippage_bps: u16,
}
#[derive(Clone, Debug)]
#[doc = "Prepared Order."] pub struct PreparedOrder {
    #[doc = "Order id."] pub order_id: String,
    #[doc = "Expected output atomic."] pub expected_output_atomic: u128,
    #[doc = "Minimum output atomic."] pub minimum_output_atomic: u128,
    #[doc = "Payload."] pub payload: Vec<u8>,
}
#[derive(Clone, Debug)]
#[doc = "Execution Receipt."] pub struct ExecutionReceipt {
    #[doc = "Transaction id."] pub transaction_id: String,
    #[doc = "Input atomic."] pub input_atomic: u128,
    #[doc = "Output atomic."] pub output_atomic: u128,
    #[doc = "Confirmed."] pub confirmed: bool,
}
#[doc = "Contract for order executor."] pub trait OrderExecutor: Send + Sync + 'static {
    #[doc = "Prepare."] fn prepare(&self, request: &OrderRequest) -> Result<PreparedOrder, ServiceError>;
    #[doc = "Execute and confirm."] fn execute_and_confirm(&self, order: &PreparedOrder, timeout: Duration)
        -> Result<ExecutionReceipt, ServiceError>;
}
#[derive(Clone, Debug)]
#[doc = "Exit Quote."] pub struct ExitQuote {
    #[doc = "Expected proceeds atomic."] pub expected_proceeds_atomic: u128,
    #[doc = "Prepared order."] pub prepared_order: PreparedOrder,
    #[doc = "Sequence."] pub sequence: u64,
}
#[doc = "Contract for position monitor."] pub trait PositionMonitor: Send + Sync + 'static {
    #[doc = "Quote exit."] fn quote_exit(&self, opportunity: &Opportunity, quantity_atomic: u128,
        slippage_bps: u16) -> Result<ExitQuote, ServiceError>;
}
#[doc = "Contract for sleeper."] pub trait Sleeper: Send + Sync + 'static { #[doc = "Sleeper."] fn sleep(&self, duration: Duration); }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Exit Reason."] pub enum ExitReason { #[doc = "Profit Target."] ProfitTarget, #[doc = "Stop Loss."] StopLoss, #[doc = "Trailing Stop."] TrailingStop, #[doc = "Maximum Hold."] MaximumHold, #[doc = "Best Available."] BestAvailable }
#[derive(Clone, Debug)]
#[doc = "Trade Result."] pub struct TradeResult {
    #[doc = "Success."] pub success: bool,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Entry transaction id."] pub entry_transaction_id: String,
    #[doc = "Exit transaction id."] pub exit_transaction_id: String,
    #[doc = "Entry atomic."] pub entry_atomic: u128,
    #[doc = "Exit atomic."] pub exit_atomic: u128,
    #[doc = "Pnl atomic."] pub pnl_atomic: i128,
    #[doc = "Exit reason."] pub exit_reason: ExitReason,
    #[doc = "Elapsed ms."] pub elapsed_ms: u64,
}
#[derive(Clone, Debug, Default)]
#[doc = "Service Stats."] pub struct ServiceStats {
    #[doc = "Opportunities seen."] pub opportunities_seen: u64,
    #[doc = "Trades attempted."] pub trades_attempted: u64,
    #[doc = "Trades succeeded."] pub trades_succeeded: u64,
    #[doc = "Wins."] pub wins: u64,
    #[doc = "Losses."] pub losses: u64,
    #[doc = "Cumulative pnl atomic."] pub cumulative_pnl_atomic: i128,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Opportunity Selected."] OpportunitySelected { #[doc = "Opportunity id."] opportunity_id: String, #[doc = "Asset id."] asset_id: String,
        #[doc = "Liquidity atomic."] liquidity_atomic: u128, #[doc = "Volume atomic."] volume_atomic: u128, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Order Intent."] OrderIntent { #[doc = "Operation id."] operation_id: String, #[doc = "Side."] side: OrderSide, #[doc = "Order id."] order_id: String,
        #[doc = "Amount atomic."] amount_atomic: u128, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Trade Completed."] TradeCompleted { #[doc = "Result."] result: TradeResult, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: ServiceStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ServiceError>;
}
#[derive(Clone, Debug)]
#[doc = "Service Status."] pub struct ServiceStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Active."] pub active: bool,
    #[doc = "Processed assets."] pub processed_assets: usize,
    #[doc = "Stats."] pub stats: ServiceStats,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    processed: HashSet<String>,
    processed_order: VecDeque<String>,
    last_trade: Option<Instant>,
    active: bool,
    stats: ServiceStats,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), ServiceError>>,
}

#[doc = "Liquidity Opportunity Service."] pub struct LiquidityOpportunityService {
    base_asset_id: String,
    source: Arc<dyn OpportunitySource>,
    balances: Arc<dyn BalancePort>,
    executor: Arc<dyn OrderExecutor>,
    monitor: Arc<dyn PositionMonitor>,
    sleeper: Arc<dyn Sleeper>,
    journal: Arc<dyn Journal>,
    policy: OpportunityPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl LiquidityOpportunityService {
    #[allow(clippy::too_many_arguments)]
    #[doc = "New."] pub fn new(base_asset_id: impl Into<String>, source: Arc<dyn OpportunitySource>,
        balances: Arc<dyn BalancePort>, executor: Arc<dyn OrderExecutor>,
        monitor: Arc<dyn PositionMonitor>, sleeper: Arc<dyn Sleeper>,
        journal: Arc<dyn Journal>, policy: OpportunityPolicy)
        -> Result<Self, ServiceError> {
        let policy = policy.validate()?;
        let base_asset_id = validated(&base_asset_id.into(), policy.max_identifier_len)?;
        let service = Self { base_asset_id, source, balances, executor, monitor,
            sleeper, journal, policy: policy.clone(), state: Mutex::new(State {
                processed: HashSet::new(), processed_order: VecDeque::new(),
                last_trade: None, active: false, stats: ServiceStats::default(),
                healthy: true, shutting_down: false, flush_in_progress: false,
                flush_result: None }), state_cv: Condvar::new(),
            flush_cv: Condvar::new(), started: Instant::now() };
        service.journal.append(&JournalEvent::Initialized { wall_ms: unix_ms(),
            mono_ms: millis(service.started.elapsed()) }, service.policy.journal_timeout)?;
        Ok(service)
    }

    #[doc = "Find opportunity."] pub fn find_opportunity(&self) -> Result<Option<Opportunity>, ServiceError> {
        self.ensure_running()?;
        let opportunities = self.source.discover(&self.base_asset_id, self.policy.discovery_limit)?;
        let balance = self.balances.snapshot()?;
        let mut candidates: Vec<_> = opportunities.into_iter().filter(|candidate| {
            candidate.liquidity_atomic > self.policy.minimum_liquidity_atomic
                && candidate.liquidity_atomic < self.policy.maximum_liquidity_atomic
                && candidate.volume_atomic > self.policy.minimum_volume_atomic
        }).collect();
        candidates.sort_by(|left, right| right.volume_atomic.cmp(&left.volume_atomic));
        for candidate in candidates.into_iter().take(self.policy.discovery_limit) {
            validate_opportunity(&candidate, &self.policy)?;
            {
                let mut state = self.state.lock().map_err(poison)?;
                state.stats.opportunities_seen = state.stats.opportunities_seen.saturating_add(1);
                if state.processed.contains(&candidate.asset_id) { continue; }
            }
            let has_account = self.balances.has_asset_account(&candidate.asset_id)?;
            if !has_account && balance.available_atomic <= balance.account_creation_reserve_atomic {
                continue;
            }
            self.journal.append(&JournalEvent::OpportunitySelected {
                opportunity_id: candidate.opportunity_id.clone(),
                asset_id: candidate.asset_id.clone(),
                liquidity_atomic: candidate.liquidity_atomic,
                volume_atomic: candidate.volume_atomic, wall_ms: unix_ms(),
                mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)?;
            return Ok(Some(candidate));
        }
        Ok(None)
    }

    #[doc = "Execute cycle."] pub fn execute_cycle(&self, opportunity: Opportunity, amount_atomic: u128)
        -> Result<TradeResult, ServiceError> {
        self.ensure_running()?;
        validate_opportunity(&opportunity, &self.policy)?;
        if amount_atomic == 0 { return Err(ServiceError::invalid("entry amount must be positive")); }
        {
            let mut state = self.state.lock().map_err(poison)?;
            if state.active { return Err(ServiceError::new(ErrorKind::Capacity,
                "another opportunity cycle is active", true)); }
            if state.last_trade.map(|seen| seen.elapsed() < self.policy.cooldown).unwrap_or(false) {
                return Err(ServiceError::new(ErrorKind::Capacity, "trade cooldown is active", true));
            }
            state.active = true;
            state.stats.trades_attempted = state.stats.trades_attempted.saturating_add(1);
        }
        let _guard = ActiveGuard { state: &self.state, cv: &self.state_cv };
        let started = Instant::now();
        let entry_operation = format!("entry:{}:{}", opportunity.opportunity_id, unix_ms());
        let entry_order = self.executor.prepare(&OrderRequest {
            operation_id: entry_operation.clone(), side: OrderSide::Enter,
            opportunity: opportunity.clone(), amount_atomic,
            slippage_bps: self.policy.entry_slippage_bps })?;
        validate_order(&entry_order)?;
        self.journal.append(&JournalEvent::OrderIntent { operation_id: entry_operation,
            side: OrderSide::Enter, order_id: entry_order.order_id.clone(),
            amount_atomic, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        let entry = self.executor.execute_and_confirm(&entry_order, self.policy.confirmation_timeout)?;
        if !entry.confirmed || entry.output_atomic == 0 {
            return Err(ServiceError::new(ErrorKind::Confirmation,
                "entry did not confirm with a positive output", true));
        }
        let quantity = self.balances.asset_balance(&opportunity.asset_id)?;
        if quantity == 0 {
            return Err(ServiceError::new(ErrorKind::Balance,
                "confirmed entry produced no observable asset balance", true));
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            insert_processed(&mut state, opportunity.asset_id.clone(), self.policy.processed_capacity);
        }
        self.sleeper.sleep(self.policy.minimum_hold);
        let monitor_started = Instant::now();
        let mut best: Option<ExitQuote> = None;
        let mut trailing_floor = amount_atomic;
        let mut trailing_active = false;
        let mut exit_reason = ExitReason::MaximumHold;
        while monitor_started.elapsed() < self.policy.maximum_hold {
            let quote = self.monitor.quote_exit(&opportunity, quantity,
                self.policy.exit_slippage_bps)?;
            if best.as_ref().map(|value| quote.expected_proceeds_atomic
                > value.expected_proceeds_atomic).unwrap_or(true) {
                best = Some(quote.clone());
            }
            let pnl_ppm = signed_ratio_ppm(quote.expected_proceeds_atomic, amount_atomic);
            if pnl_ppm <= self.policy.stop_loss_ppm {
                exit_reason = ExitReason::StopLoss;
                best = Some(quote);
                break;
            }
            if pnl_ppm >= self.policy.trailing_activation_ppm {
                trailing_active = true;
                trailing_floor = quote.expected_proceeds_atomic
                    .saturating_mul((PPM_SCALE - self.policy.trailing_distance_ppm) as u128)
                    / PPM_SCALE as u128;
            }
            if trailing_active && quote.expected_proceeds_atomic < trailing_floor {
                exit_reason = ExitReason::TrailingStop;
                break;
            }
            if pnl_ppm >= self.policy.profit_target_ppm {
                exit_reason = ExitReason::ProfitTarget;
                best = Some(quote);
                break;
            }
            self.sleeper.sleep(self.policy.monitoring_interval);
        }
        let quote = best.ok_or_else(|| ServiceError::new(ErrorKind::Monitoring,
            "no viable exit quote was produced", true))?;
        if exit_reason == ExitReason::MaximumHold { exit_reason = ExitReason::BestAvailable; }
        let exit_operation = format!("exit:{}:{}", opportunity.opportunity_id, unix_ms());
        self.journal.append(&JournalEvent::OrderIntent { operation_id: exit_operation,
            side: OrderSide::Exit, order_id: quote.prepared_order.order_id.clone(),
            amount_atomic: quantity, wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)?;
        let exit = self.executor.execute_and_confirm(&quote.prepared_order,
            self.policy.confirmation_timeout)?;
        if !exit.confirmed || exit.output_atomic == 0 {
            return Err(ServiceError::new(ErrorKind::Confirmation,
                "exit did not confirm with positive proceeds", true));
        }
        let pnl = i128::try_from(exit.output_atomic).map_err(|_| ServiceError::new(
            ErrorKind::Arithmetic, "exit proceeds exceed signed range", false))?
            .checked_sub(i128::try_from(amount_atomic).map_err(|_| ServiceError::new(
                ErrorKind::Arithmetic, "entry amount exceeds signed range", false))?)
            .ok_or_else(|| ServiceError::new(ErrorKind::Arithmetic, "PnL overflow", false))?;
        let result = TradeResult { success: true, asset_id: opportunity.asset_id,
            entry_transaction_id: entry.transaction_id,
            exit_transaction_id: exit.transaction_id, entry_atomic: amount_atomic,
            exit_atomic: exit.output_atomic, pnl_atomic: pnl, exit_reason,
            elapsed_ms: millis(started.elapsed()) };
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.last_trade = Some(Instant::now());
            state.stats.trades_succeeded = state.stats.trades_succeeded.saturating_add(1);
            state.stats.cumulative_pnl_atomic = state.stats.cumulative_pnl_atomic
                .checked_add(pnl).ok_or_else(|| ServiceError::new(
                    ErrorKind::Arithmetic, "cumulative PnL overflow", false))?;
            if pnl >= 0 { state.stats.wins = state.stats.wins.saturating_add(1); }
            else { state.stats.losses = state.stats.losses.saturating_add(1); }
        }
        self.journal.append(&JournalEvent::TradeCompleted { result: result.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        Ok(result)
    }

    #[doc = "Status."] pub fn status(&self) -> ServiceStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        ServiceStatus { component: "LiquidityOpportunityService", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, active: state.active,
            processed_assets: state.processed.len(), stats: state.stats.clone(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    #[doc = "Flush."] pub fn flush(&self) -> Result<(), ServiceError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.active { state = self.state_cv.wait(state).map_err(poison)?; }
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
    fn ensure_running(&self) -> Result<(), ServiceError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(ServiceError::new(ErrorKind::ShuttingDown,
                "liquidity opportunity service is shut down", false))
        } else { Ok(()) }
    }
}

struct ActiveGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.active = false;
            self.cv.notify_all();
        }
    }
}
fn insert_processed(state: &mut State, asset_id: String, capacity: usize) {
    if state.processed.insert(asset_id.clone()) {
        state.processed_order.push_back(asset_id);
        while state.processed_order.len() > capacity {
            if let Some(oldest) = state.processed_order.pop_front() {
                state.processed.remove(&oldest);
            }
        }
    }
}
fn signed_ratio_ppm(value: u128, base: u128) -> i64 {
    if base == 0 { return 0; }
    if value >= base {
        i64::try_from((value - base).saturating_mul(PPM_SCALE as u128) / base)
            .unwrap_or(i64::MAX)
    } else {
        -i64::try_from((base - value).saturating_mul(PPM_SCALE as u128) / base)
            .unwrap_or(i64::MAX)
    }
}
fn validate_opportunity(value: &Opportunity, policy: &OpportunityPolicy)
    -> Result<(), ServiceError> {
    validated(&value.opportunity_id, policy.max_identifier_len)?;
    validated(&value.venue_id, policy.max_identifier_len)?;
    validated(&value.asset_id, policy.max_identifier_len)?;
    validated(&value.symbol, policy.max_identifier_len)?;
    validated(&value.route_hint, policy.max_identifier_len)?;
    Ok(())
}
fn validate_order(order: &PreparedOrder) -> Result<(), ServiceError> {
    if order.order_id.trim().is_empty() || order.expected_output_atomic == 0
        || order.minimum_output_atomic > order.expected_output_atomic
        || order.payload.is_empty() {
        Err(ServiceError::invalid("prepared order failed validation"))
    } else { Ok(()) }
}
fn validated(value: &str, max: usize) -> Result<String, ServiceError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(ServiceError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> ServiceError {
    ServiceError::new(ErrorKind::Poisoned, "liquidity-opportunity lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
