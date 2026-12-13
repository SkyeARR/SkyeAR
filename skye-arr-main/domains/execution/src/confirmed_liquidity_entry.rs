//! Confirmed-liquidity entry coordinator.
//!
//! Converts promotion events into conservative post-confirmation entries. It waits
//! for trusted liquidity confirmation, reserves bounded capital, runs metadata and
//! transaction safety checks, builds an order through a routed execution port,
//! records intent before broadcast, confirms execution, and registers the position.
//!
//! Posture: Waits on a confirmation the caller reports before treating an entry as confirmed. skye does not call it. Confirmation here is not a chain receipt unless the caller fetched one.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Entry Policy."] pub struct EntryPolicy {
    #[doc = "Enabled."] pub enabled: bool,
    #[doc = "Maximum confirmation positions."] pub maximum_confirmation_positions: u64,
    #[doc = "Confirmation timeout."] pub confirmation_timeout: Duration,
    #[doc = "Maximum position atomic."] pub maximum_position_atomic: u128,
    #[doc = "Capital fraction ppm."] pub capital_fraction_ppm: i64,
    #[doc = "Minimum position atomic."] pub minimum_position_atomic: u128,
    #[doc = "Slippage bps."] pub slippage_bps: u16,
    #[doc = "Processed capacity."] pub processed_capacity: usize,
    #[doc = "History capacity."] pub history_capacity: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for EntryPolicy {
    fn default() -> Self {
        Self { enabled: true, maximum_confirmation_positions: 10,
            confirmation_timeout: Duration::from_secs(30),
            maximum_position_atomic: 5_000_000,
            capital_fraction_ppm: 250_000,
            minimum_position_atomic: 1_000,
            slippage_bps: 50,
            processed_capacity: 8_192, history_capacity: 512,
            journal_timeout: Duration::from_secs(2), max_identifier_len: 256 }
    }
}
impl EntryPolicy {
    fn validate(mut self) -> Result<Self, EntryError> {
        if self.maximum_confirmation_positions == 0 || self.confirmation_timeout.is_zero()
            || self.maximum_position_atomic == 0 || self.minimum_position_atomic == 0
            || !(1..=PPM_SCALE).contains(&self.capital_fraction_ppm)
            || self.slippage_bps > 10_000 || self.journal_timeout.is_zero() {
            return Err(EntryError::invalid("invalid confirmed-liquidity entry policy"));
        }
        self.processed_capacity = self.processed_capacity.clamp(1, 1_000_000);
        self.history_capacity = self.history_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Confirmation."] Confirmation, #[doc = "Capital."] Capital, #[doc = "Filter."] Filter, #[doc = "Routing."] Routing, #[doc = "Safety."] Safety,
    #[doc = "Broadcast."] Broadcast, #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Entry Error."] pub struct EntryError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl EntryError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for EntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for EntryError {}

#[derive(Clone, Debug)]
#[doc = "Promotion Event."] pub struct PromotionEvent {
    #[doc = "Event id."] pub event_id: String,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Venue kind."] pub venue_kind: String,
    #[doc = "Promotion position."] pub promotion_position: Option<u64>,
    #[doc = "Promoted wall ms."] pub promoted_wall_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Confirmation Receipt."] pub struct ConfirmationReceipt {
    #[doc = "Confirmed position."] pub confirmed_position: u64,
    #[doc = "Positions elapsed."] pub positions_elapsed: u64,
}
#[doc = "Contract for liquidity confirmation."] pub trait LiquidityConfirmation: Send + Sync + 'static {
    #[doc = "Wait for liquidity."] fn wait_for_liquidity(&self, event: &PromotionEvent, maximum_positions: u64,
        timeout: Duration) -> Result<ConfirmationReceipt, EntryError>;
}
#[derive(Clone, Debug)]
#[doc = "Capital Snapshot."] pub struct CapitalSnapshot { #[doc = "Available atomic."] pub available_atomic: u128 }
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Reservation Id."] pub struct ReservationId(String);
#[doc = "Contract for capital port."] pub trait CapitalPort: Send + Sync + 'static {
    #[doc = "Snapshot."] fn snapshot(&self) -> Result<CapitalSnapshot, EntryError>;
    #[doc = "Reserve."] fn reserve(&self, operation_id: &str, amount_atomic: u128)
        -> Result<ReservationId, EntryError>;
    #[doc = "Commit."] fn commit(&self, reservation: &ReservationId, receipt: &ExecutionReceipt)
        -> Result<(), EntryError>;
    #[doc = "Release."] fn release(&self, reservation: &ReservationId) -> Result<(), EntryError>;
}
#[derive(Clone, Debug)]
#[doc = "Asset Analysis."] pub struct AssetAnalysis {
    #[doc = "Passed."] pub passed: bool,
    #[doc = "Score ppm."] pub score_ppm: i64,
    #[doc = "Flags."] pub flags: Vec<String>,
    #[doc = "Metadata."] pub metadata: HashMap<String, String>,
}
#[doc = "Contract for asset filter."] pub trait AssetFilter: Send + Sync + 'static {
    #[doc = "Analyze promoted."] fn analyze_promoted(&self, event: &PromotionEvent)
        -> Result<AssetAnalysis, EntryError>;
}
#[derive(Clone, Debug)]
#[doc = "Order Request."] pub struct OrderRequest {
    #[doc = "Operation id."] pub operation_id: String,
    #[doc = "Input asset id."] pub input_asset_id: String,
    #[doc = "Output asset id."] pub output_asset_id: String,
    #[doc = "Amount atomic."] pub amount_atomic: u128,
    #[doc = "Slippage bps."] pub slippage_bps: u16,
}
#[derive(Clone, Debug)]
#[doc = "Prepared Order."] pub struct PreparedOrder {
    #[doc = "Route id."] pub route_id: String,
    #[doc = "Adapter id."] pub adapter_id: String,
    #[doc = "Expected output atomic."] pub expected_output_atomic: u128,
    #[doc = "Transaction."] pub transaction: Vec<u8>,
}
#[doc = "Contract for order router."] pub trait OrderRouter: Send + Sync + 'static {
    #[doc = "Prepare."] fn prepare(&self, request: &OrderRequest) -> Result<PreparedOrder, EntryError>;
}
#[derive(Clone, Debug)]
#[doc = "Safety Assessment."] pub struct SafetyAssessment { #[doc = "Safety Assessment."] pub safe: bool, #[doc = "Reason."] pub reason: String }
#[doc = "Contract for transaction safety."] pub trait TransactionSafety: Send + Sync + 'static {
    #[doc = "Assess."] fn assess(&self, event: &PromotionEvent, amount_atomic: u128,
        order: &PreparedOrder) -> Result<SafetyAssessment, EntryError>;
}
#[derive(Clone, Debug)]
#[doc = "Execution Receipt."] pub struct ExecutionReceipt {
    #[doc = "Transaction id."] pub transaction_id: String,
    #[doc = "Output amount atomic."] pub output_amount_atomic: u128,
    #[doc = "Fee atomic."] pub fee_atomic: u128,
    #[doc = "Confirmed."] pub confirmed: bool,
}
#[doc = "Contract for transaction executor."] pub trait TransactionExecutor: Send + Sync + 'static {
    #[doc = "Execute."] fn execute(&self, operation_id: &str, order: &PreparedOrder)
        -> Result<ExecutionReceipt, EntryError>;
}
#[derive(Clone, Debug)]
#[doc = "Position Record."] pub struct PositionRecord {
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Amount atomic."] pub amount_atomic: u128,
    #[doc = "Output amount atomic."] pub output_amount_atomic: u128,
    #[doc = "Transaction id."] pub transaction_id: String,
    #[doc = "Source."] pub source: String,
    #[doc = "Opened wall ms."] pub opened_wall_ms: u64,
}
#[doc = "Contract for position registry."] pub trait PositionRegistry: Send + Sync + 'static {
    #[doc = "Register."] fn register(&self, record: &PositionRecord) -> Result<(), EntryError>;
}
#[doc = "Contract for trade ledger."] pub trait TradeLedger: Send + Sync + 'static {
    #[doc = "Record buy."] fn record_buy(&self, record: &PositionRecord) -> Result<(), EntryError>;
}

#[derive(Clone, Debug, Default)]
#[doc = "Entry Stats."] pub struct EntryStats {
    #[doc = "Promotions."] pub promotions: u64,
    #[doc = "Attempted."] pub attempted: u64,
    #[doc = "Executed."] pub executed: u64,
    #[doc = "Blocked."] pub blocked: u64,
    #[doc = "Timed out."] pub timed_out: u64,
    #[doc = "Errors."] pub errors: u64,
}
#[derive(Clone, Debug)]
#[doc = "Entry Outcome."] pub enum EntryOutcome {
    #[doc = "Executed."] Executed(ExecutionReceipt),
    #[doc = "Blocked."] Blocked(String),
    #[doc = "Timed Out."] TimedOut,
    #[doc = "Duplicate."] Duplicate,
    #[doc = "Disabled."] Disabled,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Enabled."] enabled: bool, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Decision."] Decision { #[doc = "Event id."] event_id: String, #[doc = "Asset id."] asset_id: String, #[doc = "Outcome."] outcome: String,
        #[doc = "Detail."] detail: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Execution Intent."] ExecutionIntent { #[doc = "Operation id."] operation_id: String, #[doc = "Asset id."] asset_id: String,
        #[doc = "Amount atomic."] amount_atomic: u128, #[doc = "Route id."] route_id: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Executed."] Executed { #[doc = "Operation id."] operation_id: String, #[doc = "Transaction id."] transaction_id: String,
        #[doc = "Amount atomic."] amount_atomic: u128, #[doc = "Amount atomic."] output_amount_atomic: u128,
        #[doc = "Latency ms."] latency_ms: u64, #[doc = "Time since promotion ms."] time_since_promotion_ms: u64,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: EntryStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), EntryError>;
}
#[derive(Clone, Debug)]
#[doc = "Entry Status."] pub struct EntryStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Enabled."] pub enabled: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Active."] pub active: usize,
    #[doc = "Processed."] pub processed: usize,
    #[doc = "Stats."] pub stats: EntryStats,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    processed: HashSet<String>,
    processed_order: VecDeque<String>,
    active: HashSet<String>,
    history: VecDeque<EntryOutcome>,
    stats: EntryStats,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), EntryError>>,
}

#[doc = "Confirmed Liquidity Entry."] pub struct ConfirmedLiquidityEntry {
    base_asset_id: String,
    confirmation: Arc<dyn LiquidityConfirmation>,
    capital: Arc<dyn CapitalPort>,
    filter: Arc<dyn AssetFilter>,
    router: Arc<dyn OrderRouter>,
    safety: Arc<dyn TransactionSafety>,
    executor: Arc<dyn TransactionExecutor>,
    positions: Arc<dyn PositionRegistry>,
    ledger: Arc<dyn TradeLedger>,
    journal: Arc<dyn Journal>,
    policy: EntryPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl ConfirmedLiquidityEntry {
    #[allow(clippy::too_many_arguments)]
    #[doc = "New."] pub fn new(base_asset_id: impl Into<String>,
        confirmation: Arc<dyn LiquidityConfirmation>, capital: Arc<dyn CapitalPort>,
        filter: Arc<dyn AssetFilter>, router: Arc<dyn OrderRouter>,
        safety: Arc<dyn TransactionSafety>, executor: Arc<dyn TransactionExecutor>,
        positions: Arc<dyn PositionRegistry>, ledger: Arc<dyn TradeLedger>,
        journal: Arc<dyn Journal>, policy: EntryPolicy) -> Result<Self, EntryError> {
        let policy = policy.validate()?;
        let base_asset_id = validated(&base_asset_id.into(), policy.max_identifier_len)?;
        let service = Self { base_asset_id, confirmation, capital, filter, router,
            safety, executor, positions, ledger, journal, policy: policy.clone(),
            state: Mutex::new(State { processed: HashSet::new(),
                processed_order: VecDeque::new(), active: HashSet::new(),
                history: VecDeque::with_capacity(policy.history_capacity),
                stats: EntryStats::default(), healthy: true, shutting_down: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() };
        service.journal.append(&JournalEvent::Initialized { enabled: service.policy.enabled,
            wall_ms: unix_ms(), mono_ms: millis(service.started.elapsed()) },
            service.policy.journal_timeout)?;
        Ok(service)
    }

    #[doc = "On promotion."] pub fn on_promotion(&self, event: PromotionEvent) -> Result<EntryOutcome, EntryError> {
        self.ensure_running()?;
        validate_event(&event, &self.policy)?;
        if !self.policy.enabled { return Ok(EntryOutcome::Disabled); }
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.promotions = state.stats.promotions.saturating_add(1);
            if state.processed.contains(&event.asset_id) || state.active.contains(&event.asset_id) {
                return Ok(EntryOutcome::Duplicate);
            }
            state.active.insert(event.asset_id.clone());
            state.stats.attempted = state.stats.attempted.saturating_add(1);
        }
        let _guard = ActiveGuard { asset_id: event.asset_id.clone(),
            state: &self.state, cv: &self.state_cv };
        let started = Instant::now();
        let result = self.execute(&event, started);
        self.record_outcome(&result)?;
        result
    }

    fn execute(&self, event: &PromotionEvent, started: Instant)
        -> Result<EntryOutcome, EntryError> {
        match self.confirmation.wait_for_liquidity(event,
            self.policy.maximum_confirmation_positions, self.policy.confirmation_timeout) {
            Ok(_) => {}
            Err(error) if error.kind == ErrorKind::Confirmation => {
                {
                    let mut state = self.state.lock().map_err(poison)?;
                    state.stats.timed_out = state.stats.timed_out.saturating_add(1);
                }
                self.decision(event, "timed_out", &error.message)?;
                return Ok(EntryOutcome::TimedOut);
            }
            Err(error) => return Err(error),
        }
        let capital = self.capital.snapshot()?;
        let fraction = capital.available_atomic.checked_mul(
            u128::try_from(self.policy.capital_fraction_ppm).unwrap_or(0))
            .map(|value| value / PPM_SCALE as u128)
            .ok_or_else(|| EntryError::new(ErrorKind::Capital,
                "position calculation overflow", false))?;
        let amount = self.policy.maximum_position_atomic.min(fraction);
        if amount < self.policy.minimum_position_atomic {
            self.decision(event, "blocked", "insufficient capital")?;
            return Ok(EntryOutcome::Blocked("insufficient capital".into()));
        }
        let analysis = self.filter.analyze_promoted(event)?;
        if !analysis.passed {
            self.decision(event, "blocked", "asset filter rejected")?;
            return Ok(EntryOutcome::Blocked("asset filter rejected".into()));
        }
        let operation_id = format!("entry:{}:{}", event.event_id, unix_ms());
        let reservation = self.capital.reserve(&operation_id, amount)?;
        let mut submitted = false;
        let result = self.execute_reserved(event, &operation_id, amount, &reservation, started, &mut submitted);
        if result.is_err() && !submitted { let _ = self.capital.release(&reservation); }
        result
    }

    fn execute_reserved(&self, event: &PromotionEvent, operation_id: &str,
        amount: u128, reservation: &ReservationId, started: Instant, submitted: &mut bool)
        -> Result<EntryOutcome, EntryError> {
        let order = self.router.prepare(&OrderRequest {
            operation_id: operation_id.into(), input_asset_id: self.base_asset_id.clone(),
            output_asset_id: event.asset_id.clone(), amount_atomic: amount,
            slippage_bps: self.policy.slippage_bps })?;
        if order.transaction.is_empty() || order.expected_output_atomic == 0 {
            return Err(EntryError::new(ErrorKind::Routing,
                "router returned an invalid order", false));
        }
        let safety = self.safety.assess(event, amount, &order)?;
        if !safety.safe {
            self.capital.release(reservation)?;
            self.decision(event, "blocked", &safety.reason)?;
            return Ok(EntryOutcome::Blocked(safety.reason));
        }
        self.journal.append(&JournalEvent::ExecutionIntent {
            operation_id: operation_id.into(), asset_id: event.asset_id.clone(),
            amount_atomic: amount, route_id: order.route_id.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        *submitted = true;
        let receipt = self.executor.execute(operation_id, &order)?;
        if !receipt.confirmed || receipt.transaction_id.trim().is_empty() {
            return Err(EntryError::new(ErrorKind::Broadcast,
                "execution was not confirmed", true));
        }
        self.capital.commit(reservation, &receipt)?;
        let record = PositionRecord { asset_id: event.asset_id.clone(),
            amount_atomic: amount, output_amount_atomic: receipt.output_amount_atomic,
            transaction_id: receipt.transaction_id.clone(), source: "confirmed_liquidity".into(),
            opened_wall_ms: unix_ms() };
        self.positions.register(&record)?;
        self.ledger.record_buy(&record)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.executed = state.stats.executed.saturating_add(1);
            insert_processed(&mut state, event.asset_id.clone(), self.policy.processed_capacity);
        }
        self.journal.append(&JournalEvent::Executed {
            operation_id: operation_id.into(), transaction_id: receipt.transaction_id.clone(),
            amount_atomic: amount, output_amount_atomic: receipt.output_amount_atomic,
            latency_ms: millis(started.elapsed()),
            time_since_promotion_ms: unix_ms().saturating_sub(event.promoted_wall_ms),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        Ok(EntryOutcome::Executed(receipt))
    }

    fn decision(&self, event: &PromotionEvent, outcome: &str, detail: &str)
        -> Result<(), EntryError> {
        self.journal.append(&JournalEvent::Decision { event_id: event.event_id.clone(),
            asset_id: event.asset_id.clone(), outcome: outcome.into(),
            detail: bounded(detail.into(), 512), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)
    }
    fn record_outcome(&self, result: &Result<EntryOutcome, EntryError>)
        -> Result<(), EntryError> {
        let mut state = self.state.lock().map_err(poison)?;
        match result {
            Ok(EntryOutcome::Blocked(_)) => state.stats.blocked = state.stats.blocked.saturating_add(1),
            Err(_) => state.stats.errors = state.stats.errors.saturating_add(1),
            _ => {}
        }
        if let Ok(outcome) = result {
            if state.history.len() == self.policy.history_capacity { state.history.pop_front(); }
            state.history.push_back(outcome.clone());
        }
        Ok(())
    }

    #[doc = "Status."] pub fn status(&self) -> EntryStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        EntryStatus { component: "ConfirmedLiquidityEntry", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            enabled: self.policy.enabled, shutting_down: state.shutting_down,
            active: state.active.len(), processed: state.processed.len(),
            stats: state.stats.clone(), uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms() }
    }
    #[doc = "Flush."] pub fn flush(&self) -> Result<(), EntryError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while !state.active.is_empty() { state = self.state_cv.wait(state).map_err(poison)?; }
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
    fn ensure_running(&self) -> Result<(), EntryError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(EntryError::new(ErrorKind::ShuttingDown,
                "confirmed-liquidity entry service is shut down", false))
        } else { Ok(()) }
    }
}

struct ActiveGuard<'a> { asset_id: String, state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.active.remove(&self.asset_id);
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
fn validate_event(event: &PromotionEvent, policy: &EntryPolicy) -> Result<(), EntryError> {
    validated(&event.event_id, policy.max_identifier_len)?;
    validated(&event.asset_id, policy.max_identifier_len)?;
    validated(&event.venue_kind, policy.max_identifier_len)?;
    if event.promoted_wall_ms == 0
        || event.promoted_wall_ms > unix_ms().saturating_add(300_000) {
        Err(EntryError::invalid("promotion event timestamp is invalid"))
    } else { Ok(()) }
}
fn validated(value: &str, max: usize) -> Result<String, EntryError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(EntryError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> EntryError {
    EntryError::new(ErrorKind::Poisoned, "confirmed-liquidity-entry lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct OkConfirm;
    impl LiquidityConfirmation for OkConfirm {
        fn wait_for_liquidity(&self, _event: &PromotionEvent, _maximum_positions: u64, _timeout: Duration)
            -> Result<ConfirmationReceipt, EntryError> {
            Ok(ConfirmationReceipt { confirmed_position: 1, positions_elapsed: 1 })
        }
    }
    struct Cash;
    impl CapitalPort for Cash {
        fn snapshot(&self) -> Result<CapitalSnapshot, EntryError> {
            Ok(CapitalSnapshot { available_atomic: 1_000_000 })
        }
        fn reserve(&self, operation_id: &str, _amount_atomic: u128) -> Result<ReservationId, EntryError> {
            Ok(ReservationId(operation_id.into()))
        }
        fn commit(&self, _reservation: &ReservationId, _receipt: &ExecutionReceipt) -> Result<(), EntryError> { Ok(()) }
        fn release(&self, _reservation: &ReservationId) -> Result<(), EntryError> { Ok(()) }
    }
    struct Pass;
    impl AssetFilter for Pass {
        fn analyze_promoted(&self, _event: &PromotionEvent) -> Result<AssetAnalysis, EntryError> {
            Ok(AssetAnalysis { passed: true, score_ppm: 1, flags: Vec::new(), metadata: HashMap::new() })
        }
    }
    struct Route;
    impl OrderRouter for Route {
        fn prepare(&self, _request: &OrderRequest) -> Result<PreparedOrder, EntryError> {
            Ok(PreparedOrder { route_id: "r".into(), adapter_id: "a".into(),
                expected_output_atomic: 1, transaction: vec![1] })
        }
    }
    struct Unsafe;
    impl TransactionSafety for Unsafe {
        fn assess(&self, _event: &PromotionEvent, _amount_atomic: u128, _order: &PreparedOrder)
            -> Result<SafetyAssessment, EntryError> {
            Ok(SafetyAssessment { safe: false, reason: "venue".into() })
        }
    }
    struct Exec(AtomicUsize);
    impl TransactionExecutor for Exec {
        fn execute(&self, _operation_id: &str, _order: &PreparedOrder) -> Result<ExecutionReceipt, EntryError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(EntryError::new(ErrorKind::Broadcast, "must not broadcast", false))
        }
    }
    struct Positions;
    impl PositionRegistry for Positions {
        fn register(&self, _record: &PositionRecord) -> Result<(), EntryError> { Ok(()) }
    }
    struct Ledger;
    impl TradeLedger for Ledger {
        fn record_buy(&self, _record: &PositionRecord) -> Result<(), EntryError> { Ok(()) }
    }
    struct Quiet;
    impl Journal for Quiet {
        fn append(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), EntryError> { Ok(()) }
    }

    #[test]
    fn an_unsafe_order_is_not_broadcast() {
        let exec = Arc::new(Exec(AtomicUsize::new(0)));
        let entry = match ConfirmedLiquidityEntry::new(
            "base", Arc::new(OkConfirm), Arc::new(Cash), Arc::new(Pass), Arc::new(Route),
            Arc::new(Unsafe), Arc::clone(&exec) as Arc<dyn TransactionExecutor>, Arc::new(Positions), Arc::new(Ledger),
            Arc::new(Quiet), EntryPolicy::default(),
        ) {
            Ok(entry) => entry,
            Err(_) => unreachable!("entry must construct"),
        };
        let outcome = match entry.on_promotion(PromotionEvent {
            event_id: "e1".into(), asset_id: "asset".into(), venue_kind: "pool".into(),
            promotion_position: None, promoted_wall_ms: 1,
        }) {
            Ok(outcome) => outcome,
            Err(_) => unreachable!("unsafe assessment blocks, it does not error"),
        };
        assert!(matches!(outcome, EntryOutcome::Blocked(_)));
        assert_eq!(exec.0.load(Ordering::SeqCst), 0);
    }
}
