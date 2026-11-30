//! Hardened Rust rewrite of `domain/pattern-inference.js`.
//!
//! Intended behavior
//! -----------------
//! Computes an immediate coherence score in `[0.0, 1.0]` by comparing current
//! signals with bounded historical trade outcomes. Similarity is combined with
//! local risk-adjusted performance and recency weighting. Sparse same-regime
//! history is treated as novel and penalized. If an LLM adapter is installed,
//! a supervised background thread may produce a deeper result without blocking
//! the fast path. Missing or failing dependencies degrade safely.
//!
//! Runtime characteristics
//! -----------------------
//! For `n <= config.max_history` records and `k = config.top_k`:
//! - history loading/validation: O(n)
//! - naive local Sharpe weighting: O(n^2)
//! - top-k selection and ordering: O(n log k)
//! - memory: O(n + k)
//! - deep inference: adapter-dependent, asynchronous, and non-blocking
//! The original JavaScript implementation was also effectively O(n^2), because
//! it filtered the complete history once for every analogue before sorting.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: &str = "2.2-rust";
const MILLIS_PER_DAY: u64 = 86_400_000;

#[derive(Clone, Debug, Default)]
pub struct Signals {
    pub signal_type: Option<String>,
    pub vol_surge: f64,
    pub buy_ratio_5m: f64,
    pub momentum_score: f64,
    pub mev_pressure: f64,
    pub confidence: f64,
}

#[derive(Clone, Debug, Default)]
pub struct TradeOutcome {
    pub timestamp_ms: u64,
    pub outcome_type: Option<String>,
    pub regime: Option<String>,
    pub trend: Option<String>,
    pub pnl_native: Option<f64>,
    pub pnl_usd: Option<f64>,
    pub ema_mean: Option<f64>,
    pub signals: Signals,
}

#[derive(Clone, Debug)]
pub struct ScoredAnalog {
    pub key: String,
    pub signal: Option<String>,
    pub trend: String,
    pub expectancy: f64,
    pub ema_mean: f64,
    pub score: f64,
}

#[derive(Clone, Debug)]
pub struct DeepResult {
    pub coherence: f64,
    /// Keep diagnostic text bounded and never log it automatically.
    pub reasoning: Option<String>,
}

#[derive(Clone, Debug)]
pub struct InferenceRequest {
    pub signal_type: String,
    pub regime: String,
    pub confidence: f64,
}

#[derive(Clone, Debug)]
pub struct JournalEntry {
    pub entry_type: String,
    pub version: String,
    pub timestamp_ms: u64,
    pub monotonic_ms: u64,
    pub stats: PatternStats,
}

#[derive(Debug, Clone)]
pub struct PatternError(pub String);

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
}
impl Error for PatternError {}

pub trait Journal: Send + Sync + 'static {
    fn recent_trade_outcomes(&self, limit: usize) -> Result<Vec<TradeOutcome>, PatternError>;
    fn log(&self, entry: JournalEntry) -> Result<(), PatternError>;
}

pub trait LlmAdapter: Send + Sync + 'static {
    fn infer_pattern(
        &self,
        request: InferenceRequest,
        analogs: Vec<ScoredAnalog>,
        fast_coherence: f64,
    ) -> Result<DeepResult, PatternError>;
}

#[derive(Clone, Debug)]
pub struct PatternConfig {
    pub max_history: usize,
    pub top_k: usize,
    pub fuzzy_epsilon: f64,
    pub min_sharpe_days: u64,
    pub novel_regime_penalty: f64,
    pub journal_timeout: Duration,
    pub max_future_skew: Duration,
    pub max_abs_pnl: f64,
    pub max_reasoning_bytes: usize,
    pub latency_capacity: usize,
}

impl Default for PatternConfig {
    fn default() -> Self {
        Self {
            max_history: 10_000,
            top_k: 20,
            fuzzy_epsilon: 1e-9,
            min_sharpe_days: 30,
            novel_regime_penalty: 0.65,
            journal_timeout: Duration::from_secs(2),
            max_future_skew: Duration::from_secs(300),
            max_abs_pnl: 1_000_000_000.0,
            max_reasoning_bytes: 2_048,
            latency_capacity: 128,
        }
    }
}

impl PatternConfig {
    fn normalized(mut self) -> Self {
        self.max_history = self.max_history.clamp(1, 100_000);
        self.top_k = self.top_k.clamp(1, self.max_history);
        if !self.fuzzy_epsilon.is_finite() || self.fuzzy_epsilon <= 0.0 { self.fuzzy_epsilon = 1e-9; }
        if !self.novel_regime_penalty.is_finite() { self.novel_regime_penalty = 0.65; }
        self.novel_regime_penalty = self.novel_regime_penalty.clamp(0.0, 1.0);
        if !self.max_abs_pnl.is_finite() || self.max_abs_pnl <= 0.0 { self.max_abs_pnl = 1_000_000_000.0; }
        self.max_reasoning_bytes = self.max_reasoning_bytes.clamp(64, 16_384);
        self.latency_capacity = self.latency_capacity.clamp(1, 4_096);
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct PatternStats {
    pub total_matches: u64,
    pub novel_regimes: u64,
    pub deep_inferences: u64,
    pub deep_failures: u64,
    pub journal_failures: u64,
    pub invalid_history_records: u64,
    pub avg_coherence: f64,
    pub coherence_observations: u64,
    pub match_latency_p95_ms: u64,
    pub uptime_ms: u64,
}

#[derive(Clone, Debug)]
pub struct PatternStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub healthy: bool,
    pub shutting_down: bool,
    pub timestamp_ms: u64,
    pub monotonic_ms: u64,
    pub stats: PatternStats,
}

pub struct CoherenceResult {
    pub fast: f64,
    /// Joins the optional deep task. `None` means no adapter was available.
    pub deep: Option<thread::JoinHandle<Result<DeepResult, PatternError>>>,
}

#[derive(Copy, Clone, Debug, PartialEq)]
struct Score(f64);
impl Eq for Score {}
impl Ord for Score {
    fn cmp(&self, other: &Self) -> Ordering { self.0.total_cmp(&other.0) }
}
impl PartialOrd for Score {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

#[derive(Clone)]
struct RankedAnalog {
    score: Score,
    value: ScoredAnalog,
}
impl PartialEq for RankedAnalog { fn eq(&self, other: &Self) -> bool { self.score == other.score } }
impl Eq for RankedAnalog {}
impl Ord for RankedAnalog { fn cmp(&self, other: &Self) -> Ordering { self.score.cmp(&other.score) } }
impl PartialOrd for RankedAnalog {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

struct State {
    stats: PatternStats,
    latencies_ms: VecDeque<u64>,
    shutting_down: bool,
    flushed: bool,
}

pub struct PatternInference<J: Journal> {
    journal: Arc<J>,
    llm: Arc<RwLock<Option<Arc<dyn LlmAdapter>>>>,
    config: PatternConfig,
    state: Arc<Mutex<State>>,
    started_at: Instant,
}

impl<J: Journal> PatternInference<J> {
    pub fn new(journal: Arc<J>, config: PatternConfig) -> Self {
        let config = config.normalized();
        Self {
            journal,
            llm: Arc::new(RwLock::new(None)),
            state: Arc::new(Mutex::new(State {
                stats: PatternStats::default(),
                latencies_ms: VecDeque::with_capacity(config.latency_capacity),
                shutting_down: false,
                flushed: false,
            })),
            config,
            started_at: Instant::now(),
        }
    }

    pub fn inject_llm_adapter(&self, adapter: Arc<dyn LlmAdapter>) -> Result<(), PatternError> {
        let mut slot = self.llm.write().map_err(|_| PatternError("LLM lock poisoned".into()))?;
        *slot = Some(adapter);
        Ok(())
    }

    pub fn clear_llm_adapter(&self) -> Result<(), PatternError> {
        let mut slot = self.llm.write().map_err(|_| PatternError("LLM lock poisoned".into()))?;
        *slot = None;
        Ok(())
    }

    pub fn get_coherence(&self, signals: &Signals, regime: &str) -> CoherenceResult {
        let start = Instant::now();
        if self.is_shutting_down() {
            return CoherenceResult { fast: 0.0, deep: None };
        }
        self.with_state(|s| s.stats.total_matches = s.stats.total_matches.saturating_add(1));

        let now = unix_ms();
        let raw_history = match self.journal.recent_trade_outcomes(self.config.max_history) {
            Ok(mut items) => { items.truncate(self.config.max_history); items }
            Err(_) => {
                self.with_state(|s| s.stats.journal_failures = s.stats.journal_failures.saturating_add(1));
                Vec::new()
            }
        };
        let mut invalid = 0_u64;
        let history: Vec<_> = raw_history.into_iter().filter(|x| {
            let valid = self.valid_outcome(x, now);
            if !valid { invalid = invalid.saturating_add(1); }
            valid
        }).collect();
        self.with_state(|s| s.stats.invalid_history_records = s.stats.invalid_history_records.saturating_add(invalid));

        let same_regime = history.iter().filter(|x| x.regime.as_deref() == Some(regime)).count();
        let novel = same_regime < 3;
        if novel { self.with_state(|s| s.stats.novel_regimes = s.stats.novel_regimes.saturating_add(1)); }

        let mut heap: BinaryHeap<Reverse<RankedAnalog>> = BinaryHeap::with_capacity(self.config.top_k + 1);
        for analog in &history {
            let similarity = fuzzy_signals(signals, &analog.signals, self.config.fuzzy_epsilon);
            let sharpe = self.sharpe_weight(analog, &history);
            let recency = recency_weight(analog.timestamp_ms, now);
            let score = clamp01(similarity * (0.5 + 0.3 * sharpe + 0.2 * recency));
            let value = ScoredAnalog {
                key: format!("{}_{}", analog.outcome_type.as_deref().unwrap_or("trade"), analog.regime.as_deref().unwrap_or("N")),
                signal: analog.outcome_type.clone(),
                trend: analog.trend.clone().unwrap_or_else(|| "flat".into()),
                expectancy: bounded_number(analog.pnl_native.or(analog.pnl_usd).unwrap_or(0.0), self.config.max_abs_pnl),
                ema_mean: finite_or(analog.ema_mean.unwrap_or(0.0), 0.0),
                score,
            };
            heap.push(Reverse(RankedAnalog { score: Score(score), value }));
            if heap.len() > self.config.top_k { heap.pop(); }
        }
        let mut analogs: Vec<_> = heap.into_iter().map(|x| x.0.value).collect();
        analogs.sort_by(|a, b| b.score.total_cmp(&a.score));
        let avg = if analogs.is_empty() { 0.0 } else { analogs.iter().map(|x| x.score).sum::<f64>() / analogs.len() as f64 };
        let fast = clamp01(if novel { avg * self.config.novel_regime_penalty } else { avg });
        self.record_fast_result(fast, start.elapsed());

        let adapter = self.llm.read().ok().and_then(|x| x.clone());
        let deep = adapter.map(|adapter| {
            let state = Arc::clone(&self.state);
            let max_reasoning = self.config.max_reasoning_bytes;
            let request = InferenceRequest {
                signal_type: signals.signal_type.clone().unwrap_or_else(|| "trade".into()),
                regime: regime.chars().take(128).collect(),
                confidence: clamp01(finite_or(signals.confidence, 0.5)),
            };
            thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| adapter.infer_pattern(request, analogs, fast)));
                match result {
                    Ok(Ok(mut deep)) if deep.coherence.is_finite() => {
                        deep.coherence = clamp01(deep.coherence);
                        deep.reasoning = deep.reasoning.map(|x| truncate_utf8(&x, max_reasoning));
                        update_deep_stats(&state, deep.coherence, true);
                        Ok(deep)
                    }
                    Ok(Ok(_)) => {
                        update_deep_stats(&state, 0.0, false);
                        Err(PatternError("LLM returned non-finite coherence".into()))
                    }
                    Ok(Err(err)) => { update_deep_stats(&state, 0.0, false); Err(err) }
                    Err(_) => {
                        update_deep_stats(&state, 0.0, false);
                        Err(PatternError("LLM adapter panicked".into()))
                    }
                }
            })
        });
        CoherenceResult { fast, deep }
    }

    pub fn get_stats(&self) -> PatternStats {
        let mut result = self.state.lock().map(|s| {
            let mut stats = s.stats.clone();
            stats.match_latency_p95_ms = percentile(&s.latencies_ms, 0.95);
            stats
        }).unwrap_or_default();
        result.uptime_ms = duration_ms(self.started_at.elapsed());
        result
    }

    pub fn get_skye_status(&self) -> PatternStatus {
        let shutting_down = self.is_shutting_down();
        PatternStatus {
            component: "PatternInference",
            version: SCHEMA_VERSION,
            healthy: !shutting_down,
            shutting_down,
            timestamp_ms: unix_ms(),
            monotonic_ms: duration_ms(self.started_at.elapsed()),
            stats: self.get_stats(),
        }
    }

    /// Idempotent terminal flush. The journal write is bounded by a detached
    /// worker and `recv_timeout`; a timed-out storage implementation cannot
    /// block the caller indefinitely.
    pub fn flush(&self) {
        let should_flush = self.state.lock().map(|mut s| {
            s.shutting_down = true;
            if s.flushed { false } else { s.flushed = true; true }
        }).unwrap_or(false);
        if !should_flush { return; }

        let journal = Arc::clone(&self.journal);
        let entry = JournalEntry {
            entry_type: "pattern_inference_flush".into(),
            version: SCHEMA_VERSION.into(),
            timestamp_ms: unix_ms(),
            monotonic_ms: duration_ms(self.started_at.elapsed()),
            stats: self.get_stats(),
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        thread::spawn(move || { let _ = tx.send(journal.log(entry)); });
        if !matches!(rx.recv_timeout(self.config.journal_timeout), Ok(Ok(()))) {
            self.with_state(|s| s.stats.journal_failures = s.stats.journal_failures.saturating_add(1));
        }
    }

    fn valid_outcome(&self, item: &TradeOutcome, now: u64) -> bool {
        let future_limit = now.saturating_add(duration_ms(self.config.max_future_skew));
        item.timestamp_ms > 0
            && item.timestamp_ms <= future_limit
            && [item.signals.vol_surge, item.signals.buy_ratio_5m, item.signals.momentum_score,
                item.signals.mev_pressure, item.signals.confidence].iter().all(|x| x.is_finite())
            && item.pnl_native.or(item.pnl_usd).map(|x| x.is_finite() && x.abs() <= self.config.max_abs_pnl).unwrap_or(true)
    }

    fn sharpe_weight(&self, analog: &TradeOutcome, history: &[TradeOutcome]) -> f64 {
        let half_window = self.config.min_sharpe_days.saturating_mul(MILLIS_PER_DAY) / 2;
        let mut n = 0_u64;
        let mut mean = 0.0;
        let mut m2 = 0.0;
        for item in history {
            if item.timestamp_ms.abs_diff(analog.timestamp_ms) > half_window { continue; }
            let r = bounded_number(item.pnl_native.or(item.pnl_usd).unwrap_or(0.0), self.config.max_abs_pnl);
            n += 1;
            let delta = r - mean;
            mean += delta / n as f64;
            m2 += delta * (r - mean);
        }
        if n < 5 { return 0.0; }
        let std = (m2 / (n - 1) as f64).max(0.0).sqrt().max(0.0001);
        clamp01((mean / std + 3.0) / 6.0)
    }

    fn record_fast_result(&self, coherence: f64, elapsed: Duration) {
        let capacity = self.config.latency_capacity;
        self.with_state(|s| {
            if s.latencies_ms.len() == capacity { s.latencies_ms.pop_front(); }
            s.latencies_ms.push_back(duration_ms(elapsed));
            update_mean(&mut s.stats, coherence);
        });
    }

    fn with_state(&self, f: impl FnOnce(&mut State)) { if let Ok(mut state) = self.state.lock() { f(&mut state); } }
    fn is_shutting_down(&self) -> bool { self.state.lock().map(|s| s.shutting_down).unwrap_or(true) }
}

pub fn compute_pattern_coherence<J: Journal>(engine: &PatternInference<J>, signal: &Signals, regime: Option<&str>) -> f64 {
    engine.get_coherence(signal, regime.unwrap_or("NEUTRAL")).fast
}

pub fn compute_regime_alignment(regime: &str) -> f64 {
    match regime { "BULL" | "BEAR" => 0.9, "HOT" => 0.7, "NEUTRAL" => 0.5, "COLD" => 0.3, _ => 0.5 }
}

fn fuzzy_signals(a: &Signals, b: &Signals, epsilon: f64) -> f64 {
    let pairs = [
        (a.vol_surge, b.vol_surge), (a.buy_ratio_5m, b.buy_ratio_5m),
        (a.momentum_score, b.momentum_score), (a.mev_pressure, b.mev_pressure),
        (a.confidence, b.confidence),
    ];
    pairs.iter().map(|&(x, y)| fuzzy_number(x, y, epsilon)).sum::<f64>() / pairs.len() as f64
}
fn fuzzy_number(a: f64, b: f64, epsilon: f64) -> f64 {
    if !a.is_finite() || !b.is_finite() { return 0.0; }
    clamp01(1.0 - (a - b).abs() / a.abs().max(b.abs()).max(epsilon))
}
fn recency_weight(timestamp_ms: u64, now_ms: u64) -> f64 {
    if timestamp_ms > now_ms { return 0.0; }
    (-(now_ms - timestamp_ms) as f64 / MILLIS_PER_DAY as f64 / 30.0).exp().clamp(0.0, 1.0)
}
fn finite_or(value: f64, fallback: f64) -> f64 { if value.is_finite() { value } else { fallback } }
fn bounded_number(value: f64, limit: f64) -> f64 { finite_or(value, 0.0).clamp(-limit, limit) }
fn clamp01(value: f64) -> f64 { finite_or(value, 0.0).clamp(0.0, 1.0) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(duration_ms).unwrap_or(0) }
fn duration_ms(d: Duration) -> u64 { u64::try_from(d.as_millis()).unwrap_or(u64::MAX) }
fn update_mean(stats: &mut PatternStats, value: f64) {
    stats.coherence_observations = stats.coherence_observations.saturating_add(1);
    let n = stats.coherence_observations as f64;
    stats.avg_coherence += (value - stats.avg_coherence) / n;
}
fn update_deep_stats(state: &Mutex<State>, coherence: f64, success: bool) {
    if let Ok(mut s) = state.lock() {
        if success { s.stats.deep_inferences = s.stats.deep_inferences.saturating_add(1); update_mean(&mut s.stats, coherence); }
        else { s.stats.deep_failures = s.stats.deep_failures.saturating_add(1); }
    }
}
fn percentile(values: &VecDeque<u64>, quantile: f64) -> u64 {
    if values.is_empty() { return 0; }
    let mut sorted: Vec<_> = values.iter().copied().collect();
    sorted.sort_unstable();
    let index = (((sorted.len() - 1) as f64 * quantile.clamp(0.0, 1.0)).ceil() as usize).min(sorted.len() - 1);
    sorted[index]
}
fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes { return value.to_owned(); }
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) { end -= 1; }
    value[..end].to_owned()
}
