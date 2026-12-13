//! Venue- and chain-neutral asset quality filter.
//!
//! Evaluates authority controls, creator reputation, holder concentration, asset age,
//! lifecycle progress, and social presence. All dependencies are injected ports. The
//! filter is fail-closed and uses integer PPM scores instead of floating point.
//!
//! Posture: Accepts or rejects an asset description. skye does not call it. A pass is not a listing on a venue and not a broadcast.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Filter Policy."] pub struct FilterPolicy {
    #[doc = "Enabled."] pub enabled: bool,
    #[doc = "Minimum safety score ppm."] pub minimum_safety_score_ppm: i64,
    #[doc = "Creator threat score ppm."] pub creator_threat_score_ppm: i64,
    #[doc = "Creator negative score ppm."] pub creator_negative_score_ppm: i64,
    #[doc = "Creator trusted score ppm."] pub creator_trusted_score_ppm: i64,
    #[doc = "Creator minimum activity."] pub creator_minimum_activity: u64,
    #[doc = "Creator large holding ppm."] pub creator_large_holding_ppm: i64,
    #[doc = "Top holder concentration ppm."] pub top_holder_concentration_ppm: i64,
    #[doc = "Minimum asset age."] pub minimum_asset_age: Duration,
    #[doc = "Recent creator window."] pub recent_creator_window: Duration,
    #[doc = "Lifecycle bonus threshold ppm."] pub lifecycle_bonus_threshold_ppm: i64,
    #[doc = "History capacity."] pub history_capacity: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for FilterPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            minimum_safety_score_ppm: 500_000,
            creator_threat_score_ppm: -400_000,
            creator_negative_score_ppm: 0,
            creator_trusted_score_ppm: 700_000,
            creator_minimum_activity: 3,
            creator_large_holding_ppm: 100_000,
            top_holder_concentration_ppm: 300_000,
            minimum_asset_age: Duration::from_secs(30),
            recent_creator_window: Duration::from_secs(60 * 60),
            lifecycle_bonus_threshold_ppm: 900_000,
            history_capacity: 512,
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 256,
        }
    }
}
impl FilterPolicy {
    fn validate(mut self) -> Result<Self, FilterError> {
        let rates = [
            self.minimum_safety_score_ppm,
            self.creator_trusted_score_ppm,
            self.creator_large_holding_ppm,
            self.top_holder_concentration_ppm,
            self.lifecycle_bonus_threshold_ppm,
        ];
        if rates.iter().any(|value| !(0..=PPM_SCALE).contains(value))
            || !(-PPM_SCALE..=PPM_SCALE).contains(&self.creator_threat_score_ppm)
            || !(-PPM_SCALE..=PPM_SCALE).contains(&self.creator_negative_score_ppm)
            || self.minimum_asset_age.is_zero()
            || self.recent_creator_window.is_zero()
            || self.journal_timeout.is_zero()
        {
            return Err(FilterError::invalid("invalid asset-quality policy"));
        }
        self.history_capacity = self.history_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Metadata."] Metadata,
    #[doc = "Reputation."] Reputation,
    #[doc = "Persistence."] Persistence,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Filter Error."] pub struct FilterError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl FilterError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for FilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for FilterError {}

#[derive(Clone, Debug)]
#[doc = "Asset Analysis Request."] pub struct AssetAnalysisRequest {
    #[doc = "Operation id."] pub operation_id: String,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Creator id."] pub creator_id: Option<String>,
    #[doc = "Supplied facts."] pub supplied_facts: Option<AssetFacts>,
}
#[derive(Clone, Debug, Default)]
#[doc = "Asset Facts."] pub struct AssetFacts {
    #[doc = "Creator holding ppm."] pub creator_holding_ppm: Option<i64>,
    #[doc = "Top holder concentration ppm."] pub top_holder_concentration_ppm: Option<i64>,
    #[doc = "Created wall ms."] pub created_wall_ms: Option<u64>,
    #[doc = "Lifecycle progress ppm."] pub lifecycle_progress_ppm: Option<i64>,
    #[doc = "Has microblog."] pub has_microblog: bool,
    #[doc = "Has messaging."] pub has_messaging: bool,
    #[doc = "Has website."] pub has_website: bool,
}
#[derive(Clone, Debug)]
#[doc = "Authority Snapshot."] pub struct AuthoritySnapshot {
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Supply atomic."] pub supply_atomic: u128,
    #[doc = "Decimals."] pub decimals: u8,
    #[doc = "Issuance authority active."] pub issuance_authority_active: bool,
    #[doc = "Freeze authority active."] pub freeze_authority_active: bool,
    #[doc = "Issuance authority id."] pub issuance_authority_id: Option<String>,
    #[doc = "Freeze authority id."] pub freeze_authority_id: Option<String>,
}
#[doc = "Contract for asset metadata source."] pub trait AssetMetadataSource: Send + Sync + 'static {
    #[doc = "Authority snapshot."] fn authority_snapshot(&self, asset_id: &str)
        -> Result<Option<AuthoritySnapshot>, FilterError>;
}

#[derive(Clone, Debug)]
#[doc = "Reputation Snapshot."] pub struct ReputationSnapshot {
    #[doc = "Identity id."] pub identity_id: String,
    #[doc = "Score ppm."] pub score_ppm: i64,
    #[doc = "Classification."] pub classification: String,
    #[doc = "Activity count."] pub activity_count: u64,
    #[doc = "Last seen wall ms."] pub last_seen_wall_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Reputation Outcome."] pub struct ReputationOutcome {
    #[doc = "Operation id."] pub operation_id: String,
    #[doc = "Identity id."] pub identity_id: String,
    #[doc = "Asset id."] pub asset_id: String,
    #[doc = "Delta ppm."] pub delta_ppm: i64,
    #[doc = "Success."] pub success: bool,
    #[doc = "Pnl atomic."] pub pnl_atomic: Option<i128>,
    #[doc = "Reason."] pub reason: String,
}
#[doc = "Contract for reputation port."] pub trait ReputationPort: Send + Sync + 'static {
    #[doc = "Snapshot."] fn snapshot(&self, identity_id: &str) -> Result<ReputationSnapshot, FilterError>;
    #[doc = "Record outcome."] fn record_outcome(&self, outcome: &ReputationOutcome) -> Result<(), FilterError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Risk Flag."] pub enum RiskFlag {
    #[doc = "Filter Disabled."] FilterDisabled,
    #[doc = "Asset Not Found."] AssetNotFound,
    #[doc = "Issuance Authority Active."] IssuanceAuthorityActive,
    #[doc = "Freeze Authority Active."] FreezeAuthorityActive,
    #[doc = "Creator Threat."] CreatorThreat,
    #[doc = "Creator Negative Reputation."] CreatorNegativeReputation,
    #[doc = "Creator Low Activity."] CreatorLowActivity,
    #[doc = "Creator Large Holding."] CreatorLargeHolding,
    #[doc = "Holder Concentration."] HolderConcentration,
    #[doc = "Asset Too New."] AssetTooNew,
    #[doc = "Near Lifecycle Transition."] NearLifecycleTransition,
    #[doc = "No Social Presence."] NoSocialPresence,
    #[doc = "Creator New Or Unknown."] CreatorNewOrUnknown,
    #[doc = "Analysis Error."] AnalysisError,
}
#[derive(Clone, Debug)]
#[doc = "Asset Quality Assessment."] pub struct AssetQualityAssessment {
    #[doc = "Safe."] pub safe: bool,
    #[doc = "Score ppm."] pub score_ppm: i64,
    #[doc = "Flags."] pub flags: Vec<RiskFlag>,
    #[doc = "Details."] pub details: BTreeMap<String, String>,
    #[doc = "Latency ms."] pub latency_ms: u64,
}
impl AssetQualityAssessment {
    fn fail_closed(flag: RiskFlag, detail: impl Into<String>, latency: Duration) -> Self {
        let mut details = BTreeMap::new();
        details.insert("error".into(), bounded(detail.into(), 512));
        Self { safe: false, score_ppm: 0, flags: vec![flag], details,
            latency_ms: millis(latency) }
    }
}

#[derive(Clone, Debug, Default)]
#[doc = "Filter Stats."] pub struct FilterStats {
    #[doc = "Total checks."] pub total_checks: u64,
    #[doc = "Safe."] pub safe: u64,
    #[doc = "Flagged."] pub flagged: u64,
    #[doc = "Errors."] pub errors: u64,
    #[doc = "Outcomes recorded."] pub outcomes_recorded: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Enabled."] enabled: bool, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Asset Analyzed."] AssetAnalyzed { #[doc = "Operation id."] operation_id: String, #[doc = "Asset id."] asset_id: String,
        #[doc = "Creator id."] creator_id: Option<String>, #[doc = "Assessment."] assessment: AssetQualityAssessment,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Outcome Recorded."] OutcomeRecorded { #[doc = "Outcome Recorded."] outcome: ReputationOutcome, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: FilterStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), FilterError>;
}

#[derive(Clone, Debug)]
#[doc = "Filter Status."] pub struct FilterStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Enabled."] pub enabled: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Analyzing."] pub analyzing: bool,
    #[doc = "Stats."] pub stats: FilterStats,
    #[doc = "History len."] pub history_len: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}
struct State {
    stats: FilterStats,
    history: VecDeque<AssetQualityAssessment>,
    healthy: bool,
    shutting_down: bool,
    analyzing: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), FilterError>>,
}

#[doc = "Asset Quality Filter."] pub struct AssetQualityFilter {
    metadata: Arc<dyn AssetMetadataSource>,
    reputation: Arc<dyn ReputationPort>,
    journal: Arc<dyn Journal>,
    policy: FilterPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl AssetQualityFilter {
    #[doc = "New."] pub fn new(metadata: Arc<dyn AssetMetadataSource>, reputation: Arc<dyn ReputationPort>,
        journal: Arc<dyn Journal>, policy: FilterPolicy) -> Result<Self, FilterError> {
        let policy = policy.validate()?;
        let filter = Self { metadata, reputation, journal, policy: policy.clone(),
            state: Mutex::new(State { stats: FilterStats::default(),
                history: VecDeque::with_capacity(policy.history_capacity),
                healthy: true, shutting_down: false, analyzing: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started: Instant::now() };
        filter.journal.append(&JournalEvent::Initialized { enabled: filter.policy.enabled,
            wall_ms: unix_ms(), mono_ms: millis(filter.started.elapsed()) },
            filter.policy.journal_timeout)?;
        Ok(filter)
    }

    #[doc = "Analyze."] pub fn analyze(&self, request: &AssetAnalysisRequest)
        -> Result<AssetQualityAssessment, FilterError> {
        self.ensure_running()?;
        validate_request(request, &self.policy)?;
        let started = Instant::now();
        if !self.policy.enabled {
            let assessment = AssetQualityAssessment::fail_closed(
                RiskFlag::FilterDisabled, "asset-quality filter is disabled", started.elapsed());
            return self.finish(request, assessment);
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.analyzing && !state.shutting_down {
                state = self.state_cv.wait(state).map_err(poison)?;
            }
            if state.shutting_down {
                return Err(FilterError::new(ErrorKind::ShuttingDown,
                    "asset-quality filter is shutting down", false));
            }
            state.analyzing = true;
            state.stats.total_checks = state.stats.total_checks.saturating_add(1);
        }
        let _guard = AnalysisGuard { state: &self.state, cv: &self.state_cv };
        let assessment = match self.analyze_inner(request, started) {
            Ok(value) => value,
            Err(error) => {
                {
                    let mut state = self.state.lock().map_err(poison)?;
                    state.stats.errors = state.stats.errors.saturating_add(1);
                }
                AssetQualityAssessment::fail_closed(RiskFlag::AnalysisError,
                    error.to_string(), started.elapsed())
            }
        };
        self.finish(request, assessment)
    }

    fn analyze_inner(&self, request: &AssetAnalysisRequest, started: Instant)
        -> Result<AssetQualityAssessment, FilterError> {
        let mut score = PPM_SCALE;
        let mut flags = Vec::new();
        let mut details = BTreeMap::new();
        match self.metadata.authority_snapshot(&request.asset_id)? {
            None => { flags.push(RiskFlag::AssetNotFound); score -= 1_000_000; }
            Some(snapshot) => {
                if snapshot.issuance_authority_active {
                    flags.push(RiskFlag::IssuanceAuthorityActive); score -= 300_000;
                }
                if snapshot.freeze_authority_active {
                    flags.push(RiskFlag::FreezeAuthorityActive); score -= 400_000;
                }
                details.insert("supply_atomic".into(), snapshot.supply_atomic.to_string());
                details.insert("decimals".into(), snapshot.decimals.to_string());
            }
        }
        let mut creator_activity = None;
        let mut creator_score = None;
        if let Some(creator) = &request.creator_id {
            let snapshot = self.reputation.snapshot(creator)?;
            creator_activity = Some(snapshot.activity_count);
            creator_score = Some(snapshot.score_ppm);
            details.insert("creator_classification".into(), snapshot.classification);
            details.insert("creator_activity".into(), snapshot.activity_count.to_string());
            details.insert("creator_score_ppm".into(), snapshot.score_ppm.to_string());
            if snapshot.score_ppm <= self.policy.creator_threat_score_ppm {
                flags.push(RiskFlag::CreatorThreat); score -= 500_000;
            } else if snapshot.score_ppm < self.policy.creator_negative_score_ppm {
                flags.push(RiskFlag::CreatorNegativeReputation); score -= 200_000;
            } else if snapshot.score_ppm >= self.policy.creator_trusted_score_ppm {
                score += 150_000;
                details.insert("trusted_creator".into(), "true".into());
            }
            if snapshot.activity_count < self.policy.creator_minimum_activity {
                flags.push(RiskFlag::CreatorLowActivity); score -= 100_000;
            }
        }
        if let Some(facts) = &request.supplied_facts {
            validate_facts(facts)?;
            if facts.creator_holding_ppm.unwrap_or(0) > self.policy.creator_large_holding_ppm {
                flags.push(RiskFlag::CreatorLargeHolding); score -= 250_000;
            }
            if facts.top_holder_concentration_ppm.unwrap_or(0)
                > self.policy.top_holder_concentration_ppm {
                flags.push(RiskFlag::HolderConcentration); score -= 200_000;
            }
            if let Some(created) = facts.created_wall_ms {
                let age = unix_ms().saturating_sub(created);
                details.insert("age_ms".into(), age.to_string());
                if age < millis(self.policy.minimum_asset_age) {
                    flags.push(RiskFlag::AssetTooNew); score -= 100_000;
                }
                if age < millis(self.policy.recent_creator_window)
                    && request.creator_id.is_some() && creator_score == Some(0) {
                    flags.push(RiskFlag::CreatorNewOrUnknown); score -= 200_000;
                }
            }
            if facts.lifecycle_progress_ppm.unwrap_or(0)
                > self.policy.lifecycle_bonus_threshold_ppm {
                flags.push(RiskFlag::NearLifecycleTransition); score += 100_000;
            }
            let has_social = facts.has_microblog || facts.has_messaging || facts.has_website;
            details.insert("has_social_presence".into(), has_social.to_string());
            if !has_social { flags.push(RiskFlag::NoSocialPresence); score -= 150_000; }
        }
        if let Some(activity) = creator_activity {
            details.insert("creator_activity_count".into(), activity.to_string());
        }
        score = score.clamp(0, PPM_SCALE);
        Ok(AssetQualityAssessment { safe: score >= self.policy.minimum_safety_score_ppm,
            score_ppm: score, flags, details, latency_ms: millis(started.elapsed()) })
    }

    fn finish(&self, request: &AssetAnalysisRequest,
        assessment: AssetQualityAssessment) -> Result<AssetQualityAssessment, FilterError> {
        self.journal.append(&JournalEvent::AssetAnalyzed {
            operation_id: request.operation_id.clone(), asset_id: request.asset_id.clone(),
            creator_id: request.creator_id.clone(), assessment: assessment.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        let mut state = self.state.lock().map_err(poison)?;
        if assessment.safe { state.stats.safe = state.stats.safe.saturating_add(1); }
        else { state.stats.flagged = state.stats.flagged.saturating_add(1); }
        if state.history.len() == self.policy.history_capacity { state.history.pop_front(); }
        state.history.push_back(assessment.clone());
        Ok(assessment)
    }

    #[doc = "Record outcome."] pub fn record_outcome(&self, operation_id: &str, creator_id: &str,
        asset_id: &str, success: bool, pnl_atomic: Option<i128>) -> Result<(), FilterError> {
        self.ensure_running()?;
        let operation_id = validated(operation_id, self.policy.max_identifier_len)?;
        let creator_id = validated(creator_id, self.policy.max_identifier_len)?;
        let asset_id = validated(asset_id, self.policy.max_identifier_len)?;
        let outcome = ReputationOutcome { operation_id, identity_id: creator_id,
            asset_id, delta_ppm: if success { 100_000 } else { -150_000 }, success,
            pnl_atomic, reason: if success { "asset_profit" } else { "asset_loss" }.into() };
        self.reputation.record_outcome(&outcome)?;
        self.journal.append(&JournalEvent::OutcomeRecorded { outcome,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.stats.outcomes_recorded = state.stats.outcomes_recorded.saturating_add(1);
        }
        Ok(())
    }

    #[doc = "Status."] pub fn status(&self) -> FilterStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        FilterStatus { component: "AssetQualityFilter", version: VERSION,
            healthy: state.healthy && self.policy.enabled && !state.shutting_down,
            enabled: self.policy.enabled, shutting_down: state.shutting_down,
            analyzing: state.analyzing, stats: state.stats.clone(),
            history_len: state.history.len(), uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), FilterError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        while state.analyzing { state = self.state_cv.wait(state).map_err(poison)?; }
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
    fn ensure_running(&self) -> Result<(), FilterError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(FilterError::new(ErrorKind::ShuttingDown,
                "asset-quality filter is shut down", false))
        } else { Ok(()) }
    }
}

struct AnalysisGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for AnalysisGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.analyzing = false;
            self.cv.notify_all();
        }
    }
}
fn validate_request(request: &AssetAnalysisRequest, policy: &FilterPolicy)
    -> Result<(), FilterError> {
    validated(&request.operation_id, policy.max_identifier_len)?;
    validated(&request.asset_id, policy.max_identifier_len)?;
    if let Some(creator) = &request.creator_id { validated(creator, policy.max_identifier_len)?; }
    Ok(())
}
fn validate_facts(facts: &AssetFacts) -> Result<(), FilterError> {
    for value in [facts.creator_holding_ppm, facts.top_holder_concentration_ppm,
        facts.lifecycle_progress_ppm].into_iter().flatten() {
        if !(0..=PPM_SCALE).contains(&value) {
            return Err(FilterError::invalid("supplied asset fact rate is invalid"));
        }
    }
    if facts.created_wall_ms.map(|value| value > unix_ms().saturating_add(300_000))
        .unwrap_or(false) {
        return Err(FilterError::invalid("asset creation timestamp is in the future"));
    }
    Ok(())
}
fn validated(value: &str, max: usize) -> Result<String, FilterError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(FilterError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> FilterError {
    FilterError::new(ErrorKind::Poisoned, "asset-quality-filter lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
