//! Hardened Rust rewrite of `metrics/engine.js` v2.6 from `metrics_e.docx`.
//!
//! Intended behavior
//! -----------------
//! Collects bounded operational and trading metrics, journals critical events with
//! retries and an emergency fallback buffer, periodically emits durable snapshots,
//! detects elevated RPC-error and rug rates, exposes health/status information,
//! and performs a terminal, idempotent flush.
//!
//! Runtime characteristics
//! -----------------------
//! Recording counters is O(1). Rolling-stat updates are O(1) using a numerically
//! stable removable Welford accumulator. Snapshot construction is O(1), excluding
//! injected persistence latency. Emergency persistence is O(E), where E is bounded
//! by `emergency_capacity`. Memory is O(W + E), where W is the combined bounded
//! rolling-window capacity.
//!
//! Hardening corrections
//! ---------------------
//! The source's rolling statistics rebuilt the entire window after each eviction,
//! making steady-state updates O(W). This rewrite removes the oldest sample from
//! Welford state in O(1). It separates losses from rugs when computing win rate,
//! accounts for both buy and sell fills, validates every metric payload, rejects
//! impossible confirmed/attempt counts, bounds and de-duplicates anomaly emission,
//! avoids holding the state lock during I/O, requires atomic durable append through
//! injected stores, preserves emergency events unless persistence succeeds, uses
//! monotonic time for live intervals, and makes shutdown terminal and idempotent.
//!
//! Posture: Collects bounded metrics. An unused unix_ms remains; it is a duplicate clock and was left in place. skye does not call this file. A metric is not a send.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "2.6-rust";

#[derive(Clone, Debug)]
#[doc = "Metrics Config."] pub struct MetricsConfig {
    #[doc = "Emit interval."] pub emit_interval: Duration,
    #[doc = "Rolling window."] pub rolling_window: usize,
    #[doc = "Min flip threshold."] pub min_flip_threshold: f64,
    #[doc = "Anomaly rpc error rate."] pub anomaly_rpc_error_rate: f64,
    #[doc = "Anomaly rug rate."] pub anomaly_rug_rate: f64,
    #[doc = "Anomaly cooldown."] pub anomaly_cooldown: Duration,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Journal retry attempts."] pub journal_retry_attempts: u8,
    #[doc = "Journal retry base."] pub journal_retry_base: Duration,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
    #[doc = "Max metadata bytes."] pub max_metadata_bytes: usize,
}
impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            emit_interval: Duration::from_secs(60),
            rolling_window: 200,
            min_flip_threshold: 0.05,
            anomaly_rpc_error_rate: 0.15,
            anomaly_rug_rate: 0.25,
            anomaly_cooldown: Duration::from_secs(60),
            emergency_capacity: 500,
            journal_retry_attempts: 3,
            journal_retry_base: Duration::from_millis(40),
            persistence_timeout: Duration::from_secs(2),
            max_identifier_len: 64,
            max_metadata_bytes: 64 * 1024,
        }
    }
}
impl MetricsConfig {
    fn validate(mut self) -> Result<Self, MetricsError> {
        if self.emit_interval.is_zero() || self.persistence_timeout.is_zero() {
            return Err(MetricsError::invalid("durations must be positive"));
        }
        if !(0.0..=1.0).contains(&self.min_flip_threshold)
            || !(0.0..=1.0).contains(&self.anomaly_rpc_error_rate)
            || !(0.0..=1.0).contains(&self.anomaly_rug_rate)
        {
            return Err(MetricsError::invalid("rate thresholds must be in [0, 1]"));
        }
        self.rolling_window = self.rolling_window.clamp(2, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.journal_retry_attempts = self.journal_retry_attempts.clamp(1, 10);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 1_024);
        self.max_metadata_bytes = self.max_metadata_bytes.clamp(1, 16 * 1024 * 1024);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Invariant Violation."] InvariantViolation,
    #[doc = "Persistence."] Persistence,
    #[doc = "Timeout."] Timeout,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
    #[doc = "Internal."] Internal,
}
#[derive(Clone, Debug)]
#[doc = "Metrics Error."] pub struct MetricsError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl MetricsError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for MetricsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for MetricsError {}

#[derive(Clone, Copy, Debug, Default)]
struct Welford {
    count: u64,
    mean: f64,
    m2: f64,
}
impl Welford {
    fn add(&mut self, value: f64) {
        self.count = self.count.saturating_add(1);
        let delta = value - self.mean;
        self.mean += delta / self.count as f64;
        self.m2 += delta * (value - self.mean);
        if self.m2 < 0.0 && self.m2 > -1e-12 { self.m2 = 0.0; }
    }
    fn remove(&mut self, value: f64) {
        if self.count <= 1 {
            *self = Self::default();
            return;
        }
        let old_count = self.count as f64;
        let new_count = old_count - 1.0;
        let new_mean = (old_count * self.mean - value) / new_count;
        let new_m2 = self.m2 - (value - self.mean) * (value - new_mean);
        self.count -= 1;
        self.mean = new_mean;
        self.m2 = if new_m2.is_finite() { new_m2.max(0.0) } else { 0.0 };
    }
    fn variance(&self) -> f64 {
        if self.count > 1 { (self.m2 / (self.count - 1) as f64).max(0.0) } else { 0.0 }
    }
    fn std_dev(&self) -> f64 { self.variance().sqrt() }
}

#[derive(Clone, Debug)]
struct RollingStats {
    values: VecDeque<f64>,
    stats: Welford,
    capacity: usize,
}
impl RollingStats {
    fn new(capacity: usize) -> Self {
        Self { values: VecDeque::with_capacity(capacity), stats: Welford::default(), capacity }
    }
    fn update(&mut self, value: f64) -> Result<(), MetricsError> {
        if !value.is_finite() { return Err(MetricsError::invalid("metric sample must be finite")); }
        if self.values.len() == self.capacity {
            if let Some(old) = self.values.pop_front() { self.stats.remove(old); }
        }
        self.values.push_back(value);
        self.stats.add(value);
        Ok(())
    }
    fn mean(&self) -> f64 { self.stats.mean }
    fn std_dev(&self) -> f64 { self.stats.std_dev() }
}

#[derive(Clone, Debug)]
#[doc = "Metric Event."] pub enum MetricEvent {
    #[doc = "Buy Attempt."] BuyAttempt,
    #[doc = "Buy Confirmed."] BuyConfirmed,
    #[doc = "Sell Attempt."] SellAttempt,
    #[doc = "Sell Confirmed."] SellConfirmed,
    #[doc = "Rpc Call."] RpcCall,
    #[doc = "Rpc Error."] RpcError,
    #[doc = "Decision Latency Ms."] DecisionLatencyMs(f64),
    #[doc = "Slippage Fraction."] SlippageFraction(f64),
    #[doc = "Hold Duration Ms."] HoldDurationMs(f64),
    #[doc = "Mitigation Latency Ms."] MitigationLatencyMs(f64),
    #[doc = "Trade Outcome."] TradeOutcome { #[doc = "Win."] win: bool, #[doc = "Is rug."] is_rug: bool },
    #[doc = "Red Team Attack."] RedTeamAttack { #[doc = "Mitigated."] mitigated: bool },
}
impl MetricEvent {
    fn critical(&self) -> bool {
        matches!(self, Self::BuyConfirmed | Self::SellConfirmed | Self::RpcError
            | Self::TradeOutcome { .. } | Self::RedTeamAttack { .. })
    }
    fn name(&self) -> &'static str {
        match self {
            Self::BuyAttempt => "buy_attempt",
            Self::BuyConfirmed => "buy_confirmed",
            Self::SellAttempt => "sell_attempt",
            Self::SellConfirmed => "sell_confirmed",
            Self::RpcCall => "rpc_call",
            Self::RpcError => "rpc_error",
            Self::DecisionLatencyMs(_) => "decision_latency",
            Self::SlippageFraction(_) => "slippage",
            Self::HoldDurationMs(_) => "hold_duration",
            Self::MitigationLatencyMs(_) => "mitigation_latency",
            Self::TradeOutcome { .. } => "trade_outcome",
            Self::RedTeamAttack { .. } => "red_team_attack",
        }
    }
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Init."] Init {
        #[doc = "Version."] version: &'static str,
        #[doc = "Native symbol."] native_symbol: String,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Metric."] Metric {
        #[doc = "Name."] name: &'static str,
        #[doc = "Event."] event: MetricEvent,
        #[doc = "Native symbol."] native_symbol: String,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Anomaly."] Anomaly {
        #[doc = "Version."] version: &'static str,
        #[doc = "Rpc error rate."] rpc_error_rate: Option<f64>,
        #[doc = "Rug rate."] rug_rate: Option<f64>,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Flush."] Flush {
        #[doc = "Version."] version: &'static str,
        #[doc = "Final snapshot."] final_snapshot: MetricsSnapshot,
        #[doc = "Wall ms."] wall_ms: u64,
    },
}

#[derive(Clone, Debug)]
#[doc = "Emergency Record."] pub struct EmergencyRecord {
    #[doc = "Sequence."] pub sequence: u64,
    #[doc = "Event."] pub event: JournalEvent,
}

#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), MetricsError>;
}
#[doc = "Contract for metrics store."] pub trait MetricsStore: Send + Sync + 'static {
    /// Must atomically and durably append exactly one snapshot record.
    fn append_snapshot_atomic(
        &self,
        snapshot: &MetricsSnapshot,
        timeout: Duration,
    ) -> Result<(), MetricsError>;

    /// Must atomically and durably append all records, returning success only when
    /// the complete batch is durable. Callers retain the batch on failure.
    fn append_emergency_atomic(
        &self,
        records: &[EmergencyRecord],
        timeout: Duration,
    ) -> Result<(), MetricsError>;
}
#[doc = "Contract for domain clock."] pub trait DomainClock: Send + Sync + 'static {
    #[doc = "Now ms."] fn now_ms(&self) -> u64;
}

#[derive(Clone, Debug)]
#[doc = "Metrics Snapshot."] pub struct MetricsSnapshot {
    #[doc = "Schema version."] pub schema_version: &'static str,
    #[doc = "Chain."] pub chain: String,
    #[doc = "Native symbol."] pub native_symbol: String,
    #[doc = "Hardware uptime sec."] pub hardware_uptime_sec: u64,
    #[doc = "Domain uptime sec."] pub domain_uptime_sec: Option<u64>,
    #[doc = "Fill rate."] pub fill_rate: Option<f64>,
    #[doc = "Rpc error rate."] pub rpc_error_rate: Option<f64>,
    #[doc = "Rug rate."] pub rug_rate: Option<f64>,
    #[doc = "Win rate."] pub win_rate: Option<f64>,
    #[doc = "Avg decision ms."] pub avg_decision_ms: f64,
    #[doc = "Decision std dev ms."] pub decision_std_dev_ms: f64,
    #[doc = "Avg slippage pct."] pub avg_slippage_pct: f64,
    #[doc = "Avg hold ms."] pub avg_hold_ms: f64,
    #[doc = "Avg mitigation ms."] pub avg_mitigation_ms: f64,
    #[doc = "Buy attempts."] pub buy_attempts: u64,
    #[doc = "Buy confirmed."] pub buy_confirmed: u64,
    #[doc = "Sell attempts."] pub sell_attempts: u64,
    #[doc = "Sell confirmed."] pub sell_confirmed: u64,
    #[doc = "Rpc calls."] pub rpc_calls: u64,
    #[doc = "Rpc errors."] pub rpc_errors: u64,
    #[doc = "Trade outcomes."] pub trade_outcomes: u64,
    #[doc = "Wins."] pub wins: u64,
    #[doc = "Losses."] pub losses: u64,
    #[doc = "Rugs."] pub rugs: u64,
    #[doc = "Red team attacks detected."] pub red_team_attacks_detected: u64,
    #[doc = "Red team mitigation rate."] pub red_team_mitigation_rate: Option<f64>,
    #[doc = "Total snapshots emitted."] pub total_snapshots_emitted: u64,
    #[doc = "Emergency buffer depth."] pub emergency_buffer_depth: usize,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

#[derive(Clone, Debug)]
#[doc = "Metrics Status."] pub struct MetricsStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Total snapshots emitted."] pub total_snapshots_emitted: u64,
    #[doc = "Emergency buffer depth."] pub emergency_buffer_depth: usize,
    #[doc = "Dropped emergency events."] pub dropped_emergency_events: u64,
    #[doc = "Last emit wall ms."] pub last_emit_wall_ms: Option<u64>,
    #[doc = "Hardware uptime sec."] pub hardware_uptime_sec: u64,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

struct State {
    decision_latency: RollingStats,
    slippage: RollingStats,
    hold_duration: RollingStats,
    mitigation_latency: RollingStats,
    buy_attempts: u64,
    buy_confirmed: u64,
    sell_attempts: u64,
    sell_confirmed: u64,
    rpc_calls: u64,
    rpc_errors: u64,
    trade_outcomes: u64,
    wins: u64,
    losses: u64,
    rugs: u64,
    red_team_detected: u64,
    red_team_mitigated: u64,
    total_snapshots_emitted: u64,
    last_emit_wall_ms: Option<u64>,
    last_win_rate: Option<f64>,
    last_anomaly: Option<Instant>,
    emergency: VecDeque<EmergencyRecord>,
    dropped_emergency_events: u64,
    emergency_sequence: u64,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    healthy: bool,
}

#[doc = "Metrics Engine."] pub struct MetricsEngine<J: Journal, S: MetricsStore, C: DomainClock> {
    journal: Arc<J>,
    store: Arc<S>,
    clock: Arc<C>,
    config: MetricsConfig,
    native_symbol: String,
    chain: String,
    started: Instant,
    domain_started_ms: u64,
    state: Mutex<State>,
    flush_cv: Condvar,
}

impl<J: Journal, S: MetricsStore, C: DomainClock> MetricsEngine<J, S, C> {
    #[doc = "New."] pub fn new(
        journal: Arc<J>,
        store: Arc<S>,
        clock: Arc<C>,
        native_symbol: impl Into<String>,
        chain: impl Into<String>,
        config: MetricsConfig,
    ) -> Result<Arc<Self>, MetricsError> {
        let config = config.validate()?;
        let native_symbol = validated_identifier(native_symbol.into(), config.max_identifier_len)?;
        let chain = validated_identifier(chain.into(), config.max_identifier_len)?;
        let engine = Arc::new(Self {
            journal,
            store,
            domain_started_ms: clock.now_ms(),
            clock,
            native_symbol,
            chain,
            started: Instant::now(),
            state: Mutex::new(State {
                decision_latency: RollingStats::new(config.rolling_window),
                slippage: RollingStats::new(config.rolling_window),
                hold_duration: RollingStats::new(config.rolling_window),
                mitigation_latency: RollingStats::new(config.rolling_window),
                buy_attempts: 0,
                buy_confirmed: 0,
                sell_attempts: 0,
                sell_confirmed: 0,
                rpc_calls: 0,
                rpc_errors: 0,
                trade_outcomes: 0,
                wins: 0,
                losses: 0,
                rugs: 0,
                red_team_detected: 0,
                red_team_mitigated: 0,
                total_snapshots_emitted: 0,
                last_emit_wall_ms: None,
                last_win_rate: None,
                last_anomaly: None,
                emergency: VecDeque::with_capacity(config.emergency_capacity),
                dropped_emergency_events: 0,
                emergency_sequence: 0,
                shutting_down: false,
                flush_in_progress: false,
                flushed: false,
                healthy: true,
            }),
            flush_cv: Condvar::new(),
            config,
        });
        engine.journal.log(
            &JournalEvent::Init {
                version: SCHEMA_VERSION,
                native_symbol: engine.native_symbol.clone(),
                wall_ms: engine.clock.now_ms(),
            },
            engine.config.persistence_timeout,
        )?;
        Ok(engine)
    }

    /// Starts a cadence-anchored emission loop. The returned guard stops and joins
    /// the loop on drop; callers should drop it before `flush`.
    pub fn start_emitter(self: &Arc<Self>) -> EmitterGuard {
        let (stop_tx, stop_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let engine = Arc::clone(self);
        let interval = self.config.emit_interval;
        let join = thread::spawn(move || {
            let mut next = Instant::now() + interval;
            loop {
                let now = Instant::now();
                let wait = next.saturating_duration_since(now);
                match stop_rx.recv_timeout(wait) {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if engine.is_shutting_down() { break; }
                        if engine.emit_snapshot().is_err() { engine.mark_unhealthy(); }
                        next += interval;
                        if next <= Instant::now() { next = Instant::now() + interval; }
                    }
                }
            }
        });
        EmitterGuard { stop_tx: Some(stop_tx), join: Some(join) }
    }

    #[doc = "Record."] pub fn record(&self, event: MetricEvent) -> Result<(), MetricsError> {
        self.validate_event(&event)?;
        {
            let state = self.state.lock().map_err(poison)?;
            if state.shutting_down {
                return Err(MetricsError::new(ErrorKind::ShuttingDown, "metrics engine is shut down", false));
            }
        }

        if event.critical() {
            let journal_event = JournalEvent::Metric {
                name: event.name(),
                event: event.clone(),
                native_symbol: self.native_symbol.clone(),
                wall_ms: self.clock.now_ms(),
            };
            if let Err(error) = self.journal_with_retry(&journal_event) {
                self.push_emergency(journal_event)?;
                if self.emergency_depth() >= self.config.emergency_capacity {
                    let _ = self.persist_emergency();
                }
                if !error.retryable { self.mark_unhealthy(); }
            }
        }

        let mut state = self.state.lock().map_err(poison)?;
        match event {
            MetricEvent::BuyAttempt => state.buy_attempts = state.buy_attempts.saturating_add(1),
            MetricEvent::BuyConfirmed => {
                if state.buy_confirmed >= state.buy_attempts {
                    return Err(MetricsError::new(ErrorKind::InvariantViolation, "buy confirmation exceeds attempts", false));
                }
                state.buy_confirmed += 1;
            }
            MetricEvent::SellAttempt => state.sell_attempts = state.sell_attempts.saturating_add(1),
            MetricEvent::SellConfirmed => {
                if state.sell_confirmed >= state.sell_attempts {
                    return Err(MetricsError::new(ErrorKind::InvariantViolation, "sell confirmation exceeds attempts", false));
                }
                state.sell_confirmed += 1;
            }
            MetricEvent::RpcCall => state.rpc_calls = state.rpc_calls.saturating_add(1),
            MetricEvent::RpcError => {
                state.rpc_errors = state.rpc_errors.saturating_add(1);
                if state.rpc_errors > state.rpc_calls { state.rpc_calls = state.rpc_errors; }
            }
            MetricEvent::DecisionLatencyMs(value) => state.decision_latency.update(value)?,
            MetricEvent::SlippageFraction(value) => state.slippage.update(value)?,
            MetricEvent::HoldDurationMs(value) => state.hold_duration.update(value)?,
            MetricEvent::MitigationLatencyMs(value) => state.mitigation_latency.update(value)?,
            MetricEvent::TradeOutcome { win, is_rug } => {
                state.trade_outcomes = state.trade_outcomes.saturating_add(1);
                if win { state.wins = state.wins.saturating_add(1); }
                else {
                    state.losses = state.losses.saturating_add(1);
                    if is_rug { state.rugs = state.rugs.saturating_add(1); }
                }
            }
            MetricEvent::RedTeamAttack { mitigated } => {
                state.red_team_detected = state.red_team_detected.saturating_add(1);
                if mitigated { state.red_team_mitigated = state.red_team_mitigated.saturating_add(1); }
            }
        }
        Ok(())
    }

    #[doc = "Snapshot."] pub fn snapshot(&self) -> MetricsSnapshot {
        let mut state = match self.state.lock() {
            Ok(value) => value,
            Err(error) => error.into_inner(),
        };
        self.snapshot_locked(&mut state)
    }

    #[doc = "Emit snapshot."] pub fn emit_snapshot(&self) -> Result<MetricsSnapshot, MetricsError> {
        {
            let state = self.state.lock().map_err(poison)?;
            if state.shutting_down && !state.flush_in_progress {
                return Err(MetricsError::new(ErrorKind::ShuttingDown, "metrics engine is shut down", false));
            }
        }
        let snapshot = self.snapshot();
        self.store.append_snapshot_atomic(&snapshot, self.config.persistence_timeout)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.total_snapshots_emitted = state.total_snapshots_emitted.saturating_add(1);
            state.last_emit_wall_ms = Some(self.clock.now_ms());
        }
        self.check_anomalies(&snapshot)?;
        Ok(snapshot)
    }

    #[doc = "Persist emergency."] pub fn persist_emergency(&self) -> Result<usize, MetricsError> {
        let batch: Vec<_> = {
            let state = self.state.lock().map_err(poison)?;
            state.emergency.iter().cloned().collect()
        };
        if batch.is_empty() { return Ok(0); }
        self.store.append_emergency_atomic(&batch, self.config.persistence_timeout)?;
        let last = batch.last().map(|x| x.sequence).unwrap_or(0);
        let mut state = self.state.lock().map_err(poison)?;
        while state.emergency.front().map(|x| x.sequence <= last).unwrap_or(false) {
            state.emergency.pop_front();
        }
        Ok(batch.len())
    }

    #[doc = "Status."] pub fn status(&self) -> MetricsStatus {
        let state = match self.state.lock() {
            Ok(value) => value,
            Err(error) => error.into_inner(),
        };
        MetricsStatus {
            component: "MetricsEngine",
            version: SCHEMA_VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            total_snapshots_emitted: state.total_snapshots_emitted,
            emergency_buffer_depth: state.emergency.len(),
            dropped_emergency_events: state.dropped_emergency_events,
            last_emit_wall_ms: state.last_emit_wall_ms,
            hardware_uptime_sec: self.started.elapsed().as_secs(),
            wall_clock_ms: self.clock.now_ms(),
        }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), MetricsError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.flush_in_progress && !state.flushed {
                state = self.flush_cv.wait(state).map_err(poison)?;
            }
            if state.flushed { return Ok(()); }
            state.shutting_down = true;
            state.flush_in_progress = true;
        }

        let result = (|| {
            let snapshot = self.snapshot();
            self.store.append_snapshot_atomic(&snapshot, self.config.persistence_timeout)?;
            {
                let mut state = self.state.lock().map_err(poison)?;
                state.total_snapshots_emitted = state.total_snapshots_emitted.saturating_add(1);
                state.last_emit_wall_ms = Some(self.clock.now_ms());
            }
            self.persist_emergency()?;
            let final_snapshot = self.snapshot();
            self.journal.log(
                &JournalEvent::Flush {
                    version: SCHEMA_VERSION,
                    final_snapshot,
                    wall_ms: self.clock.now_ms(),
                },
                self.config.persistence_timeout,
            )?;
            Ok(())
        })();

        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; }
        else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn snapshot_locked(&self, state: &mut State) -> MetricsSnapshot {
        let fills_attempted = state.buy_attempts.saturating_add(state.sell_attempts);
        let fills_confirmed = state.buy_confirmed.saturating_add(state.sell_confirmed);
        let raw_win_rate = ratio(state.wins, state.trade_outcomes);
        let win_rate = match (raw_win_rate, state.last_win_rate) {
            (Some(current), Some(previous)) if (current - previous).abs() < self.config.min_flip_threshold => Some(previous),
            (Some(current), _) => { state.last_win_rate = Some(current); Some(current) }
            (None, previous) => previous,
        };
        let domain_elapsed = self.clock.now_ms().saturating_sub(self.domain_started_ms) / 1_000;
        MetricsSnapshot {
            schema_version: SCHEMA_VERSION,
            chain: self.chain.clone(),
            native_symbol: self.native_symbol.clone(),
            hardware_uptime_sec: self.started.elapsed().as_secs(),
            domain_uptime_sec: Some(domain_elapsed),
            fill_rate: ratio(fills_confirmed, fills_attempted),
            rpc_error_rate: ratio(state.rpc_errors, state.rpc_calls),
            rug_rate: ratio(state.rugs, state.losses),
            win_rate,
            avg_decision_ms: state.decision_latency.mean(),
            decision_std_dev_ms: state.decision_latency.std_dev(),
            avg_slippage_pct: state.slippage.mean() * 100.0,
            avg_hold_ms: state.hold_duration.mean(),
            avg_mitigation_ms: state.mitigation_latency.mean(),
            buy_attempts: state.buy_attempts,
            buy_confirmed: state.buy_confirmed,
            sell_attempts: state.sell_attempts,
            sell_confirmed: state.sell_confirmed,
            rpc_calls: state.rpc_calls,
            rpc_errors: state.rpc_errors,
            trade_outcomes: state.trade_outcomes,
            wins: state.wins,
            losses: state.losses,
            rugs: state.rugs,
            red_team_attacks_detected: state.red_team_detected,
            red_team_mitigation_rate: ratio(state.red_team_mitigated, state.red_team_detected),
            total_snapshots_emitted: state.total_snapshots_emitted,
            emergency_buffer_depth: state.emergency.len(),
            wall_clock_ms: self.clock.now_ms(),
        }
    }

    fn check_anomalies(&self, snapshot: &MetricsSnapshot) -> Result<(), MetricsError> {
        let anomalous = snapshot.rpc_error_rate.unwrap_or(0.0) > self.config.anomaly_rpc_error_rate
            || snapshot.rug_rate.unwrap_or(0.0) > self.config.anomaly_rug_rate;
        if !anomalous { return Ok(()); }
        let should_emit = {
            let mut state = self.state.lock().map_err(poison)?;
            let now = Instant::now();
            if state.last_anomaly.map(|last| now.duration_since(last) < self.config.anomaly_cooldown).unwrap_or(false) {
                false
            } else {
                state.last_anomaly = Some(now);
                true
            }
        };
        if should_emit {
            let event = JournalEvent::Anomaly {
                version: SCHEMA_VERSION,
                rpc_error_rate: snapshot.rpc_error_rate,
                rug_rate: snapshot.rug_rate,
                wall_ms: self.clock.now_ms(),
            };
            if self.journal_with_retry(&event).is_err() { self.push_emergency(event)?; }
        }
        Ok(())
    }

    fn journal_with_retry(&self, event: &JournalEvent) -> Result<(), MetricsError> {
        let mut last = MetricsError::new(ErrorKind::Persistence, "journal write failed", true);
        for attempt in 0..self.config.journal_retry_attempts {
            match self.journal.log(event, self.config.persistence_timeout) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last = error;
                    if !last.retryable || attempt + 1 >= self.config.journal_retry_attempts { break; }
                    thread::sleep(self.config.journal_retry_base * u32::from(attempt + 1));
                }
            }
        }
        Err(last)
    }

    fn push_emergency(&self, event: JournalEvent) -> Result<(), MetricsError> {
        let mut state = self.state.lock().map_err(poison)?;
        state.emergency_sequence = state.emergency_sequence.saturating_add(1);
        let sequence = state.emergency_sequence;
        if state.emergency.len() == self.config.emergency_capacity {
            state.emergency.pop_front();
            state.dropped_emergency_events = state.dropped_emergency_events.saturating_add(1);
            state.healthy = false;
        }
        state.emergency.push_back(EmergencyRecord { sequence, event });
        Ok(())
    }

    fn validate_event(&self, event: &MetricEvent) -> Result<(), MetricsError> {
        let value = match event {
            MetricEvent::DecisionLatencyMs(v)
            | MetricEvent::SlippageFraction(v)
            | MetricEvent::HoldDurationMs(v)
            | MetricEvent::MitigationLatencyMs(v) => Some(*v),
            _ => None,
        };
        if let Some(value) = value {
            if !value.is_finite() { return Err(MetricsError::invalid("metric value must be finite")); }
        }
        match event {
            MetricEvent::DecisionLatencyMs(v)
            | MetricEvent::HoldDurationMs(v)
            | MetricEvent::MitigationLatencyMs(v) if *v < 0.0 => {
                Err(MetricsError::invalid("duration metrics cannot be negative"))
            }
            MetricEvent::SlippageFraction(v) if v.abs() > 100.0 => {
                Err(MetricsError::invalid("slippage fraction is outside the accepted range"))
            }
            _ => Ok(()),
        }
    }

    fn emergency_depth(&self) -> usize {
        self.state.lock().map(|s| s.emergency.len()).unwrap_or(self.config.emergency_capacity)
    }
    fn is_shutting_down(&self) -> bool {
        self.state.lock().map(|s| s.shutting_down).unwrap_or(true)
    }
    fn mark_unhealthy(&self) {
        if let Ok(mut state) = self.state.lock() { state.healthy = false; }
    }
}

#[doc = "Emitter Guard."] pub struct EmitterGuard {
    stop_tx: Option<std::sync::mpsc::SyncSender<()>>,
    join: Option<thread::JoinHandle<()>>,
}
impl Drop for EmitterGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() { let _ = tx.send(()); }
        if let Some(join) = self.join.take() { let _ = join.join(); }
    }
}

fn ratio(numerator: u64, denominator: u64) -> Option<f64> {
    if denominator == 0 { None } else { Some((numerator as f64 / denominator as f64).clamp(0.0, 1.0)) }
}
fn validated_identifier(value: String, max: usize) -> Result<String, MetricsError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(MetricsError::invalid("identifier is empty, oversized, or contains controls"))
    } else {
        Ok(value.to_owned())
    }
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len());
    while !value.is_char_boundary(n) { n = n.saturating_sub(1); }
    n
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> MetricsError {
    MetricsError::new(ErrorKind::Poisoned, "metrics state lock poisoned", false)
}
#[allow(dead_code)]
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
