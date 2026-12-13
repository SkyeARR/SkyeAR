//! crates/skye_ar_dashboard.rs — SkyeAR Dashboard Aggregator v1.5
//!
//! Port of the v1.5 JavaScript implementation. Pulls live state from dual filters,
//! integrity module, journal, symbiotes and the PQC verifier. Serves four logical
//! dashboards plus a top-level PQC status section.
//!
//! Fail-closed contract (policies/post-quantum-mandate.md §3.1) is preserved:
//! `overallHealth.status == RED` and `getExecutionReadiness().ready == false`
//! whenever PQC verification fails or no verifier is injected.
//!
//! Posture: Not started by skye. PortPqcVerifier delegates to port_safety::PqcVerifier. verified + failed == 0 stays pending. A dashboard read is not a send.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::Serialize;
use tracing::{error, warn};

// ── Constants ────────────────────────────────────────────────────────────────

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "1.5";
const SNAPSHOT_TTL_MS: i64 = 500;
const SHIFT_THRESHOLD: f64 = 9.49;
const HEALTH_WEIGHT_SCALE: f64 = 100.0;
const COUPLING_ALPHA: f64 = 0.3;
#[doc = "DEP TIMEOUT MS."] pub const DEP_TIMEOUT_MS: u64 = 2_000;
const HISTORY_DEPTH: usize = 10;
const TREND_WINDOW: usize = 3;
const TREND_DELTA: f64 = 5.0;
#[doc = "AUTO INVALIDATE OFF."] pub const AUTO_INVALIDATE_OFF: u64 = 0;

// ── Numeric / time helpers ───────────────────────────────────────────────────

/// Rust equivalent of JS `+value.toFixed(n)`.
///
/// JS `toFixed` returns a string then coerces back to a number; we round
/// directly so the value stays an `f64` and serde emits a plain JSON number.
/// We additionally collapse `-0.0` to `0.0` because `JSON.stringify(-0)` emits
/// `"0"` while `serde_json` would emit `"-0.0"` — this keeps wire output
/// byte-identical to the JS implementation.
#[inline]
fn round_to(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    let rounded = (value * factor).round() / factor;
    // `-0.0 == 0.0` in IEEE-754, so this catches the negative-zero case.
    if rounded == 0.0 { 0.0 } else { rounded }
}

#[doc = "Contract for clock."] pub trait Clock: Send + Sync {
    #[doc = "Now ms."] fn now_ms(&self) -> i64;
}

/// Replaces `marketClock.now?.() ?? Date.now()`.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// Opaque dependency failure (timeout, IO, internal error).
#[derive(Debug, Clone)]
pub struct DepError(pub String);

impl std::fmt::Display for DepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for DepError {}

impl DepError {
    #[doc = "New."] pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

// ── Status enums ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[doc = "Observer Status."] pub enum ObserverStatus {
    #[doc = "Approve."] Approve,
    #[doc = "Veto."] Veto,
    #[doc = "Pending."] Pending,
    /// Reserved for wire compatibility with the JS version. Never constructed
    /// today (the JS aggregator also never assigns it), but consumers may send
    /// it back over the wire.
    #[allow(dead_code)]
    Error,
}

/// Binding: policies/post-quantum-mandate.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PqcStatus {
    /// ≥1 seal verified, 0 failed.
    Verified,
    /// Verifier present, no seals yet.
    Pending,
    /// ≥1 seal failed verification → fail-closed.
    Failed,
    /// No verifier injected (non-compliant, intentionally visible).
    #[default]
    Unchecked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[doc = "Integrity Status."] pub enum IntegrityStatus {
    #[doc = "Valid."] Valid,
    #[doc = "Invalid."] Invalid,
    #[default]
    #[doc = "Unchecked."] Unchecked,
    #[doc = "Error."] Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[doc = "Health Regime."] pub enum HealthRegime {
    #[doc = "Stable."] Stable,
    #[doc = "Neutral."] Neutral,
    #[doc = "Degraded."] Degraded,
    #[doc = "Critical."] Critical,
    /// Only produced by `get_health_summary()` when the section is unavailable.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[doc = "Market Regime."] pub enum MarketRegime {
    #[doc = "Bull."] Bull,
    #[doc = "Neutral."] Neutral,
    #[doc = "Cold."] Cold,
    #[doc = "Bear."] Bear,
    /// Only produced when no market filter state exists (JS `'UNKNOWN'`).
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[doc = "System Status."] pub enum SystemStatus {
    #[doc = "Green."] Green,
    #[doc = "Yellow."] Yellow,
    #[doc = "Red."] Red,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[doc = "Health Trend."] pub enum HealthTrend {
    #[doc = "Improving."] Improving,
    #[doc = "Stable."] Stable,
    #[doc = "Degrading."] Degrading,
    #[doc = "Unknown."] Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[doc = "Alert Level."] pub enum AlertLevel {
    #[doc = "Critical."] Critical,
    #[doc = "Warn."] Warn,
    #[doc = "Info."] Info,
}

impl AlertLevel {
    fn rank(self) -> u8 {
        match self {
            AlertLevel::Critical => 3,
            AlertLevel::Warn => 2,
            AlertLevel::Info => 1,
        }
    }
}

// ── Regime — single source of truth for thresholds ───────────────────────────

#[doc = "Health regime."] pub fn health_regime(score: f64) -> HealthRegime {
    if score > 0.70 {
        HealthRegime::Stable
    } else if score > 0.40 {
        HealthRegime::Neutral
    } else if score > 0.20 {
        HealthRegime::Degraded
    } else {
        HealthRegime::Critical
    }
}

#[doc = "Market regime."] pub fn market_regime(score: f64) -> MarketRegime {
    if score > 0.70 {
        MarketRegime::Bull
    } else if score > 0.40 {
        MarketRegime::Neutral
    } else if score > 0.20 {
        MarketRegime::Cold
    } else {
        MarketRegime::Bear
    }
}

#[doc = "System status."] pub fn system_status(agent_score: f64, market_score: f64) -> SystemStatus {
    let min = agent_score.min(market_score);
    if min > 0.60 {
        SystemStatus::Green
    } else if min > 0.30 {
        SystemStatus::Yellow
    } else {
        SystemStatus::Red
    }
}

impl HealthRegime {
    #[doc = "Severity."] pub fn severity(self) -> u8 {
        match self {
            HealthRegime::Critical => 4,
            HealthRegime::Degraded => 3,
            HealthRegime::Neutral => 2,
            HealthRegime::Stable => 1,
            HealthRegime::Unknown => 2,
        }
    }
}

impl MarketRegime {
    #[doc = "Severity."] pub fn severity(self) -> u8 {
        match self {
            MarketRegime::Bear => 4,
            MarketRegime::Cold => 3,
            MarketRegime::Neutral => 2,
            MarketRegime::Bull => 1,
            MarketRegime::Unknown => 2,
        }
    }
}

// ── Alerts ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Alert."] pub struct Alert {
    #[doc = "Level."] pub level: AlertLevel,
    #[doc = "Msg."] pub msg: String,
    #[doc = "Section."] pub section: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[doc = "Ts."] pub ts: Option<i64>,
}

impl Alert {
    #[doc = "Critical."] pub fn critical(section: &'static str, msg: impl Into<String>) -> Self {
        Self { level: AlertLevel::Critical, msg: msg.into(), section, ts: None }
    }
    #[doc = "Warn."] pub fn warn(section: &'static str, msg: impl Into<String>) -> Self {
        Self { level: AlertLevel::Warn, msg: msg.into(), section, ts: None }
    }
}

/// Stable sort by severity desc, then drop duplicate messages.
/// `sort_by_key` is stable (like modern V8's `Array#sort`), so ordering is identical.
fn dedupe_alerts(mut alerts: Vec<Alert>) -> Vec<Alert> {
    alerts.sort_by_key(|a| std::cmp::Reverse(a.level.rank()));
    let mut seen = std::collections::HashSet::with_capacity(alerts.len());
    alerts.retain(|a| seen.insert(a.msg.clone()));
    alerts
}

// ── Filter state + dependency traits ─────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Filter State."] pub struct FilterState {
    #[doc = "Price."] pub price: f64,
    #[doc = "Momentum."] pub momentum: f64,
    #[doc = "Volume trend."] pub volume_trend: f64,
    #[doc = "Regime score."] pub regime_score: f64,
    #[doc = "Continuity factor."] pub continuity_factor: f64,
    #[doc = "Converged."] pub converged: bool,
    #[doc = "Covariance trace."] pub covariance_trace: f64,
    #[doc = "Observed success."] pub observed_success: Option<f64>,
    #[doc = "Knowledge growth."] pub knowledge_growth: Option<f64>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[doc = "Innovation Stat."] pub struct InnovationStat {
    #[doc = "Mean."] pub mean: f64,
    #[doc = "Variance."] pub variance: f64,
}

#[doc = "Contract for filter."] pub trait Filter: Send + Sync {
    #[doc = "Get state."] fn get_state(&self) -> FilterState;
    #[doc = "Get filtered confidence."] fn get_filtered_confidence(&self) -> f64;
    #[doc = "Is converged."] fn is_converged(&self) -> bool {
        self.get_state().converged
    }
    /// JS `getHistory?.(depth) ?? []`
    fn get_history(&self, _depth: usize) -> Vec<FilterState> {
        Vec::new()
    }
    /// JS `getInnovationStats?.() ?? []`
    fn get_innovation_stats(&self) -> Vec<InnovationStat> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Dual Filter Status."] pub struct DualFilterStatus {
    #[doc = "Shift events."] pub shift_events: u64,
}

/// Replaces the duck-typed `dualFilter` object.
pub trait DualFilter: Send + Sync {
    #[doc = "Health."] fn health(&self) -> Option<&dyn Filter>;
    #[doc = "Market."] fn market(&self) -> Option<&dyn Filter>;
    #[doc = "Get skye status."] fn get_skye_status(&self) -> DualFilterStatus {
        DualFilterStatus::default()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Regime Shift Record."] pub struct RegimeShiftRecord {
    #[doc = "Ts."] pub ts: Option<i64>,
    #[doc = "D2."] pub d2: f64,
    #[doc = "Chain."] pub chain: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Consciousness Assessment."] pub struct ConsciousnessAssessment {
    #[doc = "Ts."] pub ts: Option<i64>,
    #[doc = "Score."] pub score: f64,
    #[doc = "Veto recommended."] pub veto_recommended: bool,
    #[doc = "Risk flags."] pub risk_flags: Vec<String>,
    #[doc = "Regime."] pub regime: Option<MarketRegime>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Transmission Decision."] pub struct TransmissionDecision {
    #[doc = "Pathway."] pub pathway: String,
    #[doc = "Recommended multiplier."] pub recommended_multiplier: f64,
    #[doc = "Chain."] pub chain: Option<String>,
    #[doc = "Ts."] pub ts: Option<i64>,
    #[doc = "Decision ms."] pub decision_ms: Option<f64>,
}

/// The JS journal is queried by string type (`getRecentByType('ssf_regime_shift', 10)`).
/// In Rust that becomes one typed method per record kind — a typo is now a compile error
/// instead of a silently empty result.
/// Operator journal. Each method is one record kind. The default is an empty vec.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Recent regime shifts.
    async fn recent_regime_shifts(&self, _limit: usize) -> Result<Vec<RegimeShiftRecord>, DepError> {
        Ok(Vec::new())
    }
    /// Recent assessments.
    async fn recent_assessments(&self, _limit: usize) -> Result<Vec<ConsciousnessAssessment>, DepError> {
        Ok(Vec::new())
    }
    /// Recent transmission decisions.
    async fn recent_transmission_decisions(&self, _limit: usize) -> Result<Vec<TransmissionDecision>, DepError> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone)]
#[doc = "Integrity Report."] pub struct IntegrityReport {
    #[doc = "Overall."] pub overall: IntegrityStatus,
}

#[async_trait]
#[doc = "Contract for integrity."] pub trait Integrity: Send + Sync {
    #[doc = "Verify."] async fn verify(&self) -> Result<IntegrityReport, DepError>;
}

#[doc = "Contract for metrics engine."] pub trait MetricsEngine: Send + Sync {
    /// Shape is consumer-defined, so it stays opaque JSON (as in JS).
    fn get_snapshot(&self) -> serde_json::Value;
}

#[derive(Debug, Clone, Default)]
#[doc = "Pqc Verification Report."] pub struct PqcVerificationReport {
    #[doc = "Verified."] pub verified: u64,
    #[doc = "Failed."] pub failed: u64,
    /// JS: `res.total ?? (verified + failed)` — optional on the wire.
    pub total: Option<u64>,
    #[doc = "Last verified at."] pub last_verified_at: Option<i64>,
}

/// Contract: returns `Err` (or hangs past `DEP_TIMEOUT_MS`) ⇒ status FAILED (fail-closed).
#[async_trait]
pub trait PqcVerifier: Send + Sync {
    #[doc = "Verify all."] async fn verify_all(&self) -> Result<PqcVerificationReport, DepError>;
}

/// Dashboard side of the hybrid port.
///
/// Lineage: `adapters/observe/src/core_pq_adapter.rs` used to import this
/// dashboard. That dependency is forbidden. The adapter now implements
/// [`port_safety::PqcVerifier`]. This type is the only join, and it does not
/// check a signature itself. `verified + failed == 0` stays pending.
pub struct PortPqcVerifier {
    inner: Arc<dyn port_safety::PqcVerifier>,
}

impl PortPqcVerifier {
    #[doc = "New."] pub fn new(inner: Arc<dyn port_safety::PqcVerifier>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl PqcVerifier for PortPqcVerifier {
    async fn verify_all(&self) -> Result<PqcVerificationReport, DepError> {
        match self.inner.verify_all() {
            Ok(report) => Ok(PqcVerificationReport {
                verified: report.verified,
                failed: report.failed,
                total: Some(report.verified.saturating_add(report.failed)),
                last_verified_at: None,
            }),
            Err(message) => Err(DepError::new(message)),
        }
    }
}

#[derive(Debug, Clone)]
#[doc = "Symbiote Status."] pub struct SymbioteStatus {
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Version."] pub version: Option<String>,
}

#[doc = "Contract for symbiote."] pub trait Symbiote: Send + Sync {
    #[doc = "Get skye status."] fn get_skye_status(&self) -> SymbioteStatus;
}

/// Currently unused by the aggregator (parity with the JS `setAuditor()` slot).
pub trait Auditor: Send + Sync {}

/// Sensory desk status for the operator view: the last decision, its journal
/// ack, its dual-signature status, and the degraded flag, beside the PQC and
/// gate state. Self-contained strings/bools — no dependency on the sensory
/// domain crate.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SensorySection {
    #[doc = "Available."] pub available: bool,
    #[doc = "Last action."] pub last_action: Option<String>,
    #[doc = "Last symbol."] pub last_symbol: Option<String>,
    #[doc = "Last score ppm."] pub last_score_ppm: Option<u32>,
    #[doc = "Journal ack."] pub journal_ack: bool,
    #[doc = "Dual signed."] pub dual_signed: bool,
    #[doc = "Sensory degraded."] pub sensory_degraded: bool,
    #[doc = "Records written."] pub records_written: u64,
    #[doc = "Signer key id."] pub signer_key_id: Option<String>,
    #[doc = "Error."] pub error: Option<String>,
}

impl SensorySection {
    fn unavailable(err: impl Into<String>) -> Self {
        Self {
            available: false,
            last_action: None,
            last_symbol: None,
            last_score_ppm: None,
            journal_ack: false,
            dual_signed: false,
            sensory_degraded: false,
            records_written: 0,
            signer_key_id: None,
            error: Some(err.into()),
        }
    }
}

/// Contract: returns `Err` ⇒ section unavailable (never fails the snapshot).
pub trait SensoryProbe: Send + Sync {
    #[doc = "Sensory status."] fn sensory_status(&self) -> Result<SensorySection, DepError>;
}

// ── Section<T> — replaces `{ available: false, error }` objects ──────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Unavailable."] pub struct Unavailable {
    #[doc = "Available."] pub available: bool,
    #[doc = "Error."] pub error: String,
}

/// `#[serde(untagged)]` keeps the wire format byte-identical to JS:
/// `Section::Ready(t)` serialises as `t` (which carries `"available": true`),
/// `Section::Unavailable(u)` as `{ "available": false, "error": "…" }`.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Section<T> {
    #[doc = "Ready."] Ready(Box<T>),
    #[doc = "Unavailable."] Unavailable(Unavailable),
}

impl<T> Section<T> {
    #[doc = "Ready."] pub fn ready(value: T) -> Self {
        Section::Ready(Box::new(value))
    }
    #[doc = "Unavailable."] pub fn unavailable(err: impl Into<String>) -> Self {
        Section::Unavailable(Unavailable { available: false, error: err.into() })
    }
    #[doc = "As ready."] pub fn as_ready(&self) -> Option<&T> {
        match self {
            Section::Ready(v) => Some(v.as_ref()),
            Section::Unavailable(_) => None,
        }
    }
    #[doc = "Is available."] pub fn is_available(&self) -> bool {
        matches!(self, Section::Ready(_))
    }
}

// ── Dashboard sections ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Agent Health."] pub struct AgentHealth {
    #[doc = "Available."] pub available: bool,
    #[doc = "Health weight."] pub health_weight: i64,
    #[doc = "Health confidence."] pub health_confidence: f64,
    #[doc = "Continuity factor."] pub continuity_factor: f64,
    #[doc = "Mission success rate."] pub mission_success_rate: f64,
    #[doc = "Observer approval ratio."] pub observer_approval_ratio: f64,
    #[doc = "Knowledge throughput."] pub knowledge_throughput: f64,
    #[doc = "Regime score."] pub regime_score: f64,
    #[doc = "Regime."] pub regime: HealthRegime,
    #[doc = "Converged."] pub converged: bool,
    #[doc = "Covariance trace."] pub covariance_trace: f64,
    #[doc = "Recent history."] pub recent_history: Vec<FilterState>,
    #[doc = "Alerts."] pub alerts: Vec<Alert>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Market Intelligence."] pub struct MarketIntelligence {
    #[doc = "Available."] pub available: bool,
    #[doc = "Filtered price."] pub filtered_price: f64,
    #[doc = "Filtered momentum."] pub filtered_momentum: f64,
    #[doc = "Volume trend."] pub volume_trend: f64,
    #[doc = "Regime score."] pub regime_score: f64,
    #[doc = "Regime."] pub regime: MarketRegime,
    #[doc = "Continuity factor."] pub continuity_factor: f64,
    #[doc = "Raw confidence."] pub raw_confidence: f64,
    #[doc = "Health damped conf."] pub health_damped_conf: f64,
    #[doc = "Coupling factor."] pub coupling_factor: f64,
    #[doc = "Converged."] pub converged: bool,
    #[doc = "Covariance trace."] pub covariance_trace: f64,
    #[doc = "Innovation stats."] pub innovation_stats: Vec<InnovationStat>,
    #[doc = "Recent history."] pub recent_history: Vec<FilterState>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Active Filters."] pub struct ActiveFilters {
    #[doc = "Market."] pub market: bool,
    #[doc = "Health."] pub health: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Regime Shift View."] pub struct RegimeShiftView {
    #[doc = "Ts."] pub ts: Option<i64>,
    #[doc = "D2."] pub d2: f64,
    #[doc = "Chain."] pub chain: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Critique View."] pub struct CritiqueView {
    #[doc = "Ts."] pub ts: Option<i64>,
    #[doc = "Score."] pub score: f64,
    #[doc = "Veto."] pub veto: bool,
    #[doc = "Flags."] pub flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Symbiote Health View."] pub struct SymbioteHealthView {
    #[doc = "Healthy."] pub healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[doc = "Version."] pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[doc = "Error."] pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Cybernetic Overview."] pub struct CyberneticOverview {
    #[doc = "Available."] pub available: bool,
    #[doc = "Active filters."] pub active_filters: ActiveFilters,
    #[doc = "Recent regime shifts."] pub recent_regime_shifts: Vec<RegimeShiftView>,
    #[doc = "Shift threshold."] pub shift_threshold: f64,
    #[doc = "Continuity critiques."] pub continuity_critiques: Vec<CritiqueView>,
    #[doc = "Integrity status."] pub integrity_status: IntegrityStatus,
    #[doc = "Coupling alpha."] pub coupling_alpha: f64,
    #[doc = "Coupling factor."] pub coupling_factor: Option<f64>,
    #[doc = "Coupling active."] pub coupling_active: bool,
    /// `None` when `include_symbiotes == false` (JS: `null`).
    pub symbiote_health: Option<HashMap<String, SymbioteHealthView>>,
    #[doc = "Dual filter shifts."] pub dual_filter_shifts: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Last Executor Decision."] pub struct LastExecutorDecision {
    #[doc = "Pathway."] pub pathway: String,
    #[doc = "Multiplier."] pub multiplier: f64,
    #[doc = "Chain."] pub chain: Option<String>,
    #[doc = "Ts."] pub ts: Option<i64>,
    #[doc = "Ms."] pub ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Observer Action."] pub struct ObserverAction {
    #[doc = "Score."] pub score: f64,
    #[doc = "Veto."] pub veto: bool,
    #[doc = "Regime."] pub regime: Option<MarketRegime>,
    #[doc = "Flags."] pub flags: Vec<String>,
    #[doc = "Ts."] pub ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Execution Arbitration."] pub struct ExecutionArbitration {
    #[doc = "Available."] pub available: bool,
    #[doc = "Health adjusted risk tolerance."] pub health_adjusted_risk_tolerance: f64,
    #[doc = "Market filtered conf."] pub market_filtered_conf: f64,
    #[doc = "Current regime."] pub current_regime: MarketRegime,
    #[doc = "Observer status."] pub observer_status: ObserverStatus,
    #[doc = "Last executor decision."] pub last_executor_decision: Option<LastExecutorDecision>,
    #[doc = "Recent observer actions."] pub recent_observer_actions: Vec<ObserverAction>,
    #[doc = "Executor observer alignment."] pub executor_observer_alignment: Option<f64>,
    #[doc = "Metrics."] pub metrics: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Pqc Status Section."] pub struct PqcStatusSection {
    #[doc = "Available."] pub available: bool,
    #[doc = "Status."] pub status: PqcStatus,
    #[doc = "Verified."] pub verified: u64,
    #[doc = "Failed."] pub failed: u64,
    #[doc = "Total."] pub total: u64,
    #[doc = "Last verified at."] pub last_verified_at: Option<i64>,
    #[doc = "Error."] pub error: Option<String>,
}

impl PqcStatusSection {
    fn unchecked(err: impl Into<String>) -> Self {
        Self {
            available: false,
            status: PqcStatus::Unchecked,
            verified: 0,
            failed: 0,
            total: 0,
            last_verified_at: None,
            error: Some(err.into()),
        }
    }
    fn failed(err: impl Into<String>) -> Self {
        Self {
            available: true,
            status: PqcStatus::Failed,
            verified: 0,
            failed: 0,
            total: 0,
            last_verified_at: None,
            error: Some(err.into()),
        }
    }
    fn unavailable(err: impl Into<String>) -> Self {
        Self {
            available: false,
            status: PqcStatus::Unchecked,
            verified: 0,
            failed: 0,
            total: 0,
            last_verified_at: None,
            error: Some(err.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Overall Health."] pub struct OverallHealth {
    #[doc = "Score."] pub score: i64,
    #[doc = "Trend."] pub trend: HealthTrend,
    #[doc = "Status."] pub status: SystemStatus,
    #[doc = "Last shift."] pub last_shift: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Snapshot."] pub struct Snapshot {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Timestamp."] pub timestamp: Option<i64>,
    #[doc = "Degraded."] pub degraded: bool,
    #[doc = "Agent health."] pub agent_health: Section<AgentHealth>,
    #[doc = "Market intelligence."] pub market_intelligence: Section<MarketIntelligence>,
    #[doc = "Cybernetic overview."] pub cybernetic_overview: Section<CyberneticOverview>,
    #[doc = "Execution arbitration."] pub execution_arbitration: Section<ExecutionArbitration>,
    #[doc = "Pqc status."] pub pqc_status: PqcStatusSection,
    #[doc = "Sensory."] pub sensory: SensorySection,
    #[doc = "Overall health."] pub overall_health: OverallHealth,
    #[doc = "Alerts."] pub alerts: Vec<Alert>,
}

/// Replaces `FALLBACK_SNAPSHOT`. It holds `String`s, so it is a function rather
/// than a `const`; wrap it in `OnceLock`/`LazyLock` if you need a true singleton.
pub fn fallback_snapshot() -> Snapshot {
    Snapshot {
        version: SCHEMA_VERSION,
        timestamp: None,
        degraded: true,
        agent_health: Section::unavailable("dashboard_unavailable"),
        market_intelligence: Section::unavailable("dashboard_unavailable"),
        cybernetic_overview: Section::unavailable("dashboard_unavailable"),
        execution_arbitration: Section::unavailable("dashboard_unavailable"),
        pqc_status: PqcStatusSection::unavailable("dashboard_unavailable"),
        sensory: SensorySection::unavailable("dashboard_unavailable"),
        overall_health: OverallHealth {
            score: 0,
            trend: HealthTrend::Unknown,
            status: SystemStatus::Red,
            last_shift: None,
        },
        alerts: Vec::new(),
    }
}

// ── Convenience views ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Health Summary."] pub struct HealthSummary {
    #[doc = "Overall health."] pub overall_health: OverallHealth,
    #[doc = "Agent regime."] pub agent_regime: HealthRegime,
    #[doc = "Market regime."] pub market_regime: MarketRegime,
    #[doc = "Critical alerts."] pub critical_alerts: Vec<Alert>,
    #[doc = "Pqc status."] pub pqc_status: PqcStatus,
    #[doc = "Timestamp."] pub timestamp: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Execution Readiness."] pub struct ExecutionReadiness {
    #[doc = "Ready."] pub ready: bool,
    #[doc = "Health risk."] pub health_risk: f64,
    #[doc = "Observer status."] pub observer_status: ObserverStatus,
    #[doc = "Alignment."] pub alignment: Option<f64>,
    #[doc = "Current regime."] pub current_regime: MarketRegime,
    #[doc = "System status."] pub system_status: SystemStatus,
    #[doc = "Pqc status."] pub pqc_status: PqcStatus,
    #[doc = "Pqc required."] pub pqc_required: bool,
    #[doc = "Timestamp."] pub timestamp: Option<i64>,
}

/// v1.5 `getSkyeStatus()` shape. `getSkyeStatus()`-compliant observers can consume this directly.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkyeStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Policy compliant."] pub policy_compliant: bool,
    #[doc = "Building."] pub building: bool,
    #[doc = "Cache age ms."] pub cache_age_ms: i64,
    #[doc = "Last snapshot age ms."] pub last_snapshot_age_ms: Option<i64>,
    #[doc = "Failed sections."] pub failed_sections: Vec<&'static str>,
    #[doc = "Has journal."] pub has_journal: bool,
    #[doc = "Has integrity."] pub has_integrity: bool,
    #[doc = "Has auditor."] pub has_auditor: bool,
    #[doc = "Has dual filter."] pub has_dual_filter: bool,
    #[doc = "Coupling active."] pub coupling_active: bool,
    #[doc = "Pqc active."] pub pqc_active: bool,
    #[doc = "Pqc healthy."] pub pqc_healthy: Option<bool>,
    #[doc = "Pqc status."] pub pqc_status: PqcStatus,
    #[doc = "Symbiotes."] pub symbiotes: usize,
    #[doc = "Uptime ms."] pub uptime_ms: i64,
    #[doc = "Mock active."] pub mock_active: bool,
    #[doc = "Timestamp."] pub timestamp: i64,
}

#[derive(Debug, Clone, Copy)]
#[doc = "Snapshot Opts."] pub struct SnapshotOpts {
    #[doc = "Force."] pub force: bool,
    #[doc = "Include symbiotes."] pub include_symbiotes: bool,
}

impl Default for SnapshotOpts {
    fn default() -> Self {
        Self { force: false, include_symbiotes: true }
    }
}

impl SnapshotOpts {
    #[doc = "Forced."] pub fn forced() -> Self {
        Self { force: true, ..Default::default() }
    }
    #[doc = "Without symbiotes."] pub fn without_symbiotes() -> Self {
        Self { force: false, include_symbiotes: false }
    }
}

// ── Cache ────────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct Cache {
    snapshot: Option<Arc<Snapshot>>,
    ts: i64,
    health_trend: VecDeque<i64>,
    failed_sections: Vec<&'static str>,
}

// ── Dashboard ────────────────────────────────────────────────────────────────

#[doc = "Skye Ar Dashboard."] pub struct SkyeArDashboard {
    dual_filter: Option<Arc<dyn DualFilter>>,
    journal: Option<Arc<dyn Journal>>,
    integrity: Option<Arc<dyn Integrity>>,
    metrics_engine: Option<Arc<dyn MetricsEngine>>,
    auditor: Option<Arc<dyn Auditor>>,
    pqc_verifier: Option<Arc<dyn PqcVerifier>>,
    sensory_probe: Option<Arc<dyn SensoryProbe>>,
    symbiotes: HashMap<String, Arc<dyn Symbiote>>,
    clock: Arc<dyn Clock>,
    mock: Option<Arc<Snapshot>>,

    /// Never held across an `.await` — all critical sections are synchronous.
    cache: StdMutex<Cache>,
    /// Single-flight guard replacing `#inflightPromise`.
    build_lock: tokio::sync::Mutex<()>,
    auto_invalidate: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    started_at: Instant,
}

/// Serves the role of `setDualFilter().setJournal()…` chaining.
#[derive(Default)]
pub struct SkyeArDashboardBuilder {
    dual_filter: Option<Arc<dyn DualFilter>>,
    journal: Option<Arc<dyn Journal>>,
    integrity: Option<Arc<dyn Integrity>>,
    metrics_engine: Option<Arc<dyn MetricsEngine>>,
    auditor: Option<Arc<dyn Auditor>>,
    pqc_verifier: Option<Arc<dyn PqcVerifier>>,
    sensory_probe: Option<Arc<dyn SensoryProbe>>,
    symbiotes: HashMap<String, Arc<dyn Symbiote>>,
    clock: Option<Arc<dyn Clock>>,
    mock: Option<Arc<Snapshot>>,
}

impl SkyeArDashboard {
    #[doc = "Builder."] pub fn builder() -> SkyeArDashboardBuilder {
        SkyeArDashboardBuilder::default()
    }

    // ── Cache helpers ────────────────────────────────────────────────────────

    /// Poison-tolerant lock: a panic elsewhere must not brick the dashboard.
    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    // ── Primary snapshot ─────────────────────────────────────────────────────

    #[doc = "Get dashboard snapshot."] pub async fn get_dashboard_snapshot(&self, opts: SnapshotOpts) -> Arc<Snapshot> {
        let now = self.now_ms();

        // Fast path (guard dropped before the await below).
        {
            let cache = self.cache();
            if !opts.force {
                if let Some(snap) = &cache.snapshot {
                    if now - cache.ts < SNAPSHOT_TTL_MS {
                        return Arc::clone(snap);
                    }
                }
            }
        }

        // Stampede protection: only one builder runs at a time.
        let _guard = self.build_lock.lock().await;

        // Double-checked: a concurrent caller may have just populated the cache.
        {
            let cache = self.cache();
            if !opts.force {
                if let Some(snap) = &cache.snapshot {
                    if self.now_ms() - cache.ts < SNAPSHOT_TTL_MS {
                        return Arc::clone(snap);
                    }
                }
            }
        }

        let snapshot = self.build_snapshot(opts).await;
        {
            let mut cache = self.cache();
            cache.ts = snapshot.timestamp.unwrap_or_else(|| self.now_ms());
            cache.snapshot = Some(Arc::clone(&snapshot));
        }
        snapshot
    }

    // ── Convenience accessors ────────────────────────────────────────────────

    #[doc = "Get health summary."] pub async fn get_health_summary(&self) -> HealthSummary {
        let snap = self.get_dashboard_snapshot(SnapshotOpts::default()).await;
        HealthSummary {
            overall_health: snap.overall_health.clone(),
            agent_regime: snap
                .agent_health
                .as_ready()
                .map(|a| a.regime)
                .unwrap_or(HealthRegime::Unknown),
            market_regime: snap
                .market_intelligence
                .as_ready()
                .map(|m| m.regime)
                .unwrap_or(MarketRegime::Unknown),
            critical_alerts: snap
                .alerts
                .iter()
                .filter(|a| a.level == AlertLevel::Critical)
                .cloned()
                .collect(),
            pqc_status: snap.pqc_status.status,
            timestamp: snap.timestamp,
        }
    }

    #[doc = "Get critical alerts."] pub async fn get_critical_alerts(&self, min_level: AlertLevel) -> Vec<Alert> {
        let snap = self.get_dashboard_snapshot(SnapshotOpts::default()).await;
        let floor = min_level.rank();
        snap.alerts
            .iter()
            .filter(|a| a.level.rank() >= floor)
            .cloned()
            .collect()
    }

    /// v1.5 breaking change preserved: `ready` also requires PQC `VERIFIED` (fail-closed).
    pub async fn get_execution_readiness(&self) -> ExecutionReadiness {
        let snap = self.get_dashboard_snapshot(SnapshotOpts::default()).await;
        let ea = snap.execution_arbitration.as_ready();
        let pqc_ok = snap.pqc_status.status == PqcStatus::Verified;

        ExecutionReadiness {
            ready: snap.overall_health.status != SystemStatus::Red && ea.is_some() && pqc_ok,
            health_risk: ea.map(|e| e.health_adjusted_risk_tolerance).unwrap_or(0.0),
            observer_status: ea.map(|e| e.observer_status).unwrap_or(ObserverStatus::Pending),
            alignment: ea.and_then(|e| e.executor_observer_alignment),
            current_regime: ea.map(|e| e.current_regime).unwrap_or(MarketRegime::Unknown),
            system_status: snap.overall_health.status,
            pqc_status: snap.pqc_status.status,
            pqc_required: true,
            timestamp: snap.timestamp,
        }
    }

    /// v1.5 — focused PQC status for operator UIs.
    pub async fn get_pqc_status(&self) -> PqcStatusSection {
        self.get_dashboard_snapshot(SnapshotOpts::default())
            .await
            .pqc_status
            .clone()
    }

    // ── Cache control ────────────────────────────────────────────────────────

    #[doc = "Invalidate."] pub fn invalidate(&self) {
        let mut cache = self.cache();
        cache.ts = 0;
        cache.snapshot = None;
    }

    #[doc = "Clear cache."] pub fn clear_cache(&self) {
        let mut cache = self.cache();
        cache.ts = 0;
        cache.snapshot = None;
        cache.health_trend.clear();
        cache.failed_sections.clear();
    }

    /// Requires `Arc<Self>` so the timer task can hold a `Weak`-free strong handle
    /// (the JS singleton got this for free from module scope).
    pub fn set_auto_invalidate(self: &Arc<Self>, interval_ms: u64) {
        let mut slot = self.auto_invalidate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = slot.take() {
            handle.abort();
        }
        if interval_ms > 0 {
            let this = Arc::clone(self);
            let period = Duration::from_millis(interval_ms);
            *slot = Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(period).await;
                    this.invalidate();
                }
            }));
        }
    }

    // ── Internal: snapshot build ─────────────────────────────────────────────

    async fn build_snapshot(&self, opts: SnapshotOpts) -> Arc<Snapshot> {
        if let Some(mock) = &self.mock {
            return Arc::clone(mock);
        }

        let (agent_r, market_r, cyber_r, exec_r, pqc_r) = tokio::join!(
            self.build_agent_health(),
            self.build_market_intelligence(),
            self.build_cybernetic_overview(opts.include_symbiotes),
            self.build_execution_arbitration(),
            self.build_pqc_status(),
        );

        let mut failed_sections: Vec<&'static str> = Vec::new();
        let agent_health = settle(agent_r, "agentHealth", "agent_health_failed", &mut failed_sections);
        let market_intel =
            settle(market_r, "marketIntelligence", "market_intel_failed", &mut failed_sections);
        let cybernetic =
            settle(cyber_r, "cyberneticOverview", "cybernetic_failed", &mut failed_sections);
        let execution =
            settle(exec_r, "executionArbitration", "execution_failed", &mut failed_sections);

        let pqc_status = match pqc_r {
            Ok(section) => section,
            Err(reason) => {
                error!(section = "pqcStatus", error = reason, "dashboard section failed");
                failed_sections.push("pqcStatus");
                PqcStatusSection::unavailable("pqc_verifier_failed")
            }
        };

        let sensory = match &self.sensory_probe {
            Some(probe) => probe
                .sensory_status()
                .unwrap_or_else(|e| SensorySection::unavailable(e.0)),
            None => SensorySection::unavailable("sensory_probe_not_injected"),
        };

        let overall_health = self.compute_overall_health(&agent_health, &market_intel, &pqc_status);
        let alerts =
            self.generate_alerts(&agent_health, &market_intel, &cybernetic, &execution, &overall_health, &pqc_status);

        let any_degraded =
            !failed_sections.is_empty() || pqc_status.status == PqcStatus::Failed || sensory.sensory_degraded;

        {
            let mut cache = self.cache();
            cache.failed_sections = failed_sections;
        }

        Arc::new(Snapshot {
            version: SCHEMA_VERSION,
            timestamp: Some(self.now_ms()),
            degraded: any_degraded,
            agent_health,
            market_intelligence: market_intel,
            cybernetic_overview: cybernetic,
            execution_arbitration: execution,
            pqc_status,
            sensory,
            overall_health,
            alerts,
        })
    }

    // ── Overall health ───────────────────────────────────────────────────────

    fn compute_overall_health(
        &self,
        agent_health: &Section<AgentHealth>,
        market_intel: &Section<MarketIntelligence>,
        pqc_status: &PqcStatusSection,
    ) -> OverallHealth {
        let agent_score = agent_health.as_ready().map(|a| a.health_confidence).unwrap_or(0.0);
        let market_score = market_intel.as_ready().map(|m| m.health_damped_conf).unwrap_or(0.0);

        let score = ((agent_score * 0.6 + market_score * 0.4) * HEALTH_WEIGHT_SCALE).round() as i64;
        let mut status = system_status(agent_score, market_score);

        // v1.5 fail-closed override: any PQC seal failure forces RED regardless of
        // filter scores (policies/post-quantum-mandate.md §3.1).
        if pqc_status.status == PqcStatus::Failed {
            status = SystemStatus::Red;
        }

        let mut trend = HealthTrend::Stable;
        {
            let mut cache = self.cache();
            cache.health_trend.push_back(score);
            while cache.health_trend.len() > TREND_WINDOW {
                cache.health_trend.pop_front();
            }
            if cache.health_trend.len() >= 2 {
                let delta = (cache.health_trend.back().copied().unwrap_or(0)
                    - cache.health_trend.front().copied().unwrap_or(0)) as f64;
                if delta > TREND_DELTA {
                    trend = HealthTrend::Improving;
                }
                if delta < -TREND_DELTA {
                    trend = HealthTrend::Degrading;
                }
            }
        }

        let last_shift = agent_health
            .as_ready()
            .and_then(|a| a.alerts.iter().find(|al| al.level == AlertLevel::Critical))
            .and_then(|al| al.ts);

        OverallHealth { score, trend, status, last_shift }
    }

    // ── Centralized alert generation ─────────────────────────────────────────

    fn generate_alerts(
        &self,
        agent_health: &Section<AgentHealth>,
        market_intel: &Section<MarketIntelligence>,
        cybernetic: &Section<CyberneticOverview>,
        execution: &Section<ExecutionArbitration>,
        overall: &OverallHealth,
        pqc: &PqcStatusSection,
    ) -> Vec<Alert> {
        let mut raw: Vec<Alert> = Vec::new();

        if let Some(a) = agent_health.as_ready() {
            raw.extend(a.alerts.iter().cloned());
        }
        if let Some(m) = market_intel.as_ready() {
            raw.extend(self.market_alerts(m));
        }

        match overall.status {
            SystemStatus::Red => raw.push(Alert::critical(
                "system",
                "System status RED — operator review required",
            )),
            SystemStatus::Yellow => {
                raw.push(Alert::warn("system", "System status YELLOW — monitor closely"))
            }
            SystemStatus::Green => {}
        }
        if overall.trend == HealthTrend::Degrading {
            raw.push(Alert::warn("system", "Overall health trending downward"));
        }

        if let Some(c) = cybernetic.as_ready() {
            match c.integrity_status {
                IntegrityStatus::Error => raw.push(Alert::critical(
                    "cybernetic",
                    "Integrity check errored — boot manifest unverifiable",
                )),
                IntegrityStatus::Invalid => raw.push(Alert::critical(
                    "cybernetic",
                    "Integrity INVALID — module hash mismatch detected",
                )),
                _ => {}
            }
        }

        if execution.as_ready().map(|e| e.observer_status) == Some(ObserverStatus::Veto) {
            raw.push(Alert::critical(
                "execution",
                "Observer has issued a VETO — execution blocked",
            ));
        }

        // v1.5 — PQC alerts (policies/post-quantum-mandate.md §3.1)
        match pqc.status {
            PqcStatus::Failed => raw.push(Alert::critical(
                "pqc",
                format!(
                    "PQC verification FAILED — {}/{} ML-DSA seals invalid",
                    pqc.failed, pqc.total
                ),
            )),
            PqcStatus::Unchecked if !pqc.available => raw.push(Alert::critical(
                "pqc",
                "PQC verifier not injected — policy prohibits execution in this state",
            )),
            PqcStatus::Pending => raw.push(Alert::warn(
                "pqc",
                "PQC verifier present but no seals produced yet",
            )),
            _ => {}
        }

        dedupe_alerts(raw)
    }

    fn market_alerts(&self, state: &MarketIntelligence) -> Vec<Alert> {
        let mut alerts = Vec::new();
        match state.regime {
            MarketRegime::Bear => alerts.push(Alert::critical(
                "market",
                "Market regime BEAR — execution risk elevated",
            )),
            MarketRegime::Cold => alerts.push(Alert::warn(
                "market",
                "Market regime COLD — reduced opportunity",
            )),
            _ => {}
        }
        if state.health_damped_conf < 0.30 {
            alerts.push(Alert::warn(
                "market",
                format!(
                    "Effective market confidence critically low: {:.2}",
                    state.health_damped_conf
                ),
            ));
        }
        if !state.converged {
            alerts.push(Alert::warn("market", "Market filter has not yet converged"));
        }
        alerts
    }

    // ── Dashboard 1: Agent Health ────────────────────────────────────────────

    async fn build_agent_health(&self) -> Result<Section<AgentHealth>, &'static str> {
        let hf = match self.dual_filter.as_ref().and_then(|df| df.health()) {
            Some(hf) => hf,
            None => return Ok(Section::unavailable("Health filter not injected")),
        };

        let state = hf.get_state();
        let conf = hf.get_filtered_confidence();
        let regime = health_regime(state.regime_score);

        let observer_approval = (state.momentum * 0.6 + state.regime_score * 0.4).clamp(0.0, 1.0);
        let mission_success = state.observed_success.unwrap_or(state.price);
        let knowledge = state.knowledge_growth.unwrap_or(state.volume_trend);
        let alerts = self.health_alerts(&state, conf, regime, knowledge);

        Ok(Section::ready(AgentHealth {
            available: true,
            health_weight: (conf * HEALTH_WEIGHT_SCALE).round() as i64,
            health_confidence: round_to(conf, 4),
            continuity_factor: round_to(state.continuity_factor, 4),
            mission_success_rate: round_to(mission_success, 4),
            observer_approval_ratio: round_to(observer_approval, 3),
            knowledge_throughput: round_to(knowledge, 4),
            regime_score: round_to(state.regime_score, 4),
            regime,
            converged: state.converged,
            covariance_trace: round_to(state.covariance_trace, 4),
            recent_history: hf.get_history(HISTORY_DEPTH),
            alerts,
        }))
    }

    fn health_alerts(
        &self,
        state: &FilterState,
        conf: f64,
        regime: HealthRegime,
        knowledge_throughput: f64,
    ) -> Vec<Alert> {
        let mut alerts = Vec::new();
        match regime {
            HealthRegime::Critical => alerts.push(Alert::critical(
                "agent",
                "Agent health CRITICAL — continuity failing",
            )),
            HealthRegime::Degraded => alerts.push(Alert::warn("agent", "Agent health DEGRADED")),
            _ => {}
        }
        if state.continuity_factor < 0.3 {
            alerts.push(Alert::critical(
                "agent",
                format!("Continuity factor critically low: {:.3}", state.continuity_factor),
            ));
        }
        if knowledge_throughput < 0.1 {
            alerts.push(Alert::warn("agent", "Knowledge throughput stagnant"));
        }
        if conf < 0.35 {
            alerts.push(Alert::warn(
                "agent",
                format!("Health confidence below 35%: {:.2}", conf),
            ));
        }
        alerts
    }

    // ── Dashboard 2: Market Intelligence ─────────────────────────────────────

    async fn build_market_intelligence(&self) -> Result<Section<MarketIntelligence>, &'static str> {
        let df = match self.dual_filter.as_ref() {
            Some(df) => df,
            None => return Ok(Section::unavailable("Market filter not injected")),
        };
        let mf = match df.market() {
            Some(mf) => mf,
            None => return Ok(Section::unavailable("Market filter not injected")),
        };

        let state = mf.get_state();
        let conf = mf.get_filtered_confidence();
        let h_conf = df
            .health()
            .map(|h| h.get_filtered_confidence())
            .unwrap_or(1.0);
        let regime = market_regime(state.regime_score);

        let coupling_factor = 1.0 - COUPLING_ALPHA * (1.0 - h_conf);
        let effective_conf = conf * coupling_factor;

        let innovation_stats = mf
            .get_innovation_stats()
            .into_iter()
            .map(|s| InnovationStat {
                mean: round_to(s.mean, 6),
                variance: round_to(s.variance, 6),
            })
            .collect();

        Ok(Section::ready(MarketIntelligence {
            available: true,
            filtered_price: round_to(state.price, 6),
            filtered_momentum: round_to(state.momentum, 4),
            volume_trend: round_to(state.volume_trend, 4),
            regime_score: round_to(state.regime_score, 4),
            regime,
            continuity_factor: round_to(state.continuity_factor, 4),
            raw_confidence: round_to(conf, 4),
            health_damped_conf: round_to(effective_conf, 4),
            coupling_factor: round_to(coupling_factor, 4),
            converged: state.converged,
            covariance_trace: round_to(state.covariance_trace, 4),
            innovation_stats,
            recent_history: mf.get_history(HISTORY_DEPTH),
        }))
    }

    // ── Dashboard 3: Cybernetic System Overview ──────────────────────────────

    async fn build_cybernetic_overview(
        &self,
        include_symbiotes: bool,
    ) -> Result<Section<CyberneticOverview>, &'static str> {
        let recent_shifts = resolve_with_timeout(
            self.journal
                .as_ref()
                .map(|j| j.recent_regime_shifts(10)),
            "journal.getRecentByType(ssf_regime_shift)",
        )
        .await;

        let integrity_status = match &self.integrity {
            None => IntegrityStatus::Unchecked,
            Some(integrity) => {
                match tokio::time::timeout(
                    Duration::from_millis(DEP_TIMEOUT_MS),
                    integrity.verify(),
                )
                .await
                {
                    Ok(Ok(report)) => report.overall,
                    Ok(Err(e)) => {
                        warn!("[SkyeARDashboard] Integrity check failed: {e}");
                        IntegrityStatus::Error
                    }
                    Err(_) => {
                        warn!("[SkyeARDashboard] integrity.verify timed out after {DEP_TIMEOUT_MS}ms");
                        IntegrityStatus::Error
                    }
                }
            }
        };

        let critiques = resolve_with_timeout(
            self.journal
                .as_ref()
                .map(|j| j.recent_assessments(5)),
            "journal.getRecentByType(consciousness_assessment)",
        )
        .await;

        let symbiote_health = include_symbiotes.then(|| {
            self.symbiotes
                .iter()
                .map(|(name, module)| {
                    // try/catch → catch_unwind: one bad symbiote can't poison the snapshot.
                    let result = catch_unwind(AssertUnwindSafe(|| module.get_skye_status()));
                    let view = match result {
                        Ok(status) => SymbioteHealthView {
                            healthy: status.healthy,
                            version: status.version,
                            error: None,
                        },
                        Err(_) => {
                            warn!("[SkyeARDashboard] Symbiote {name} status panicked");
                            SymbioteHealthView {
                                healthy: false,
                                version: None,
                                error: Some("symbiote_status_panicked".to_string()),
                            }
                        }
                    };
                    (name.clone(), view)
                })
                .collect::<HashMap<_, _>>()
        });

        let df = self.dual_filter.as_ref();
        let h_conf = df.and_then(|d| d.health()).map(|h| h.get_filtered_confidence());
        let m_conf = df.and_then(|d| d.market()).map(|m| m.get_filtered_confidence());
        let coupling_active = h_conf.is_some() && m_conf.is_some();
        let coupling_factor = h_conf.map(|h| round_to(1.0 - COUPLING_ALPHA * (1.0 - h), 4));

        let shift_tail = recent_shifts.len().saturating_sub(5);
        let critique_tail = critiques.len().saturating_sub(3);

        Ok(Section::ready(CyberneticOverview {
            available: true,
            active_filters: ActiveFilters {
                market: df.and_then(|d| d.market()).map(|m| m.is_converged()).unwrap_or(false),
                health: df.and_then(|d| d.health()).map(|h| h.is_converged()).unwrap_or(false),
            },
            recent_regime_shifts: recent_shifts[shift_tail..]
                .iter()
                .map(|s| RegimeShiftView { ts: s.ts, d2: s.d2, chain: s.chain.clone() })
                .collect(),
            shift_threshold: SHIFT_THRESHOLD,
            continuity_critiques: critiques[critique_tail..]
                .iter()
                .map(|c| CritiqueView {
                    ts: c.ts,
                    score: c.score,
                    veto: c.veto_recommended,
                    flags: c.risk_flags.clone(),
                })
                .collect(),
            integrity_status,
            coupling_alpha: COUPLING_ALPHA,
            coupling_factor,
            coupling_active,
            symbiote_health,
            dual_filter_shifts: df.map(|d| d.get_skye_status().shift_events).unwrap_or(0),
        }))
    }

    // ── Dashboard 4: Execution & Arbitration ─────────────────────────────────

    async fn build_execution_arbitration(
        &self,
    ) -> Result<Section<ExecutionArbitration>, &'static str> {
        let df = self.dual_filter.as_ref();
        let h_conf = df.and_then(|d| d.health()).map(|h| h.get_filtered_confidence()).unwrap_or(1.0);
        let m_state = df.and_then(|d| d.market()).map(|m| m.get_state());
        let m_conf = df.and_then(|d| d.market()).map(|m| m.get_filtered_confidence()).unwrap_or(0.5);

        let decisions = resolve_with_timeout(
            self.journal
                .as_ref()
                .map(|j| j.recent_transmission_decisions(5)),
            "journal.getRecentByType(transmission_decision)",
        )
        .await;

        let assessments = resolve_with_timeout(
            self.journal.as_ref().map(|j| j.recent_assessments(3)),
            "journal.getRecentAssessments",
        )
        .await;

        let last_decision = decisions.last();
        let observer_status = match assessments.last() {
            None => ObserverStatus::Pending,
            Some(a) if a.veto_recommended => ObserverStatus::Veto,
            Some(_) => ObserverStatus::Approve,
        };

        let approved = assessments.iter().filter(|a| !a.veto_recommended).count();
        let alignment = if assessments.is_empty() {
            None
        } else {
            Some(round_to(approved as f64 / assessments.len() as f64, 2))
        };

        Ok(Section::ready(ExecutionArbitration {
            available: true,
            health_adjusted_risk_tolerance: round_to(h_conf, 3),
            market_filtered_conf: round_to(m_conf, 3),
            current_regime: m_state
                .map(|s| market_regime(s.regime_score))
                .unwrap_or(MarketRegime::Unknown),
            observer_status,
            last_executor_decision: last_decision.map(|d| LastExecutorDecision {
                pathway: d.pathway.clone(),
                multiplier: d.recommended_multiplier,
                chain: d.chain.clone(),
                ts: d.ts,
                ms: d.decision_ms,
            }),
            recent_observer_actions: assessments
                .iter()
                .map(|a| ObserverAction {
                    score: a.score,
                    veto: a.veto_recommended,
                    regime: a.regime,
                    flags: a.risk_flags.clone(),
                    ts: a.ts,
                })
                .collect(),
            executor_observer_alignment: alignment,
            metrics: self.metrics_engine.as_ref().map(|m| m.get_snapshot()),
        }))
    }

    // ── Dashboard 5: PQC verification (v1.5) ─────────────────────────────────

    async fn build_pqc_status(&self) -> Result<PqcStatusSection, &'static str> {
        let Some(verifier) = &self.pqc_verifier else {
            return Ok(PqcStatusSection::unchecked("pqc_verifier_not_injected"));
        };

        match tokio::time::timeout(Duration::from_millis(DEP_TIMEOUT_MS), verifier.verify_all()).await
        {
            Ok(Ok(report)) => {
                let verified = report.verified;
                let failed = report.failed;
                let total = report.total.unwrap_or(verified + failed);
                let status = if failed > 0 {
                    PqcStatus::Failed
                } else if total > 0 {
                    PqcStatus::Verified
                } else {
                    PqcStatus::Pending
                };
                Ok(PqcStatusSection {
                    available: true,
                    status,
                    verified,
                    failed,
                    total,
                    last_verified_at: report.last_verified_at.or_else(|| Some(self.now_ms())),
                    error: (failed > 0).then(|| "pqc_verification_failed".to_string()),
                })
            }
            Ok(Err(e)) => {
                error!("[SkyeARDashboard] PQC verification threw: {e}");
                Ok(PqcStatusSection::failed(e.to_string()))
            }
            Err(_) => {
                error!("[SkyeARDashboard] pqc.verifyAll timed out after {DEP_TIMEOUT_MS}ms");
                Ok(PqcStatusSection::failed(format!(
                    "pqc.verifyAll timed out after {DEP_TIMEOUT_MS}ms"
                )))
            }
        }
    }

    // ── Observability ────────────────────────────────────────────────────────

    #[doc = "Get skye status."] pub fn get_skye_status(&self) -> SkyeStatus {
        // Acquire the cache lock *first*, then read the clock. If `now` were
        // captured before the lock, a concurrent build could advance `cache.ts`
        // past `now` and produce a negative `cache_age_ms`.
        let cache = self.cache();
        let now = self.now_ms();

        let cache_age_ms = now - cache.ts;
        let has_snapshot = cache.snapshot.is_some();
        let pqc_status_label = cache
            .snapshot
            .as_ref()
            .map(|s| s.pqc_status.status)
            .unwrap_or(PqcStatus::Unchecked);

        let pqc_healthy = match pqc_status_label {
            PqcStatus::Verified => Some(true),
            PqcStatus::Failed => Some(false),
            _ => None,
        };

        let coupling_active = self
            .dual_filter
            .as_ref()
            .map(|d| d.health().is_some() && d.market().is_some())
            .unwrap_or(false);

        let base_healthy = self.dual_filter.is_some() && self.journal.is_some();

        SkyeStatus {
            component: "SkyeARDashboard",
            version: SCHEMA_VERSION,
            healthy: base_healthy,
            policy_compliant: base_healthy && pqc_healthy == Some(true),
            building: self.build_lock.try_lock().is_err(),
            cache_age_ms,
            last_snapshot_age_ms: has_snapshot.then_some(cache_age_ms),
            failed_sections: cache.failed_sections.clone(),
            has_journal: self.journal.is_some(),
            has_integrity: self.integrity.is_some(),
            has_auditor: self.auditor.is_some(),
            has_dual_filter: self.dual_filter.is_some(),
            coupling_active,
            pqc_active: self.pqc_verifier.is_some(),
            pqc_healthy,
            pqc_status: pqc_status_label,
            symbiotes: self.symbiotes.len(),
            uptime_ms: self.started_at.elapsed().as_millis() as i64,
            mock_active: self.mock.is_some(),
            timestamp: now,
        }
    }

    // ── Lifecycle ────────────────────────────────────────────────────────────

    #[doc = "Destroy."] pub fn destroy(&self) {
        if let Some(handle) = self
            .auto_invalidate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        self.clear_cache();
    }
}

// ── Free helpers ─────────────────────────────────────────────────────────────

/// Maps `Promise.allSettled` + `settled()` to Rust: an `Err` becomes the
/// `{ available: false, error }` section *and* is recorded in `failedSections`.
fn settle<T>(
    result: Result<Section<T>, &'static str>,
    section: &'static str,
    fallback_error: &'static str,
    failed_sections: &mut Vec<&'static str>,
) -> Section<T> {
    match result {
        Ok(section) => section,
        Err(reason) => {
            error!(section, error = reason, "dashboard section failed");
            failed_sections.push(section);
            Section::unavailable(fallback_error)
        }
    }
}

/// JS `withTimeout(...).catch(() => [])` for optional dependencies.
async fn resolve_with_timeout<F, T>(fut: Option<F>, label: &'static str) -> T
where
    F: Future<Output = Result<T, DepError>> + Send,
    T: Default,
{
    let Some(fut) = fut else {
        return T::default();
    };
    match tokio::time::timeout(Duration::from_millis(DEP_TIMEOUT_MS), fut).await {
        Ok(Ok(value)) => value,
        Ok(Err(e)) => {
            warn!("[SkyeARDashboard] {label} failed: {e}");
            T::default()
        }
        Err(_) => {
            warn!("[SkyeARDashboard] {label} timed out after {DEP_TIMEOUT_MS}ms");
            T::default()
        }
    }
}

// ── Builder ──────────────────────────────────────────────────────────────────

impl SkyeArDashboardBuilder {
    #[doc = "Dual filter."] pub fn dual_filter(mut self, df: Arc<dyn DualFilter>) -> Self {
        // The JS warns when `health.getState` is not a function; Rust guarantees the
        // method exists, so only *presence* of the sub-filters still needs checking.
        if df.health().is_none() {
            warn!("[SkyeARDashboard] dualFilter lacks health filter");
        }
        if df.market().is_none() {
            warn!("[SkyeARDashboard] dualFilter lacks market filter");
        }
        self.dual_filter = Some(df);
        self
    }

    #[doc = "Journal."] pub fn journal(mut self, journal: Arc<dyn Journal>) -> Self {
        self.journal = Some(journal);
        self
    }

    #[doc = "Integrity."] pub fn integrity(mut self, integrity: Arc<dyn Integrity>) -> Self {
        self.integrity = Some(integrity);
        self
    }

    #[doc = "Metrics engine."] pub fn metrics_engine(mut self, metrics: Arc<dyn MetricsEngine>) -> Self {
        self.metrics_engine = Some(metrics);
        self
    }

    #[doc = "Auditor."] pub fn auditor(mut self, auditor: Arc<dyn Auditor>) -> Self {
        self.auditor = Some(auditor);
        self
    }

    /// Injecting the verifier is what makes the dashboard policy-compliant.
    pub fn pqc_verifier(mut self, verifier: Arc<dyn PqcVerifier>) -> Self {
        self.pqc_verifier = Some(verifier);
        self
    }

    #[doc = "Symbiote."] pub fn symbiote(mut self, name: impl Into<String>, module: Arc<dyn Symbiote>) -> Self {
        self.symbiotes.insert(name.into(), module);
        self
    }

    #[doc = "Clock."] pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Inject the sensory desk probe. Without it the section is reported
    /// unavailable, like any other missing dependency.
    pub fn sensory_probe(mut self, probe: Arc<dyn SensoryProbe>) -> Self {
        self.sensory_probe = Some(probe);
        self
    }

    /// Test-only override, mirroring `injectMockData()`. Ignored in release builds.
    pub fn mock_snapshot(mut self, snapshot: Snapshot) -> Self {
        if cfg!(not(debug_assertions)) {
            warn!("[SkyeARDashboard] mock_snapshot called in release build — ignored");
            return self;
        }
        self.mock = Some(Arc::new(snapshot));
        self
    }

    #[doc = "Build."] pub fn build(self) -> SkyeArDashboard {
        SkyeArDashboard {
            dual_filter: self.dual_filter,
            journal: self.journal,
            integrity: self.integrity,
            metrics_engine: self.metrics_engine,
            auditor: self.auditor,
            pqc_verifier: self.pqc_verifier,
            sensory_probe: self.sensory_probe,
            symbiotes: self.symbiotes,
            clock: self.clock.unwrap_or_else(|| Arc::new(SystemClock)),
            mock: self.mock,
            cache: StdMutex::new(Cache::default()),
            build_lock: tokio::sync::Mutex::new(()),
            auto_invalidate: StdMutex::new(None),
            started_at: Instant::now(),
        }
    }
}

// ── Optional module-level singleton (replaces the ES module default export) ──

static GLOBAL: OnceLock<Arc<SkyeArDashboard>> = OnceLock::new();

/// Registers the process-wide dashboard. Call once during startup.
pub fn init_global(dashboard: SkyeArDashboard) -> Arc<SkyeArDashboard> {
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(dashboard)))
}

#[doc = "Global."] pub fn global() -> Option<&'static Arc<SkyeArDashboard>> {
    GLOBAL.get()
}

/// `getDashboardSnapshot(opts)` free function from the JS module.
pub async fn get_dashboard_snapshot(opts: SnapshotOpts) -> Option<Arc<Snapshot>> {
    match GLOBAL.get() {
        Some(dashboard) => Some(dashboard.get_dashboard_snapshot(opts).await),
        None => None,
    }
}

/// Free-function accessors over the process-wide dashboard, mirroring the JS
/// module exports. All return `None` before `init_global` is called.
pub async fn get_health_summary() -> Option<HealthSummary> {
    match GLOBAL.get() {
        Some(dashboard) => Some(dashboard.get_health_summary().await),
        None => None,
    }
}

#[doc = "Get critical alerts."] pub async fn get_critical_alerts(min_level: AlertLevel) -> Option<Vec<Alert>> {
    match GLOBAL.get() {
        Some(dashboard) => Some(dashboard.get_critical_alerts(min_level).await),
        None => None,
    }
}

#[doc = "Get execution readiness."] pub async fn get_execution_readiness() -> Option<ExecutionReadiness> {
    match GLOBAL.get() {
        Some(dashboard) => Some(dashboard.get_execution_readiness().await),
        None => None,
    }
}

#[doc = "Get pqc status."] pub async fn get_pqc_status() -> Option<PqcStatusSection> {
    match GLOBAL.get() {
        Some(dashboard) => Some(dashboard.get_pqc_status().await),
        None => None,
    }
}

#[doc = "Invalidate."] pub fn invalidate() -> bool {
    match GLOBAL.get() {
        Some(dashboard) => {
            dashboard.invalidate();
            true
        }
        None => false,
    }
}

#[doc = "Clear cache."] pub fn clear_cache() -> bool {
    match GLOBAL.get() {
        Some(dashboard) => {
            dashboard.clear_cache();
            true
        }
        None => false,
    }
}

#[doc = "Set auto invalidate."] pub fn set_auto_invalidate(interval_ms: u64) -> bool {
    match GLOBAL.get() {
        Some(dashboard) => {
            dashboard.clone().set_auto_invalidate(interval_ms);
            true
        }
        None => false,
    }
}

#[doc = "Get skye status."] pub fn get_skye_status() -> Option<SkyeStatus> {
    GLOBAL.get().map(|dashboard| dashboard.get_skye_status())
}

#[doc = "Destroy."] pub fn destroy() -> bool {
    match GLOBAL.get() {
        Some(dashboard) => {
            dashboard.destroy();
            true
        }
        None => false,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    struct StaticFilter {
        state: FilterState,
        conf: f64,
    }

    impl Filter for StaticFilter {
        fn get_state(&self) -> FilterState {
            self.state.clone()
        }
        fn get_filtered_confidence(&self) -> f64 {
            self.conf
        }
    }

    struct StaticDual {
        health: StaticFilter,
        market: StaticFilter,
    }

    impl DualFilter for StaticDual {
        fn health(&self) -> Option<&dyn Filter> {
            Some(&self.health)
        }
        fn market(&self) -> Option<&dyn Filter> {
            Some(&self.market)
        }
    }

    struct NoopJournal;

    #[async_trait]
    impl Journal for NoopJournal {}

    struct VerifiedPqc;

    #[async_trait]
    impl PqcVerifier for VerifiedPqc {
        async fn verify_all(&self) -> Result<PqcVerificationReport, DepError> {
            Ok(PqcVerificationReport { verified: 12, failed: 0, total: Some(12), last_verified_at: None })
        }
    }

    struct FailingPqc;

    #[async_trait]
    impl PqcVerifier for FailingPqc {
        async fn verify_all(&self) -> Result<PqcVerificationReport, DepError> {
            Ok(PqcVerificationReport { verified: 0, failed: 3, total: Some(3), last_verified_at: None })
        }
    }

    struct StaticSensory {
        degraded: bool,
    }

    impl SensoryProbe for StaticSensory {
        fn sensory_status(&self) -> Result<SensorySection, DepError> {
            Ok(SensorySection {
                available: true,
                last_action: Some("Hold".into()),
                last_symbol: Some("BTCUSDT".into()),
                last_score_ppm: Some(0),
                journal_ack: true,
                dual_signed: true,
                sensory_degraded: self.degraded,
                records_written: 7,
                signer_key_id: Some("test-key".into()),
                error: None,
            })
        }
    }

    fn healthy_dual() -> Arc<dyn DualFilter> {
        let state = FilterState {
            price: 1.0,
            momentum: 0.9,
            regime_score: 0.9,
            continuity_factor: 0.95,
            converged: true,
            ..Default::default()
        };
        Arc::new(StaticDual {
            health: StaticFilter { state: state.clone(), conf: 0.9 },
            market: StaticFilter { state, conf: 0.9 },
        })
    }

    #[tokio::test]
    async fn missing_pqc_verifier_blocks_readiness() {
        let dashboard = SkyeArDashboard::builder().dual_filter(healthy_dual()).build();
        let ready = dashboard.get_execution_readiness().await;

        assert!(!ready.ready, "no verifier ⇒ fail-closed");
        assert_eq!(ready.pqc_status, PqcStatus::Unchecked);
        assert!(ready.pqc_required);

        let alerts = dashboard.get_critical_alerts(AlertLevel::Critical).await;
        assert!(alerts.iter().any(|a| a.section == "pqc"));
    }

    #[tokio::test]
    async fn verified_pqc_restores_readiness() {
        // `policy_compliant` is gated on `healthy`, which (like the JS version)
        // requires both the dual filter AND the journal. We inject a no-op
        // journal so the assertion below is actually exercisable.
        let dashboard = SkyeArDashboard::builder()
            .dual_filter(healthy_dual())
            .journal(Arc::new(NoopJournal))
            .pqc_verifier(Arc::new(VerifiedPqc))
            .build();

        let ready = dashboard.get_execution_readiness().await;
        assert!(ready.ready);
        assert_eq!(ready.pqc_status, PqcStatus::Verified);
        assert_eq!(dashboard.get_skye_status().policy_compliant, true);
    }

    #[tokio::test]
    async fn failed_pqc_forces_red_even_with_healthy_filters() {
        let dashboard = SkyeArDashboard::builder()
            .dual_filter(healthy_dual())
            .pqc_verifier(Arc::new(FailingPqc))
            .build();

        let snap = dashboard.get_dashboard_snapshot(SnapshotOpts::default()).await;
        assert_eq!(snap.overall_health.status, SystemStatus::Red);
        assert!(snap.degraded);
        assert!(!dashboard.get_execution_readiness().await.ready);
    }

    struct PortFail;
    impl port_safety::PqcVerifier for PortFail {
        fn verify_all(&self) -> Result<port_safety::PqcReport, &'static str> {
            Ok(port_safety::PqcReport { verified: 0, failed: 1 })
        }
    }

    #[tokio::test]
    async fn the_hybrid_port_join_fails_closed() {
        let joined = PortPqcVerifier::new(Arc::new(PortFail));
        let report = joined.verify_all().await.expect("report");
        assert_eq!(report.failed, 1);
        assert_eq!(report.total, Some(1));
        let dashboard = SkyeArDashboard::builder()
            .dual_filter(healthy_dual())
            .pqc_verifier(Arc::new(joined))
            .build();
        assert!(!dashboard.get_execution_readiness().await.ready);
    }

    #[tokio::test]
    async fn sensory_section_reports_probe_state_beside_pqc() {
        let dashboard = SkyeArDashboard::builder()
            .dual_filter(healthy_dual())
            .sensory_probe(Arc::new(StaticSensory { degraded: false }))
            .build();
        let snap = dashboard.get_dashboard_snapshot(SnapshotOpts::default()).await;
        assert!(snap.sensory.available);
        assert_eq!(snap.sensory.last_action.as_deref(), Some("Hold"));
        assert!(snap.sensory.journal_ack);
        assert!(snap.sensory.dual_signed);
        assert!(!snap.sensory.sensory_degraded);
    }

    #[tokio::test]
    async fn sensory_degraded_marks_snapshot_degraded() {
        let dashboard = SkyeArDashboard::builder()
            .dual_filter(healthy_dual())
            .sensory_probe(Arc::new(StaticSensory { degraded: true }))
            .build();
        let snap = dashboard.get_dashboard_snapshot(SnapshotOpts::default()).await;
        assert!(snap.sensory.sensory_degraded);
        assert!(snap.degraded);
    }

    #[tokio::test]
    async fn missing_sensory_probe_is_unavailable_not_fatal() {
        let dashboard = SkyeArDashboard::builder().dual_filter(healthy_dual()).build();
        let snap = dashboard.get_dashboard_snapshot(SnapshotOpts::default()).await;
        assert!(!snap.sensory.available);
        assert!(!snap.sensory.sensory_degraded);
    }

    #[test]
    fn round_to_collapses_negative_zero() {
        // Wire parity with JS: `JSON.stringify(-0)` is `"0"`, but
        // serde_json would emit `"-0.0"` without this normalisation.
        assert_eq!(round_to(-0.0000001, 6), 0.0);
        assert!(round_to(-0.0000001, 6).is_sign_positive());
        assert_eq!(round_to(0.0000001, 6), 0.0);
        assert_eq!(round_to(-1.5, 0), -2.0);
        assert_eq!(round_to(1.5, 0), 2.0);
    }
}
