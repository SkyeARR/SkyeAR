//! Chain- and pricing-provider-neutral portfolio state tracker.
//!
//! Performs a one-shot bootstrap scan, then consumes account and price events. All
//! balances and prices use integer atomic units. State changes are journaled before
//! publication to subscribers. Subscription transport, pricing, volatility analysis,
//! persistence, and scheduling are injected ports.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.0-rust";
pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
pub struct PortfolioPolicy {
    pub holding_capacity: usize,
    pub event_history_capacity: usize,
    pub emergency_capacity: usize,
    pub journal_timeout: Duration,
    pub persistence_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for PortfolioPolicy {
    fn default() -> Self {
        Self { holding_capacity: 4_096, event_history_capacity: 512,
            emergency_capacity: 512, journal_timeout: Duration::from_secs(2),
            persistence_timeout: Duration::from_secs(5), max_identifier_len: 256 }
    }
}
impl PortfolioPolicy {
    fn validate(mut self) -> Result<Self, PortfolioError> {
        if self.journal_timeout.is_zero() || self.persistence_timeout.is_zero() {
            return Err(PortfolioError::invalid("portfolio timeouts must be positive"));
        }
        self.holding_capacity = self.holding_capacity.clamp(1, 1_000_000);
        self.event_history_capacity = self.event_history_capacity.clamp(1, 100_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, Scan, Pricing, Capacity, Arithmetic, Persistence,
    Subscription, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct PortfolioError { pub kind: ErrorKind, pub message: String, pub retryable: bool }
impl PortfolioError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for PortfolioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for PortfolioError {}

#[derive(Clone, Debug)]
pub struct ScannedAccount {
    pub account_id: String,
    pub asset_id: String,
    pub balance_atomic: u128,
    pub decimals: u8,
}
pub trait PortfolioScanner: Send + Sync + 'static {
    fn scan(&self, owner_id: &str, limit: usize)
        -> Result<Vec<ScannedAccount>, PortfolioError>;
}
#[derive(Clone, Debug)]
pub struct PriceQuote {
    pub asset_id: String,
    pub quote_atomic_per_whole_asset: u128,
    pub sequence: u64,
    pub observed_wall_ms: u64,
}
pub trait PriceSource: Send + Sync + 'static {
    fn current(&self, asset_id: &str) -> Result<Option<PriceQuote>, PortfolioError>;
    fn refresh(&self, asset_id: &str) -> Result<Option<PriceQuote>, PortfolioError>;
    fn watch(&self, asset_ids: &[String]) -> Result<(), PortfolioError>;
    fn unwatch(&self, asset_id: &str) -> Result<(), PortfolioError>;
    fn set_active_positions(&self, active: bool) -> Result<(), PortfolioError>;
}

#[derive(Clone, Debug)]
pub struct AccountChange {
    pub asset_id: String,
    pub balance_atomic: u128,
    pub decimals: u8,
    pub sequence: u64,
    pub observed_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct PriceChange {
    pub asset_id: String,
    pub old_price_atomic: u128,
    pub new_price_atomic: u128,
    pub change_ppm: i64,
    pub sequence: u64,
    pub observed_wall_ms: u64,
}
pub trait AccountSubscription: Send + Sync + 'static {
    fn subscribe(&self, asset_ids: &[String]) -> Result<(), PortfolioError>;
    fn unsubscribe_all(&self) -> Result<(), PortfolioError>;
}

#[derive(Clone, Debug)]
pub struct SwingAssessment {
    pub qualifies: bool,
    pub change_ppm: i64,
    pub threshold_ppm: i64,
    pub action: String,
}
pub trait VolatilityAnalyzer: Send + Sync + 'static {
    fn calibrate(&self, asset_id: &str, price_atomic: u128, value_atomic: u128)
        -> Result<(), PortfolioError>;
    fn assess_swing(&self, asset_id: &str, old_price_atomic: u128,
        new_price_atomic: u128) -> Result<SwingAssessment, PortfolioError>;
}

#[derive(Clone, Debug)]
pub struct Holding {
    pub asset_id: String,
    pub balance_atomic: u128,
    pub decimals: u8,
    pub price_atomic_per_whole_asset: u128,
    pub value_atomic: u128,
    pub entry_price_atomic_per_whole_asset: u128,
    pub unrealized_pnl_atomic: i128,
    pub last_sequence: u64,
    pub last_update_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub enum PortfolioEvent {
    BalanceChanged { holding: Holding },
    HoldingRemoved { asset_id: String, sequence: u64, wall_ms: u64 },
    PriceChanged { holding: Holding, change_ppm: i64 },
    PriceSpike { holding: Holding, change_ppm: i64 },
    ScalpableSwing { holding: Holding, assessment: SwingAssessment },
}
pub trait PortfolioEventSink: Send + Sync + 'static {
    fn publish(&self, event: &PortfolioEvent) -> Result<(), PortfolioError>;
}

#[derive(Clone, Debug)]
pub struct StoredPortfolioState {
    pub version: &'static str,
    pub holdings: Vec<Holding>,
    pub saved_wall_ms: u64,
}
pub trait PortfolioStore: Send + Sync + 'static {
    fn load(&self, timeout: Duration) -> Result<Option<StoredPortfolioState>, PortfolioError>;
    fn save_atomic(&self, state: &StoredPortfolioState, timeout: Duration)
        -> Result<(), PortfolioError>;
}

#[derive(Clone, Debug, Default)]
pub struct PortfolioStats {
    pub total_scans: u64,
    pub account_changes: u64,
    pub price_changes: u64,
    pub holdings: usize,
    pub total_value_atomic: u128,
    pub cumulative_unrealized_pnl_atomic: i128,
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { owner_id: String, restored_holdings: usize,
        wall_ms: u64, mono_ms: u64 },
    ScanCompleted { scanned_accounts: usize, holdings: usize,
        total_value_atomic: u128, wall_ms: u64, mono_ms: u64 },
    StateChanged { event: PortfolioEvent, wall_ms: u64, mono_ms: u64 },
    Flushed { stats: PortfolioStats, wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), PortfolioError>;
    fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), PortfolioError>;
}

#[derive(Clone, Debug)]
pub struct PortfolioStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub started: bool,
    pub stats: PortfolioStats,
    pub emergency_depth: usize,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    holdings: HashMap<String, Holding>,
    stats: PortfolioStats,
    event_history: VecDeque<PortfolioEvent>,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    started: bool,
    mutation_running: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), PortfolioError>>,
}

pub struct PortfolioStateTracker {
    owner_id: String,
    scanner: Arc<dyn PortfolioScanner>,
    prices: Arc<dyn PriceSource>,
    subscription: Arc<dyn AccountSubscription>,
    volatility: Arc<dyn VolatilityAnalyzer>,
    events: Arc<dyn PortfolioEventSink>,
    store: Arc<dyn PortfolioStore>,
    journal: Arc<dyn Journal>,
    policy: PortfolioPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started_at: Instant,
}
impl PortfolioStateTracker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(owner_id: impl Into<String>, scanner: Arc<dyn PortfolioScanner>,
        prices: Arc<dyn PriceSource>, subscription: Arc<dyn AccountSubscription>,
        volatility: Arc<dyn VolatilityAnalyzer>, events: Arc<dyn PortfolioEventSink>,
        store: Arc<dyn PortfolioStore>, journal: Arc<dyn Journal>,
        policy: PortfolioPolicy) -> Result<Self, PortfolioError> {
        let policy = policy.validate()?;
        let owner_id = validated(&owner_id.into(), policy.max_identifier_len)?;
        let mut holdings = HashMap::with_capacity(policy.holding_capacity);
        if let Some(saved) = store.load(policy.persistence_timeout)? {
            for holding in saved.holdings.into_iter().take(policy.holding_capacity) {
                validate_holding(&holding, &policy)?;
                holdings.insert(holding.asset_id.clone(), holding);
            }
        }
        let stats = calculate_stats(&holdings)?;
        let tracker = Self { owner_id: owner_id.clone(), scanner, prices, subscription,
            volatility, events, store, journal, policy: policy.clone(),
            state: Mutex::new(State { holdings, stats, event_history:
                VecDeque::with_capacity(policy.event_history_capacity),
                emergency: VecDeque::new(), healthy: true, shutting_down: false,
                started: false, mutation_running: false, flush_in_progress: false,
                flush_result: None }), state_cv: Condvar::new(),
            flush_cv: Condvar::new(), started_at: Instant::now() };
        let restored = tracker.state.lock().map_err(poison)?.holdings.len();
        tracker.journal_or_buffer(JournalEvent::Initialized { owner_id,
            restored_holdings: restored, wall_ms: unix_ms(),
            mono_ms: millis(tracker.started_at.elapsed()) })?;
        Ok(tracker)
    }

    pub fn start(&self) -> Result<PortfolioStats, PortfolioError> {
        self.ensure_running()?;
        let stats = self.scan_once()?;
        let assets: Vec<String> = self.state.lock().map_err(poison)?
            .holdings.keys().cloned().collect();
        if !assets.is_empty() {
            self.prices.watch(&assets)?;
            self.subscription.subscribe(&assets)?;
        }
        self.prices.set_active_positions(!assets.is_empty())?;
        self.state.lock().map_err(poison)?.started = true;
        Ok(stats)
    }

    pub fn scan_once(&self) -> Result<PortfolioStats, PortfolioError> {
        self.ensure_running()?;
        let _guard = self.begin_mutation()?;
        let accounts = self.scanner.scan(&self.owner_id, self.policy.holding_capacity)?;
        let mut aggregated: BTreeMap<String, (u128, u8)> = BTreeMap::new();
        for account in &accounts {
            validated(&account.asset_id, self.policy.max_identifier_len)?;
            if account.balance_atomic == 0 { continue; }
            let entry = aggregated.entry(account.asset_id.clone()).or_insert((0, account.decimals));
            if entry.1 != account.decimals {
                return Err(PortfolioError::invalid("inconsistent decimals for one asset"));
            }
            entry.0 = entry.0.checked_add(account.balance_atomic).ok_or_else(||
                PortfolioError::new(ErrorKind::Arithmetic, "asset balance overflow", false))?;
        }
        if aggregated.len() > self.policy.holding_capacity {
            return Err(PortfolioError::new(ErrorKind::Capacity,
                "holding capacity exceeded during scan", false));
        }
        let old = self.state.lock().map_err(poison)?.holdings.clone();
        let mut next = HashMap::with_capacity(aggregated.len());
        for (asset_id, (balance, decimals)) in aggregated {
            let quote = self.prices.current(&asset_id)?
                .or(self.prices.refresh(&asset_id)?)
                .unwrap_or(PriceQuote { asset_id: asset_id.clone(),
                    quote_atomic_per_whole_asset: 0, sequence: 0,
                    observed_wall_ms: unix_ms() });
            let entry = old.get(&asset_id)
                .map(|holding| holding.entry_price_atomic_per_whole_asset)
                .filter(|value| *value > 0)
                .unwrap_or(quote.quote_atomic_per_whole_asset);
            let holding = build_holding(asset_id.clone(), balance, decimals,
                quote.quote_atomic_per_whole_asset, entry, quote.sequence,
                quote.observed_wall_ms)?;
            if holding.price_atomic_per_whole_asset > 0 {
                self.volatility.calibrate(&asset_id,
                    holding.price_atomic_per_whole_asset, holding.value_atomic)?;
            }
            next.insert(asset_id, holding);
        }
        let stats = calculate_stats(&next)?;
        self.journal_or_buffer(JournalEvent::ScanCompleted {
            scanned_accounts: accounts.len(), holdings: stats.holdings,
            total_value_atomic: stats.total_value_atomic,
            wall_ms: unix_ms(), mono_ms: millis(self.started_at.elapsed()) })?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.holdings = next;
            state.stats = stats.clone();
            state.stats.total_scans = state.stats.total_scans.saturating_add(1);
        }
        self.persist()?;
        Ok(self.status().stats)
    }

    pub fn apply_account_change(&self, change: AccountChange)
        -> Result<(), PortfolioError> {
        self.ensure_running()?;
        validate_change(&change, &self.policy)?;
        let _guard = self.begin_mutation()?;
        let event = {
            let state = self.state.lock().map_err(poison)?;
            let existing = state.holdings.get(&change.asset_id).cloned();
            drop(state);
            if change.balance_atomic == 0 {
                PortfolioEvent::HoldingRemoved { asset_id: change.asset_id.clone(),
                    sequence: change.sequence, wall_ms: change.observed_wall_ms }
            } else {
                let price = existing.as_ref().map(|h| h.price_atomic_per_whole_asset)
                    .filter(|value| *value > 0)
                    .or(self.prices.current(&change.asset_id)?
                        .map(|quote| quote.quote_atomic_per_whole_asset))
                    .unwrap_or(0);
                let entry = existing.as_ref()
                    .map(|h| h.entry_price_atomic_per_whole_asset)
                    .filter(|value| *value > 0).unwrap_or(price);
                PortfolioEvent::BalanceChanged { holding: build_holding(
                    change.asset_id.clone(), change.balance_atomic, change.decimals,
                    price, entry, change.sequence, change.observed_wall_ms)? }
            }
        };
        self.commit_event(event)
    }

    pub fn apply_price_change(&self, change: PriceChange)
        -> Result<(), PortfolioError> {
        self.ensure_running()?;
        validate_price_change(&change, &self.policy)?;
        let _guard = self.begin_mutation()?;
        let existing = self.state.lock().map_err(poison)?
            .holdings.get(&change.asset_id).cloned();
        let Some(existing) = existing else { return Ok(()); };
        if change.sequence < existing.last_sequence { return Ok(()); }
        let holding = build_holding(change.asset_id.clone(), existing.balance_atomic,
            existing.decimals, change.new_price_atomic,
            existing.entry_price_atomic_per_whole_asset,
            change.sequence, change.observed_wall_ms)?;
        self.commit_event(PortfolioEvent::PriceChanged {
            holding: holding.clone(), change_ppm: change.change_ppm })?;
        let spike = PortfolioEvent::PriceSpike {
            holding: holding.clone(), change_ppm: change.change_ppm };
        self.publish_only(spike)?;
        let swing = self.volatility.assess_swing(&change.asset_id,
            change.old_price_atomic, change.new_price_atomic)?;
        if swing.qualifies {
            self.publish_only(PortfolioEvent::ScalpableSwing { holding, assessment: swing })?;
        }
        Ok(())
    }

    fn commit_event(&self, event: PortfolioEvent) -> Result<(), PortfolioError> {
        self.journal_or_buffer(JournalEvent::StateChanged { event: event.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started_at.elapsed()) })?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            match &event {
                PortfolioEvent::BalanceChanged { holding }
                | PortfolioEvent::PriceChanged { holding, .. } => {
                    state.holdings.insert(holding.asset_id.clone(), holding.clone());
                }
                PortfolioEvent::HoldingRemoved { asset_id, .. } => {
                    state.holdings.remove(asset_id);
                }
                PortfolioEvent::PriceSpike { .. } | PortfolioEvent::ScalpableSwing { .. } => {}
            }
            match event {
                PortfolioEvent::BalanceChanged { .. } | PortfolioEvent::HoldingRemoved { .. } =>
                    state.stats.account_changes = state.stats.account_changes.saturating_add(1),
                PortfolioEvent::PriceChanged { .. } =>
                    state.stats.price_changes = state.stats.price_changes.saturating_add(1),
                _ => {}
            }
            state.stats = merge_counts(calculate_stats(&state.holdings)?, &state.stats);
            push_history(&mut state, event.clone(), self.policy.event_history_capacity);
        }
        if let PortfolioEvent::HoldingRemoved { asset_id, .. } = &event {
            self.prices.unwatch(asset_id)?;
        }
        self.prices.set_active_positions(!self.state.lock().map_err(poison)?.holdings.is_empty())?;
        self.events.publish(&event)?;
        self.persist()
    }

    fn publish_only(&self, event: PortfolioEvent) -> Result<(), PortfolioError> {
        self.events.publish(&event)?;
        let mut state = self.state.lock().map_err(poison)?;
        push_history(&mut state, event, self.policy.event_history_capacity);
        Ok(())
    }

    pub fn holdings(&self) -> Vec<Holding> {
        let Ok(state) = self.state.lock() else { return Vec::new(); };
        let mut holdings: Vec<_> = state.holdings.values().cloned().collect();
        holdings.sort_by(|left, right| left.asset_id.cmp(&right.asset_id));
        holdings
    }
    pub fn status(&self) -> PortfolioStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        PortfolioStatus { component: "PortfolioStateTracker", version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down, started: state.started,
            stats: state.stats.clone(), emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started_at.elapsed()), wall_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), PortfolioError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.mutation_running { state = self.state_cv.wait(state).map_err(poison)?; }
        drop(state);
        let result = self.subscription.unsubscribe_all()
            .and_then(|_| self.persist())
            .and_then(|_| self.persist_emergency())
            .and_then(|_| self.journal.append(&JournalEvent::Flushed {
                stats: self.status().stats, wall_ms: unix_ms(),
                mono_ms: millis(self.started_at.elapsed()) }, self.policy.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        state.started = false;
        if result.is_err() { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn begin_mutation(&self) -> Result<MutationGuard<'_>, PortfolioError> {
        let mut state = self.state.lock().map_err(poison)?;
        while state.mutation_running && !state.shutting_down {
            state = self.state_cv.wait(state).map_err(poison)?;
        }
        if state.shutting_down {
            return Err(PortfolioError::new(ErrorKind::ShuttingDown,
                "portfolio tracker is shutting down", false));
        }
        state.mutation_running = true;
        Ok(MutationGuard { state: &self.state, cv: &self.state_cv })
    }
    fn persist(&self) -> Result<(), PortfolioError> {
        let snapshot = StoredPortfolioState { version: VERSION,
            holdings: self.holdings(), saved_wall_ms: unix_ms() };
        self.store.save_atomic(&snapshot, self.policy.persistence_timeout)
    }
    fn persist_emergency(&self) -> Result<(), PortfolioError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(()); }
        self.journal.persist_emergency_atomic(&batch, self.policy.journal_timeout)?;
        self.state.lock().map_err(poison)?.emergency.clear();
        Ok(())
    }
    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), PortfolioError> {
        match self.journal.append(&event, self.policy.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.policy.emergency_capacity {
                    state.healthy = false;
                    return Err(PortfolioError::new(ErrorKind::Capacity,
                        "emergency journal full; portfolio mutation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), PortfolioError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(PortfolioError::new(ErrorKind::ShuttingDown,
                "portfolio tracker is shut down", false))
        } else { Ok(()) }
    }
}

struct MutationGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for MutationGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.mutation_running = false;
            self.cv.notify_all();
        }
    }
}
fn build_holding(asset_id: String, balance: u128, decimals: u8, price: u128,
    entry_price: u128, sequence: u64, wall_ms: u64) -> Result<Holding, PortfolioError> {
    if decimals > 38 { return Err(PortfolioError::invalid("asset decimals exceed supported range")); }
    let scale = 10u128.checked_pow(u32::from(decimals)).ok_or_else(||
        PortfolioError::new(ErrorKind::Arithmetic, "decimal scale overflow", false))?;
    let value = balance.checked_mul(price).map(|value| value / scale).ok_or_else(||
        PortfolioError::new(ErrorKind::Arithmetic, "holding value overflow", false))?;
    let diff = i128::try_from(price).map_err(|_| PortfolioError::new(
        ErrorKind::Arithmetic, "price exceeds signed PnL range", false))?
        .checked_sub(i128::try_from(entry_price).map_err(|_| PortfolioError::new(
            ErrorKind::Arithmetic, "entry price exceeds signed PnL range", false))?)
        .ok_or_else(|| PortfolioError::new(ErrorKind::Arithmetic,
            "price difference overflow", false))?;
    let pnl = diff.checked_mul(i128::try_from(balance).map_err(|_| PortfolioError::new(
        ErrorKind::Arithmetic, "balance exceeds signed PnL range", false))?)
        .map(|scaled| scaled / i128::try_from(scale).unwrap_or(i128::MAX))
        .ok_or_else(|| PortfolioError::new(ErrorKind::Arithmetic,
            "holding PnL overflow", false))?;
    Ok(Holding { asset_id, balance_atomic: balance, decimals,
        price_atomic_per_whole_asset: price, value_atomic: value,
        entry_price_atomic_per_whole_asset: entry_price,
        unrealized_pnl_atomic: pnl, last_sequence: sequence,
        last_update_wall_ms: wall_ms })
}
fn calculate_stats(holdings: &HashMap<String, Holding>)
    -> Result<PortfolioStats, PortfolioError> {
    let mut total_value = 0u128;
    let mut pnl = 0i128;
    for holding in holdings.values() {
        total_value = total_value.checked_add(holding.value_atomic).ok_or_else(||
            PortfolioError::new(ErrorKind::Arithmetic, "portfolio value overflow", false))?;
        pnl = pnl.checked_add(holding.unrealized_pnl_atomic).ok_or_else(||
            PortfolioError::new(ErrorKind::Arithmetic, "portfolio PnL overflow", false))?;
    }
    Ok(PortfolioStats { holdings: holdings.len(), total_value_atomic: total_value,
        cumulative_unrealized_pnl_atomic: pnl, ..PortfolioStats::default() })
}
fn merge_counts(mut calculated: PortfolioStats, old: &PortfolioStats) -> PortfolioStats {
    calculated.total_scans = old.total_scans;
    calculated.account_changes = old.account_changes;
    calculated.price_changes = old.price_changes;
    calculated
}
fn push_history(state: &mut State, event: PortfolioEvent, capacity: usize) {
    if state.event_history.len() == capacity { state.event_history.pop_front(); }
    state.event_history.push_back(event);
}
fn validate_holding(holding: &Holding, policy: &PortfolioPolicy) -> Result<(), PortfolioError> {
    validated(&holding.asset_id, policy.max_identifier_len)?;
    if holding.decimals > 38 { Err(PortfolioError::invalid("stored holding decimals invalid")) }
    else { Ok(()) }
}
fn validate_change(change: &AccountChange, policy: &PortfolioPolicy) -> Result<(), PortfolioError> {
    validated(&change.asset_id, policy.max_identifier_len)?;
    if change.decimals > 38 || change.observed_wall_ms == 0
        || change.observed_wall_ms > unix_ms().saturating_add(300_000) {
        Err(PortfolioError::invalid("account change failed validation"))
    } else { Ok(()) }
}
fn validate_price_change(change: &PriceChange, policy: &PortfolioPolicy)
    -> Result<(), PortfolioError> {
    validated(&change.asset_id, policy.max_identifier_len)?;
    if change.new_price_atomic == 0 || !(-PPM_SCALE..=PPM_SCALE * 100).contains(&change.change_ppm)
        || change.observed_wall_ms == 0
        || change.observed_wall_ms > unix_ms().saturating_add(300_000) {
        Err(PortfolioError::invalid("price change failed validation"))
    } else { Ok(()) }
}
fn validated(value: &str, max: usize) -> Result<String, PortfolioError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(PortfolioError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> PortfolioError {
    PortfolioError::new(ErrorKind::Poisoned, "portfolio-tracker lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
