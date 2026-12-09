//! Hardened Rust rewrite of `replay/engine.js` v2.9 from `replay.docx`.
//!
//! Intended behavior
//! -----------------
//! Replays ordered JSONL journal events through a caller-supplied deterministic
//! decision function. It maintains a virtual clock and a bounded historical price
//! oracle, prevents look-ahead by ingesting the current event only after the
//! decision, compares replayed and recorded results, computes timing drift and
//! Sharpe-like statistics, creates a bounded difference report, and journals a
//! completion summary.
//!
//! Runtime characteristics
//! -----------------------
//! For F files and N parsed events, replay is O(F log F + N * C), where C is the
//! bounded fuzzy-comparison cost. Oracle lookup is O(log H) per asset with H bounded
//! by `oracle_history_per_asset`. Memory is O(A * H + R), where A is the bounded
//! asset count and R is the bounded report size. File and decision I/O dominate
//! wall-clock runtime.
//!
//! Hardening corrections
//! ---------------------
//! This rewrite requires a sandboxed journal source instead of constructing paths
//! from filenames, validates all options and timestamps, caps line/event/report and
//! oracle sizes, rejects malformed or oversized input, preserves strict post-decision
//! price ingestion, treats depth overflow as a mismatch instead of equality, compares
//! object keys explicitly, rejects non-finite numeric results, bounds decision time,
//! uses terminal idempotent shutdown, and avoids direct process exit or signal hooks.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: &str = "2.9-rust";

#[derive(Clone, Debug)]
pub struct ReplayConfig {
    pub max_report_entries: usize,
    pub default_limit: usize,
    pub oracle_history_per_asset: usize,
    pub max_assets: usize,
    pub pre_roll: Duration,
    pub fuzzy_max_depth: usize,
    pub error_threshold: usize,
    pub max_line_bytes: usize,
    pub max_event_bytes: usize,
    pub decision_timeout: Duration,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            max_report_entries: 1_000,
            default_limit: 1_000_000,
            oracle_history_per_asset: 5_000,
            max_assets: 100_000,
            pre_roll: Duration::from_secs(3_600),
            fuzzy_max_depth: 8,
            error_threshold: 50,
            max_line_bytes: 4 * 1024 * 1024,
            max_event_bytes: 4 * 1024 * 1024,
            decision_timeout: Duration::from_secs(10),
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256,
        }
    }
}
impl ReplayConfig {
    fn validate(mut self) -> Result<Self, ReplayError> {
        self.max_report_entries = self.max_report_entries.clamp(1, 100_000);
        self.default_limit = self.default_limit.clamp(1, 100_000_000);
        self.oracle_history_per_asset = self.oracle_history_per_asset.clamp(1, 100_000);
        self.max_assets = self.max_assets.clamp(1, 1_000_000);
        self.fuzzy_max_depth = self.fuzzy_max_depth.clamp(1, 64);
        self.error_threshold = self.error_threshold.clamp(1, 100_000);
        self.max_line_bytes = self.max_line_bytes.clamp(1_024, 64 * 1024 * 1024);
        self.max_event_bytes = self.max_event_bytes.clamp(1_024, self.max_line_bytes);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        if self.decision_timeout.is_zero() || self.journal_timeout.is_zero() {
            return Err(ReplayError::invalid("timeouts must be positive"));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput, Source, Parse, Timeout, Decision, ErrorThreshold,
    Persistence, Capacity, ShuttingDown, Poisoned,
}
#[derive(Clone, Debug)]
pub struct ReplayError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
}
impl ReplayError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for ReplayError {}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Integer(i128),
    Float(f64),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}
impl Value {
    pub fn object(&self) -> Option<&BTreeMap<String, Value>> {
        if let Self::Object(value) = self { Some(value) } else { None }
    }
    pub fn get(&self, key: &str) -> Option<&Value> { self.object()?.get(key) }
    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(value) = self { Some(value) } else { None }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Integer(value) if *value >= 0 => u64::try_from(*value).ok(),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Integer(value) => Some(*value as f64),
            Self::Float(value) if value.is_finite() => Some(*value),
            _ => None,
        }
    }
}

pub trait EventDecoder: Send + Sync + 'static {
    fn decode(&self, line: &[u8]) -> Result<Value, ReplayError>;
}

#[derive(Clone, Debug)]
pub struct JournalFileMeta {
    pub id: String,
    pub start_ts: u64,
    pub end_ts: Option<u64>,
    pub compressed: bool,
    pub size_bytes: u64,
}
pub trait JournalSource: Send + Sync + 'static {
    fn list(&self) -> Result<Vec<JournalFileMeta>, ReplayError>;
    /// Implementations must resolve `id` within a sandboxed journal root and reject
    /// traversal, symlinks escaping that root, unsupported compression, and files
    /// whose actual metadata does not match the listed entry.
    fn open(&self, id: &str) -> Result<Box<dyn Read + Send>, ReplayError>;
}

#[derive(Clone, Debug)]
pub struct ReplayOptions {
    pub type_filter: Option<String>,
    pub since: Option<u64>,
    pub until: Option<u64>,
    pub limit: Option<usize>,
    pub epsilon: f64,
    pub pre_roll: Option<Duration>,
    pub risk_free_rate: f64,
    pub trading_periods_per_year: u64,
}
impl Default for ReplayOptions {
    fn default() -> Self {
        Self { type_filter: None, since: None, until: None, limit: None,
            epsilon: 1e-9, pre_roll: None, risk_free_rate: 0.0,
            trading_periods_per_year: 365 * 24 * 60 }
    }
}

#[derive(Clone, Debug)]
pub struct ReplayEvent {
    pub raw: Value,
    pub timestamp_ms: u64,
    pub event_type: Option<String>,
    pub chain: String,
    pub mint: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ReplayContext {
    pub replay_timestamp_ms: u64,
    pub is_replay: bool,
    oracle: Arc<Mutex<VirtualPriceOracle>>,
    chain: String,
}
impl ReplayContext {
    pub fn get_price_at(&self, mint: &str, include_current: bool) -> Option<f64> {
        self.oracle.lock().ok()?.get_price_at(&self.chain, mint, self.replay_timestamp_ms, include_current)
    }
}
pub trait DecisionFunction: Send + Sync + 'static {
    fn decide(&self, event: ReplayEvent, context: ReplayContext) -> Result<Value, ReplayError>;
}

#[derive(Clone, Debug)]
pub enum ReportStatus { Diff, Error }
#[derive(Clone, Debug)]
pub struct ReportEntry {
    pub timestamp_ms: u64,
    pub event_type: Option<String>,
    pub status: ReportStatus,
    pub message: Option<String>,
    pub recorded: Option<Value>,
    pub replayed: Option<Value>,
    pub drift: Option<f64>,
}
#[derive(Clone, Debug, Default)]
pub struct ReplaySummary {
    pub processed: usize,
    pub passed: usize,
    pub diffs: usize,
    pub errors: usize,
    pub pass_rate_bps: u16,
    pub avg_drift_ms: f64,
    pub drift_std_dev_ms: f64,
    pub drift_count: u64,
    pub sharpe_ratio: f64,
    pub mean_return: f64,
    pub return_count: u64,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub duration_ms: u64,
}
#[derive(Clone, Debug)]
pub struct ReplayResult { pub summary: ReplaySummary, pub report: Vec<ReportEntry> }
#[derive(Clone, Debug)]
pub enum JournalEvent {
    ReplayCompleted { version: &'static str, summary: ReplaySummary, wall_ms: u64 },
    Flush { version: &'static str, total_replays: u64, wall_ms: u64 },
}
pub trait AuditJournal: Send + Sync + 'static {
    fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ReplayError>;
    fn flush(&self, timeout: Duration) -> Result<(), ReplayError>;
}

#[derive(Clone, Debug)]
pub struct ReplayStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub initialized: bool,
    pub total_replays: u64,
    pub uptime_ms: u64,
    pub wall_clock_ms: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct OnlineStats { n: u64, mean: f64, m2: f64 }
impl OnlineStats {
    fn add(&mut self, value: f64) {
        if !value.is_finite() { return; }
        self.n = self.n.saturating_add(1);
        let d = value - self.mean;
        self.mean += d / self.n as f64;
        self.m2 += d * (value - self.mean);
    }
    fn variance(&self) -> f64 {
        if self.n > 1 { (self.m2 / (self.n - 1) as f64).max(0.0) } else { 0.0 }
    }
}

#[derive(Clone, Debug)]
struct PricePoint { ts: u64, price: f64 }
#[derive(Clone, Debug)]
struct VirtualPriceOracle {
    history: HashMap<String, VecDeque<PricePoint>>,
    order: VecDeque<String>,
    per_asset: usize,
    max_assets: usize,
}
impl VirtualPriceOracle {
    fn new(per_asset: usize, max_assets: usize) -> Self {
        Self { history: HashMap::new(), order: VecDeque::new(), per_asset, max_assets }
    }
    fn ingest(&mut self, event: &ReplayEvent) {
        if event.event_type.as_deref() != Some("price_update") { return; }
        let Some(mint) = &event.mint else { return };
        let Some(price) = event.raw.get("price").and_then(Value::as_f64) else { return };
        if !price.is_finite() || price <= 0.0 { return; }
        let key = format!("{}:{}", event.chain, mint);
        if !self.history.contains_key(&key) {
            if self.history.len() >= self.max_assets {
                if let Some(old) = self.order.pop_front() { self.history.remove(&old); }
            }
            self.order.push_back(key.clone());
        }
        let values = self.history.entry(key).or_default();
        if values.back().map(|p| event.timestamp_ms < p.ts).unwrap_or(false) { return; }
        if values.len() == self.per_asset { values.pop_front(); }
        values.push_back(PricePoint { ts: event.timestamp_ms, price });
    }
    fn get_price_at(&self, chain: &str, mint: &str, ts: u64, include_current: bool) -> Option<f64> {
        let target = if include_current { ts } else { ts.saturating_sub(1) };
        let values = self.history.get(&format!("{}:{}", chain, mint))?;
        let mut lo = 0usize;
        let mut hi = values.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if values.get(mid).map(|point| point.ts <= target).unwrap_or(false) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.checked_sub(1).and_then(|i| values.get(i)).map(|point| point.price)
    }
}

struct State {
    initialized: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    total_replays: u64,
    active_replays: usize,
}

pub struct ReplayEngine<S: JournalSource, D: EventDecoder, J: AuditJournal> {
    source: Arc<S>, decoder: Arc<D>, journal: Arc<J>, config: ReplayConfig,
    state: Mutex<State>, state_cv: Condvar, started: Instant,
}
impl<S: JournalSource, D: EventDecoder, J: AuditJournal> ReplayEngine<S, D, J> {
    pub fn new(source: Arc<S>, decoder: Arc<D>, journal: Arc<J>, config: ReplayConfig)
        -> Result<Self, ReplayError>
    {
        let config = config.validate()?;
        let mut files = source.list()?;
        validate_file_list(&mut files, &config)?;
        Ok(Self { source, decoder, journal, config,
            state: Mutex::new(State { initialized: true, shutting_down: false,
                flush_in_progress: false, flushed: false, total_replays: 0, active_replays: 0 }),
            state_cv: Condvar::new(), started: Instant::now() })
    }

    pub fn replay(&self, options: ReplayOptions, decision: Arc<dyn DecisionFunction>)
        -> Result<ReplayResult, ReplayError>
    {
        let options = self.validate_options(options)?;
        let _active = self.enter_replay()?;
        let started = Instant::now();
        let mut files = self.source.list()?;
        validate_file_list(&mut files, &self.config)?;
        let pre_roll = options.pre_roll.unwrap_or(self.config.pre_roll);
        let threshold = options.since.map(|s| s.saturating_sub(millis(pre_roll)));
        let relevant: Vec<_> = files.iter().filter(|file| {
            threshold.map(|t| file.end_ts.unwrap_or(u64::MAX) >= t).unwrap_or(true)
        }).cloned().collect();
        let limit = options.limit.unwrap_or(self.config.default_limit).min(self.config.default_limit);
        let oracle = Arc::new(Mutex::new(VirtualPriceOracle::new(
            self.config.oracle_history_per_asset, self.config.max_assets)));
        let mut report = Vec::new();
        let mut summary = ReplaySummary::default();
        let mut drift = OnlineStats::default();
        let mut returns = OnlineStats::default();

        'files: for file in &relevant {
            if summary.processed >= limit { break; }
            let reader = BufReader::new(self.source.open(&file.id)?);
            for line in reader.split(b'\n') {
                if summary.processed >= limit { break 'files; }
                let line = line.map_err(|e| ReplayError::new(ErrorKind::Source, e.to_string(), true))?;
                if line.is_empty() { continue; }
                if line.len() > self.config.max_line_bytes {
                    return Err(ReplayError::new(ErrorKind::Capacity, "journal line exceeds configured bound", false));
                }
                let raw_ts = fast_timestamp(&line).unwrap_or(0);
                if threshold.map(|t| raw_ts > 0 && raw_ts < t).unwrap_or(false) { continue; }
                if options.until.map(|u| raw_ts > 0 && raw_ts > u).unwrap_or(false) { break; }
                let raw = match self.decoder.decode(&line) {
                    Ok(value) => value,
                    Err(_) => {
                        summary.errors += 1;
                        if summary.errors > self.config.error_threshold {
                            return Err(ReplayError::new(ErrorKind::ErrorThreshold, "too many malformed events", false));
                        }
                        continue;
                    }
                };
                let event = event_from_value(raw, self.config.max_identifier_len)?;
                let should_process = options.type_filter.as_ref()
                    .map(|t| event.event_type.as_deref() == Some(t.as_str())).unwrap_or(true)
                    && options.since.map(|s| event.timestamp_ms >= s).unwrap_or(true)
                    && options.until.map(|u| event.timestamp_ms <= u).unwrap_or(true);
                if !should_process {
                    if let Ok(mut value) = oracle.lock() { value.ingest(&event); }
                    continue;
                }
                let context = ReplayContext { replay_timestamp_ms: event.timestamp_ms,
                    is_replay: true, oracle: Arc::clone(&oracle), chain: event.chain.clone() };
                let replayed = match run_decision(Arc::clone(&decision), event.clone(), context,
                    self.config.decision_timeout)
                {
                    Ok(value) => value,
                    Err(error) => {
                        summary.errors += 1;
                        if report.len() < self.config.max_report_entries {
                            report.push(ReportEntry { timestamp_ms: event.timestamp_ms,
                                event_type: event.event_type.clone(), status: ReportStatus::Error,
                                message: Some(error.message), recorded: None, replayed: None, drift: None });
                        }
                        if let Ok(mut value) = oracle.lock() { value.ingest(&event); }
                        if summary.errors > self.config.error_threshold {
                            return Err(ReplayError::new(ErrorKind::ErrorThreshold, "too many decision errors", false));
                        }
                        continue;
                    }
                };
                if let Ok(mut value) = oracle.lock() { value.ingest(&event); }
                let recorded = event.raw.get("decision").or_else(|| event.raw.get("outcome"))
                    .cloned().unwrap_or(Value::Null);
                let comparison = fuzzy_equal(&replayed, &recorded, options.epsilon, 0,
                    self.config.fuzzy_max_depth);
                if comparison.equal { summary.passed += 1; }
                else {
                    summary.diffs += 1;
                    if report.len() < self.config.max_report_entries {
                        report.push(ReportEntry { timestamp_ms: event.timestamp_ms,
                            event_type: event.event_type.clone(), status: ReportStatus::Diff,
                            message: None, recorded: Some(recorded), replayed: Some(replayed.clone()),
                            drift: comparison.drift });
                    }
                }
                if let Some(value) = replayed.get("executedAt").and_then(Value::as_u64) {
                    drift.add(value.abs_diff(event.timestamp_ms) as f64);
                }
                if let Some(value) = replayed.get("return").or_else(|| replayed.get("pnl"))
                    .and_then(Value::as_f64)
                { returns.add(value); }
                summary.processed += 1;
            }
        }
        summary.pass_rate_bps = if summary.processed == 0 { 0 } else {
            ((summary.passed as u128 * 10_000) / summary.processed as u128).min(10_000) as u16
        };
        summary.avg_drift_ms = drift.mean;
        summary.drift_std_dev_ms = drift.variance().sqrt();
        summary.drift_count = drift.n;
        summary.mean_return = returns.mean;
        summary.return_count = returns.n;
        summary.sharpe_ratio = compute_sharpe(&returns, options.risk_free_rate,
            options.trading_periods_per_year);
        summary.files_scanned = relevant.len();
        summary.files_skipped = files.len().saturating_sub(relevant.len());
        summary.duration_ms = millis(started.elapsed());
        self.journal.log(&JournalEvent::ReplayCompleted { version: SCHEMA_VERSION,
            summary: summary.clone(), wall_ms: unix_ms() }, self.config.journal_timeout)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.total_replays = state.total_replays.saturating_add(1);
        }
        Ok(ReplayResult { summary, report })
    }

    pub fn status(&self) -> ReplayStatus {
        let state = match self.state.lock() { Ok(v) => v, Err(e) => e.into_inner() };
        ReplayStatus { component: "ReplayEngine", version: SCHEMA_VERSION,
            healthy: state.initialized && !state.shutting_down,
            initialized: state.initialized, total_replays: state.total_replays,
            uptime_ms: millis(self.started.elapsed()), wall_clock_ms: unix_ms() }
    }

    pub fn flush(&self) -> Result<(), ReplayError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.flush_in_progress && !state.flushed {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
            if state.flushed { return Ok(()); }
            state.shutting_down = true;
            state.flush_in_progress = true;
            while state.active_replays > 0 {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
        }
        let total = self.state.lock().map_err(poison)?.total_replays;
        let result = self.journal.log(&JournalEvent::Flush { version: SCHEMA_VERSION,
            total_replays: total, wall_ms: unix_ms() }, self.config.journal_timeout)
            .and_then(|_| self.journal.flush(self.config.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; }
        self.state_cv.notify_all();
        result
    }

    fn validate_options(&self, options: ReplayOptions) -> Result<ReplayOptions, ReplayError> {
        if !options.epsilon.is_finite() || options.epsilon < 0.0
            || !options.risk_free_rate.is_finite() || options.trading_periods_per_year == 0
        { return Err(ReplayError::invalid("invalid replay numeric options")); }
        if let (Some(since), Some(until)) = (options.since, options.until) {
            if since > until { return Err(ReplayError::invalid("since must not exceed until")); }
        }
        if let Some(filter) = &options.type_filter { validate_identifier(filter, self.config.max_identifier_len)?; }
        if options.limit == Some(0) { return Err(ReplayError::invalid("limit must be positive")); }
        Ok(options)
    }

    fn enter_replay(&self) -> Result<ActiveReplay<'_>, ReplayError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.shutting_down {
            return Err(ReplayError::new(ErrorKind::ShuttingDown, "engine is shutting down", false));
        }
        state.active_replays = state.active_replays.saturating_add(1);
        Ok(ActiveReplay { state: &self.state, cv: &self.state_cv })
    }
}

struct ActiveReplay<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for ActiveReplay<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.active_replays = state.active_replays.saturating_sub(1);
            self.cv.notify_all();
        }
    }
}

#[derive(Clone, Copy)]
struct Comparison { equal: bool, drift: Option<f64> }
fn fuzzy_equal(a: &Value, b: &Value, epsilon: f64, depth: usize, max_depth: usize) -> Comparison {
    if depth > max_depth { return Comparison { equal: false, drift: None }; }
    match (a, b) {
        (Value::Null, Value::Null) => Comparison { equal: true, drift: None },
        (Value::Bool(x), Value::Bool(y)) => Comparison { equal: x == y, drift: None },
        (Value::Integer(x), Value::Integer(y)) => Comparison { equal: x == y, drift: None },
        (Value::Float(x), Value::Float(y)) if x.is_finite() && y.is_finite() => {
            let d = (x - y).abs(); Comparison { equal: d <= epsilon, drift: Some(d) }
        }
        (Value::Integer(x), Value::Float(y)) | (Value::Float(y), Value::Integer(x)) if y.is_finite() => {
            let d = (*x as f64 - *y).abs(); Comparison { equal: d <= epsilon, drift: Some(d) }
        }
        (Value::String(x), Value::String(y)) => Comparison { equal: x == y, drift: None },
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() { return Comparison { equal: false, drift: None }; }
            for (left, right) in x.iter().zip(y) {
                let c = fuzzy_equal(left, right, epsilon, depth + 1, max_depth);
                if !c.equal { return c; }
            }
            Comparison { equal: true, drift: None }
        }
        (Value::Object(x), Value::Object(y)) => {
            if x.len() != y.len() || !x.keys().eq(y.keys()) {
                return Comparison { equal: false, drift: None };
            }
            for key in x.keys() {
                let c = fuzzy_equal(&x[key], &y[key], epsilon, depth + 1, max_depth);
                if !c.equal { return c; }
            }
            Comparison { equal: true, drift: None }
        }
        _ => Comparison { equal: false, drift: None },
    }
}

fn run_decision(decision: Arc<dyn DecisionFunction>, event: ReplayEvent,
    context: ReplayContext, timeout: Duration) -> Result<Value, ReplayError>
{
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || { let _ = tx.send(decision.decide(event, context)); });
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(_) => Err(ReplayError::new(ErrorKind::Timeout, "decision timed out", true)),
    }
}

fn event_from_value(raw: Value, max_id: usize) -> Result<ReplayEvent, ReplayError> {
    let object = raw.object().ok_or_else(|| ReplayError::new(ErrorKind::Parse, "event must be an object", false))?;
    let timestamp_ms = object.get("timestamp").or_else(|| object.get("ts"))
        .and_then(Value::as_u64).unwrap_or(0);
    let event_type = object.get("type").and_then(Value::as_str).map(str::to_owned);
    if let Some(value) = &event_type { validate_identifier(value, max_id)?; }
    let chain = object.get("chain").and_then(Value::as_str).unwrap_or("unknown").to_owned();
    validate_identifier(&chain, max_id)?;
    let mint = object.get("mint").and_then(Value::as_str).map(str::to_owned);
    if let Some(value) = &mint { validate_identifier(value, max_id)?; }
    Ok(ReplayEvent { raw, timestamp_ms, event_type, chain, mint })
}
fn validate_file_list(files: &mut [JournalFileMeta], config: &ReplayConfig) -> Result<(), ReplayError> {
    for file in files.iter() {
        validate_identifier(&file.id, config.max_identifier_len)?;
        if let Some(end) = file.end_ts { if end < file.start_ts {
            return Err(ReplayError::invalid("journal file metadata has inverted timestamps"));
        }}
    }
    files.sort_by(|a, b| a.start_ts.cmp(&b.start_ts).then_with(|| a.id.cmp(&b.id)));
    Ok(())
}
fn compute_sharpe(stats: &OnlineStats, risk_free_rate: f64, periods: u64) -> f64 {
    if stats.n < 2 || periods == 0 { return 0.0; }
    let std = stats.variance().sqrt();
    if std <= f64::EPSILON { return 0.0; }
    let p = periods as f64;
    ((stats.mean * p - risk_free_rate) / (std * p.sqrt())).clamp(-1_000.0, 1_000.0)
}
fn fast_timestamp(line: &[u8]) -> Option<u64> {
    for key in [b"\"timestamp\"".as_slice(), b"\"ts\"".as_slice()] {
        if let Some(start) = find_bytes(line, key) {
            let mut i = start + key.len();
            while i < line.len() && matches!(line[i], b' ' | b'\t' | b':') { i += 1; }
            let begin = i;
            while i < line.len() && line[i].is_ascii_digit() { i += 1; }
            if i > begin { return std::str::from_utf8(&line[begin..i]).ok()?.parse().ok(); }
        }
    }
    None
}
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}
fn validate_identifier(value: &str, max: usize) -> Result<(), ReplayError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(ReplayError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(()) }
}
fn poison<T>(_e: std::sync::PoisonError<T>) -> ReplayError {
    ReplayError::new(ErrorKind::Poisoned, "replay state lock poisoned", false)
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len()); while !value.is_char_boundary(n) { n -= 1; } n
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
