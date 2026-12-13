//! Provider- and chain-neutral competitive intelligence engine.
//!
//! Rewrites `domain/intelligence/CompetitiveIntel.js` into a bounded Rust service.
//! It fingerprints competing participants, profiles auction tips and ingestion
//! latency, detects probable counter-signaling, evaluates venue competition, and
//! learns auction-leader preferences.
//!
//! The hot observation path performs no unbounded growth. Identity maps, discovery
//! candidates, latency samples, tip samples, leaders, and histories all have explicit
//! capacities. Monetary values are atomic native units rather than chain-specific
//! names. Time-dependent eviction uses monotonic time only.
//!
//! Posture: Records rival observations. It does not submit an order and skye does not call it. A bait assessment is not a broadcast.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.0-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Competitive Intel Config."] pub struct CompetitiveIntelConfig {
    #[doc = "Rival capacity."] pub rival_capacity: usize,
    #[doc = "Eviction age."] pub eviction_age: Duration,
    #[doc = "Auto discover enabled."] pub auto_discover_enabled: bool,
    #[doc = "Auto discover threshold."] pub auto_discover_threshold: u32,
    #[doc = "Auto discover window."] pub auto_discover_window: Duration,
    #[doc = "Tip capacity."] pub tip_capacity: usize,
    #[doc = "Latency capacity per rival."] pub latency_capacity_per_rival: usize,
    #[doc = "Leader capacity."] pub leader_capacity: usize,
    #[doc = "Ema alpha ppm."] pub ema_alpha_ppm: i64,
    #[doc = "Bait threshold ppm."] pub bait_threshold_ppm: i64,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for CompetitiveIntelConfig {
    fn default() -> Self {
        Self {
            rival_capacity: 512,
            eviction_age: Duration::from_secs(10 * 60),
            auto_discover_enabled: true,
            auto_discover_threshold: 5,
            auto_discover_window: Duration::from_secs(60),
            tip_capacity: 256,
            latency_capacity_per_rival: 128,
            leader_capacity: 256,
            ema_alpha_ppm: 150_000,
            bait_threshold_ppm: 500_000,
            journal_timeout: Duration::from_secs(2),
            emergency_capacity: 512,
            max_identifier_len: 256,
        }
    }
}
impl CompetitiveIntelConfig {
    fn validate(mut self) -> Result<Self, IntelError> {
        if self.eviction_age.is_zero() || self.auto_discover_window.is_zero()
            || self.auto_discover_threshold == 0
            || !(1..=PPM_SCALE).contains(&self.ema_alpha_ppm)
            || !(0..=PPM_SCALE).contains(&self.bait_threshold_ppm)
            || self.journal_timeout.is_zero()
        {
            return Err(IntelError::invalid("invalid competitive-intelligence configuration"));
        }
        self.rival_capacity = self.rival_capacity.clamp(1, 1_000_000);
        self.tip_capacity = self.tip_capacity.clamp(1, 1_000_000);
        self.latency_capacity_per_rival = self.latency_capacity_per_rival.clamp(1, 100_000);
        self.leader_capacity = self.leader_capacity.clamp(1, 100_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Capacity."] Capacity,
    #[doc = "Arithmetic."] Arithmetic,
    #[doc = "Persistence."] Persistence,
    #[doc = "Conflict."] Conflict,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Poisoned."] Poisoned,
}
#[derive(Clone, Debug)]
#[doc = "Intel Error."] pub struct IntelError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl IntelError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for IntelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for IntelError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Rival Flags."] pub struct RivalFlags(u16);
impl RivalFlags {
    #[doc = "ACTIVE."] pub const ACTIVE: u16 = 0x01;
    #[doc = "AUTO DISCOVERED."] pub const AUTO_DISCOVERED: u16 = 0x02;
    #[doc = "CONFIGURED."] pub const CONFIGURED: u16 = 0x04;
    #[doc = "BLACKLISTED."] pub const BLACKLISTED: u16 = 0x08;
    #[doc = "PREDATORY."] pub const PREDATORY: u16 = 0x10;

    #[doc = "New."] pub fn new(bits: u16) -> Self { Self(bits) }
    #[doc = "Contains."] pub fn contains(self, flag: u16) -> bool { self.0 & flag != 0 }
    #[doc = "Insert."] pub fn insert(&mut self, flag: u16) { self.0 |= flag; }
    #[doc = "Bits."] pub fn bits(self) -> u16 { self.0 }
}

#[derive(Clone, Debug)]
#[doc = "Rival Observation."] pub struct RivalObservation {
    #[doc = "Tip atomic."] pub tip_atomic: u128,
    #[doc = "Sequence."] pub sequence: u64,
    #[doc = "Won."] pub won: bool,
    #[doc = "Latency."] pub latency: Option<Duration>,
}
#[derive(Clone, Debug)]
struct RivalRecord {
    identity: String,
    tip_aggression_ppm: i64,
    bid_count: u64,
    last_seen_sequence: u64,
    last_seen: Instant,
    first_seen: Instant,
    win_rate_ppm: i64,
    average_tip_atomic: u128,
    maximum_tip_atomic: u128,
    escalation_atomic: u128,
    latency_p50_micros: u64,
    latency_p90_micros: u64,
    flags: RivalFlags,
}
#[derive(Clone, Debug)]
#[doc = "Rival Profile."] pub struct RivalProfile {
    #[doc = "Identity."] pub identity: String,
    #[doc = "Tip aggression ppm."] pub tip_aggression_ppm: i64,
    #[doc = "Bid count."] pub bid_count: u64,
    #[doc = "Last seen sequence."] pub last_seen_sequence: u64,
    #[doc = "Age ms."] pub age_ms: u64,
    #[doc = "Idle ms."] pub idle_ms: u64,
    #[doc = "Win rate ppm."] pub win_rate_ppm: i64,
    #[doc = "Average tip atomic."] pub average_tip_atomic: u128,
    #[doc = "Maximum tip atomic."] pub maximum_tip_atomic: u128,
    #[doc = "Escalation atomic."] pub escalation_atomic: u128,
    #[doc = "Latency p50 micros."] pub latency_p50_micros: u64,
    #[doc = "Latency p90 micros."] pub latency_p90_micros: u64,
    #[doc = "Flags."] pub flags: RivalFlags,
}

#[derive(Clone, Debug)]
struct DiscoveryCandidate { count: u32, window_started: Instant, last_seen: Instant }

#[derive(Clone, Debug)]
#[doc = "Auction Status."] pub struct AuctionStatus { #[doc = "Tip atomic."] pub tip_atomic: u128 }
#[derive(Clone, Debug, Default)]
#[doc = "Distribution Stats."] pub struct DistributionStats {
    #[doc = "Median."] pub median: u128,
    #[doc = "P75."] pub p75: u128,
    #[doc = "P90."] pub p90: u128,
    #[doc = "Maximum."] pub maximum: u128,
    #[doc = "Minimum."] pub minimum: u128,
    #[doc = "Count."] pub count: usize,
}

#[derive(Clone, Debug)]
#[doc = "Bait Signal."] pub struct BaitSignal {
    #[doc = "Signer."] pub signer: Option<String>,
    #[doc = "Slippage bps."] pub slippage_bps: Option<u16>,
    #[doc = "Amount atomic."] pub amount_atomic: Option<u128>,
    #[doc = "Self transfer."] pub self_transfer: bool,
    #[doc = "Markers."] pub markers: Vec<String>,
}
#[derive(Clone, Debug)]
#[doc = "Bait Assessment."] pub struct BaitAssessment {
    #[doc = "Probable bait."] pub probable_bait: bool,
    #[doc = "Confidence ppm."] pub confidence_ppm: i64,
    #[doc = "Reasons."] pub reasons: Vec<&'static str>,
}

#[derive(Clone, Debug)]
#[doc = "Pending Order."] pub struct PendingOrder {
    #[doc = "Venue id."] pub venue_id: String,
    #[doc = "Sequence."] pub sequence: u64,
    #[doc = "Amount atomic."] pub amount_atomic: u128,
    #[doc = "Tip atomic."] pub tip_atomic: u128,
    #[doc = "Signer."] pub signer: Option<String>,
}
#[doc = "Contract for competition source."] pub trait CompetitionSource: Send + Sync + 'static {
    #[doc = "Orders for venue."] fn orders_for_venue(&self, venue_id: &str, sequence: u64, limit: usize)
        -> Result<Vec<PendingOrder>, IntelError>;
}
#[derive(Clone, Debug, Default)]
#[doc = "Competition Assessment."] pub struct CompetitionAssessment {
    #[doc = "Competitor count."] pub competitor_count: usize,
    #[doc = "Total volume atomic."] pub total_volume_atomic: u128,
    #[doc = "Maximum tip atomic."] pub maximum_tip_atomic: u128,
    #[doc = "Rival signers."] pub rival_signers: Vec<String>,
}

#[derive(Clone, Debug)]
#[doc = "Leader Observation."] pub struct LeaderObservation {
    #[doc = "Average tip atomic."] pub average_tip_atomic: u128,
    #[doc = "Transaction count."] pub transaction_count: u64,
    #[doc = "Sequence."] pub sequence: u64,
}
#[derive(Clone, Debug)]
struct LeaderRecord {
    average_tip_atomic: u128,
    average_transaction_count_ppm: i64,
    tip_priority_ppm: i64,
    last_sequence: u64,
    observations: u64,
    last_seen: Instant,
}
#[derive(Clone, Debug)]
#[doc = "Leader Preference."] pub struct LeaderPreference {
    #[doc = "Leader identity."] pub leader_identity: String,
    #[doc = "Average tip atomic."] pub average_tip_atomic: u128,
    #[doc = "Average transaction count ppm."] pub average_transaction_count_ppm: i64,
    #[doc = "Tip priority ppm."] pub tip_priority_ppm: i64,
    #[doc = "Last sequence."] pub last_sequence: u64,
    #[doc = "Observations."] pub observations: u64,
}

#[derive(Clone, Debug, Default)]
#[doc = "Intel Counters."] pub struct IntelCounters {
    #[doc = "Rivals created."] pub rivals_created: u64,
    #[doc = "Rivals evicted."] pub rivals_evicted: u64,
    #[doc = "Rivals auto discovered."] pub rivals_auto_discovered: u64,
    #[doc = "Tips recorded."] pub tips_recorded: u64,
    #[doc = "Latency samples."] pub latency_samples: u64,
    #[doc = "Bait detected."] pub bait_detected: u64,
    #[doc = "Competition queries."] pub competition_queries: u64,
    #[doc = "Leader predictions."] pub leader_predictions: u64,
    #[doc = "Observations."] pub observations: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Rival capacity."] rival_capacity: usize, #[doc = "Configured rivals."] configured_rivals: usize,
        #[doc = "Eviction age ms."] eviction_age_ms: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Rival Discovered."] RivalDiscovered { #[doc = "Identity."] identity: String, #[doc = "Frequency."] frequency: u32, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Rival Blacklisted."] RivalBlacklisted { #[doc = "Identity."] identity: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Rival Evicted."] RivalEvicted { #[doc = "Identity."] identity: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Rivals."] rivals: usize, #[doc = "Leaders."] leaders: usize, #[doc = "Counters."] counters: IntelCounters,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), IntelError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration)
        -> Result<(), IntelError>;
}

#[derive(Clone, Debug)]
#[doc = "Competitive Intel Status."] pub struct CompetitiveIntelStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Rivals."] pub rivals: usize,
    #[doc = "Configured rivals."] pub configured_rivals: usize,
    #[doc = "Blacklisted rivals."] pub blacklisted_rivals: usize,
    #[doc = "Leaders."] pub leaders: usize,
    #[doc = "Discovery candidates."] pub discovery_candidates: usize,
    #[doc = "Tip samples."] pub tip_samples: usize,
    #[doc = "Counters."] pub counters: IntelCounters,
    #[doc = "Emergency depth."] pub emergency_depth: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    rivals: Vec<Option<RivalRecord>>,
    rival_index: HashMap<String, usize>,
    free_slots: Vec<usize>,
    discovery: HashMap<String, DiscoveryCandidate>,
    tips: VecDeque<u128>,
    latency: HashMap<String, VecDeque<u64>>,
    leaders: HashMap<String, LeaderRecord>,
    counters: IntelCounters,
    emergency: VecDeque<JournalEvent>,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    flush_result: Option<Result<(), IntelError>>,
}

#[doc = "Competitive Intelligence."] pub struct CompetitiveIntelligence<J: Journal> {
    journal: Arc<J>,
    competition_source: Option<Arc<dyn CompetitionSource>>,
    config: CompetitiveIntelConfig,
    state: Mutex<State>,
    flush_cv: Condvar,
    started: Instant,
}
impl<J: Journal> CompetitiveIntelligence<J> {
    #[doc = "New."] pub fn new(journal: Arc<J>, competition_source: Option<Arc<dyn CompetitionSource>>,
        config: CompetitiveIntelConfig, configured_rivals: Vec<String>)
        -> Result<Self, IntelError> {
        let config = config.validate()?;
        let mut state = State {
            rivals: vec![None; config.rival_capacity],
            rival_index: HashMap::with_capacity(config.rival_capacity),
            free_slots: (0..config.rival_capacity).rev().collect(),
            discovery: HashMap::new(),
            tips: VecDeque::with_capacity(config.tip_capacity),
            latency: HashMap::new(),
            leaders: HashMap::with_capacity(config.leader_capacity),
            counters: IntelCounters::default(),
            emergency: VecDeque::new(),
            healthy: true,
            shutting_down: false,
            flush_in_progress: false,
            flushed: false,
            flush_result: None,
        };
        for identity in configured_rivals {
            let identity = validated(&identity, config.max_identifier_len)?;
            ensure_rival(&mut state, &config, identity,
                RivalFlags::new(RivalFlags::CONFIGURED))?;
        }
        let engine = Self { journal, competition_source, config,
            state: Mutex::new(state), flush_cv: Condvar::new(),
            started: Instant::now() };
        let configured = engine.state.lock().map_err(poison)?.rival_index.len();
        engine.journal_first(JournalEvent::Initialized {
            rival_capacity: engine.config.rival_capacity,
            configured_rivals: configured,
            eviction_age_ms: millis(engine.config.eviction_age),
            wall_ms: unix_ms(), mono_ms: millis(engine.started.elapsed()) })?;
        Ok(engine)
    }

    #[doc = "Update rival."] pub fn update_rival(&self, identity: &str, observation: RivalObservation)
        -> Result<(), IntelError> {
        self.ensure_running()?;
        let identity = validated(identity, self.config.max_identifier_len)?;
        let mut state = self.state.lock().map_err(poison)?;
        let index = ensure_rival(&mut state, &self.config, identity.clone(),
            RivalFlags::new(RivalFlags::AUTO_DISCOVERED))?;
        let alpha = self.config.ema_alpha_ppm;
        let previous_average = state.rivals[index].as_ref().map(|r| r.average_tip_atomic).unwrap_or(0);
        if let Some(record) = state.rivals[index].as_mut() {
            record.bid_count = record.bid_count.checked_add(1).ok_or_else(||
                IntelError::new(ErrorKind::Arithmetic, "bid counter overflow", false))?;
            record.last_seen = Instant::now();
            record.last_seen_sequence = record.last_seen_sequence.max(observation.sequence);
            record.win_rate_ppm = ema_i64(record.win_rate_ppm,
                if observation.won { PPM_SCALE } else { 0 }, alpha)?;
            if observation.tip_atomic > 0 {
                record.average_tip_atomic = if record.average_tip_atomic == 0 {
                    observation.tip_atomic
                } else { ema_u128(record.average_tip_atomic, observation.tip_atomic, alpha)? };
                record.maximum_tip_atomic = record.maximum_tip_atomic.max(observation.tip_atomic);
                if previous_average > 0 && observation.tip_atomic > previous_average {
                    let escalation = observation.tip_atomic - previous_average;
                    record.escalation_atomic = ema_u128(record.escalation_atomic, escalation, alpha)?;
                    record.tip_aggression_ppm = ratio_ppm(escalation,
                        previous_average.max(1)).min(PPM_SCALE);
                }
            }
        }
        if let Some(latency) = observation.latency {
            profile_latency(&mut state, &self.config, &identity, latency)?;
        }
        state.counters.observations = state.counters.observations.saturating_add(1);
        Ok(())
    }

    #[doc = "Process signer."] pub fn process_signer(&self, identity: &str, sequence: u64)
        -> Result<bool, IntelError> {
        self.ensure_running()?;
        let identity = validated(identity, self.config.max_identifier_len)?;
        let mut discovered = None;
        {
            let mut state = self.state.lock().map_err(poison)?;
            if let Some(index) = state.rival_index.get(&identity).copied() {
                if let Some(record) = state.rivals[index].as_mut() {
                    record.last_seen = Instant::now();
                    record.last_seen_sequence = record.last_seen_sequence.max(sequence);
                    record.bid_count = record.bid_count.saturating_add(1);
                }
                return Ok(false);
            }
            if !self.config.auto_discover_enabled { return Ok(false); }
            if state.discovery.len() >= self.config.rival_capacity.saturating_mul(4) {
                evict_oldest_discovery(&mut state);
            }
            let entry = state.discovery.entry(identity.clone()).or_insert(DiscoveryCandidate {
                count: 0, window_started: Instant::now(), last_seen: Instant::now() });
            if entry.window_started.elapsed() > self.config.auto_discover_window {
                entry.count = 0;
                entry.window_started = Instant::now();
            }
            entry.count = entry.count.saturating_add(1);
            entry.last_seen = Instant::now();
            if entry.count >= self.config.auto_discover_threshold {
                let frequency = entry.count;
                state.discovery.remove(&identity);
                ensure_rival(&mut state, &self.config, identity.clone(),
                    RivalFlags::new(RivalFlags::AUTO_DISCOVERED))?;
                state.counters.rivals_auto_discovered =
                    state.counters.rivals_auto_discovered.saturating_add(1);
                discovered = Some(frequency);
            }
        }
        if let Some(frequency) = discovered {
            self.journal_first(JournalEvent::RivalDiscovered { identity,
                frequency, wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
            Ok(true)
        } else { Ok(false) }
    }

    #[doc = "Rival profile."] pub fn rival_profile(&self, identity: &str) -> Option<RivalProfile> {
        let state = self.state.lock().ok()?;
        let index = *state.rival_index.get(identity)?;
        state.rivals[index].as_ref().map(profile_from)
    }

    #[doc = "Rival profiles."] pub fn rival_profiles(&self) -> Vec<RivalProfile> {
        let Ok(state) = self.state.lock() else { return Vec::new(); };
        state.rivals.iter().filter_map(|record| record.as_ref())
            .filter(|record| record.flags.contains(RivalFlags::ACTIVE)
                && !record.flags.contains(RivalFlags::BLACKLISTED))
            .map(profile_from).collect()
    }

    #[doc = "Top rivals by aggression."] pub fn top_rivals_by_aggression(&self, limit: usize) -> Vec<RivalProfile> {
        let mut profiles = self.rival_profiles();
        profiles.sort_by(|left, right| right.tip_aggression_ppm
            .cmp(&left.tip_aggression_ppm)
            .then_with(|| right.bid_count.cmp(&left.bid_count))
            .then_with(|| left.identity.cmp(&right.identity)));
        profiles.truncate(limit.min(self.config.rival_capacity));
        profiles
    }

    #[doc = "Blacklist rival."] pub fn blacklist_rival(&self, identity: &str) -> Result<bool, IntelError> {
        self.ensure_running()?;
        let identity = validated(identity, self.config.max_identifier_len)?;
        let changed = {
            let mut state = self.state.lock().map_err(poison)?;
            let Some(index) = state.rival_index.get(&identity).copied() else { return Ok(false); };
            let record = state.rivals[index].as_mut().ok_or_else(||
                IntelError::new(ErrorKind::Conflict, "rival index is inconsistent", false))?;
            let changed = !record.flags.contains(RivalFlags::BLACKLISTED);
            record.flags.insert(RivalFlags::BLACKLISTED);
            changed
        };
        if changed {
            self.journal_first(JournalEvent::RivalBlacklisted { identity,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        }
        Ok(changed)
    }

    #[doc = "Evict stale."] pub fn evict_stale(&self) -> Result<usize, IntelError> {
        self.ensure_running()?;
        let evicted = {
            let mut state = self.state.lock().map_err(poison)?;
            let identities: Vec<String> = state.rival_index.iter().filter_map(|(identity, index)| {
                let record = state.rivals[*index].as_ref()?;
                (!record.flags.contains(RivalFlags::CONFIGURED)
                    && !record.flags.contains(RivalFlags::BLACKLISTED)
                    && record.last_seen.elapsed() > self.config.eviction_age)
                    .then(|| identity.clone())
            }).collect();
            for identity in &identities { evict_rival(&mut state, identity); }
            identities
        };
        for identity in &evicted {
            self.journal_first(JournalEvent::RivalEvicted { identity: identity.clone(),
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })?;
        }
        Ok(evicted.len())
    }

    #[doc = "Record tip."] pub fn record_tip(&self, tip_atomic: u128) -> Result<bool, IntelError> {
        self.ensure_running()?;
        if tip_atomic == 0 { return Ok(false); }
        let mut state = self.state.lock().map_err(poison)?;
        push_bounded(&mut state.tips, tip_atomic, self.config.tip_capacity);
        state.counters.tips_recorded = state.counters.tips_recorded.saturating_add(1);
        Ok(true)
    }

    #[doc = "Parse auction statuses."] pub fn parse_auction_statuses(&self, statuses: &[AuctionStatus])
        -> Result<usize, IntelError> {
        let mut accepted = 0usize;
        for status in statuses {
            if self.record_tip(status.tip_atomic)? { accepted = accepted.saturating_add(1); }
        }
        Ok(accepted)
    }

    #[doc = "Tip stats."] pub fn tip_stats(&self) -> DistributionStats {
        let values = self.state.lock().map(|state| state.tips.iter().copied().collect())
            .unwrap_or_default();
        distribution(values)
    }

    #[doc = "Profile ingestion delta."] pub fn profile_ingestion_delta(&self, identity: &str, our_micros: u64,
        rival_micros: u64) -> Result<(), IntelError> {
        self.ensure_running()?;
        let identity = validated(identity, self.config.max_identifier_len)?;
        let delta = our_micros.abs_diff(rival_micros);
        let mut state = self.state.lock().map_err(poison)?;
        if !state.rival_index.contains_key(&identity) {
            return Err(IntelError::new(ErrorKind::Conflict, "rival is not tracked", false));
        }
        profile_latency(&mut state, &self.config, &identity,
            Duration::from_micros(delta))
    }

    #[doc = "Detect bait."] pub fn detect_bait(&self, signal: &BaitSignal) -> BaitAssessment {
        let known_rival = signal.signer.as_ref().map(|identity|
            self.state.lock().map(|state| state.rival_index.contains_key(identity))
                .unwrap_or(false)).unwrap_or(false);
        let mut score = 0i64;
        let mut reasons = Vec::new();
        if known_rival { score += 300_000; reasons.push("known_rival"); }
        if signal.slippage_bps.unwrap_or(0) > 500 {
            score += 250_000; reasons.push("extreme_slippage");
        }
        if signal.self_transfer || signal.amount_atomic == Some(0) {
            score += 250_000; reasons.push("zero_value_or_self_transfer");
        }
        if signal.markers.iter().any(|marker| {
            let marker = marker.to_ascii_lowercase();
            marker.contains("simulation") || marker.contains("dry_run")
        }) {
            score += 200_000; reasons.push("simulation_marker");
        }
        let score = score.min(PPM_SCALE);
        let probable_bait = score >= self.config.bait_threshold_ppm;
        if probable_bait {
            if let Ok(mut state) = self.state.lock() {
                state.counters.bait_detected = state.counters.bait_detected.saturating_add(1);
            }
        }
        BaitAssessment { probable_bait, confidence_ppm: score, reasons }
    }

    #[doc = "Evaluate competition."] pub fn evaluate_competition(&self, venue_id: &str, sequence: u64,
        limit: usize) -> Result<CompetitionAssessment, IntelError> {
        self.ensure_running()?;
        let venue_id = validated(venue_id, self.config.max_identifier_len)?;
        let Some(source) = &self.competition_source else {
            return Ok(CompetitionAssessment::default());
        };
        let orders = source.orders_for_venue(&venue_id, sequence,
            limit.clamp(1, 100_000))?;
        let state = self.state.lock().map_err(poison)?;
        let mut result = CompetitionAssessment::default();
        let mut rivals = HashSet::new();
        for order in orders.into_iter().filter(|order|
            order.venue_id == venue_id && order.sequence == sequence) {
            result.competitor_count = result.competitor_count.saturating_add(1);
            result.total_volume_atomic = result.total_volume_atomic
                .checked_add(order.amount_atomic).ok_or_else(|| IntelError::new(
                    ErrorKind::Arithmetic, "competition volume overflow", false))?;
            result.maximum_tip_atomic = result.maximum_tip_atomic.max(order.tip_atomic);
            if let Some(signer) = order.signer {
                if state.rival_index.contains_key(&signer) && rivals.insert(signer.clone()) {
                    result.rival_signers.push(signer);
                }
            }
        }
        drop(state);
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.counters.competition_queries =
                state.counters.competition_queries.saturating_add(1);
        }
        Ok(result)
    }

    #[doc = "Record leader observation."] pub fn record_leader_observation(&self, identity: &str,
        observation: LeaderObservation) -> Result<(), IntelError> {
        self.ensure_running()?;
        let identity = validated(identity, self.config.max_identifier_len)?;
        let median_tip = self.tip_stats().median;
        let mut state = self.state.lock().map_err(poison)?;
        if !state.leaders.contains_key(&identity)
            && state.leaders.len() >= self.config.leader_capacity {
            if let Some(oldest) = state.leaders.iter()
                .min_by_key(|(_, value)| value.last_seen)
                .map(|(key, _)| key.clone()) {
                state.leaders.remove(&oldest);
            }
        }
        let leader = state.leaders.entry(identity).or_insert(LeaderRecord {
            average_tip_atomic: 0,
            average_transaction_count_ppm: 0,
            tip_priority_ppm: 500_000,
            last_sequence: 0,
            observations: 0,
            last_seen: Instant::now(),
        });
        leader.observations = leader.observations.saturating_add(1);
        leader.last_sequence = leader.last_sequence.max(observation.sequence);
        leader.last_seen = Instant::now();
        leader.average_tip_atomic = ema_u128(leader.average_tip_atomic,
            observation.average_tip_atomic, self.config.ema_alpha_ppm)?;
        let tx_scaled = i64::try_from(observation.transaction_count.min(i64::MAX as u64))
            .unwrap_or(i64::MAX).saturating_mul(PPM_SCALE);
        leader.average_transaction_count_ppm = ema_i64(
            leader.average_transaction_count_ppm, tx_scaled,
            self.config.ema_alpha_ppm)?;
        if median_tip > 0 {
            leader.tip_priority_ppm = ratio_ppm(leader.average_tip_atomic, median_tip)
                .clamp(0, PPM_SCALE);
        }
        Ok(())
    }

    #[doc = "Leader preference."] pub fn leader_preference(&self, identity: &str) -> Option<LeaderPreference> {
        let mut state = self.state.lock().ok()?;
        let record = state.leaders.get(identity)?.clone();
        state.counters.leader_predictions = state.counters.leader_predictions.saturating_add(1);
        Some(LeaderPreference { leader_identity: identity.to_owned(),
            average_tip_atomic: record.average_tip_atomic,
            average_transaction_count_ppm: record.average_transaction_count_ppm,
            tip_priority_ppm: record.tip_priority_ppm,
            last_sequence: record.last_sequence,
            observations: record.observations })
    }

    #[doc = "Status."] pub fn status(&self) -> CompetitiveIntelStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        CompetitiveIntelStatus {
            component: "CompetitiveIntelligence",
            version: VERSION,
            healthy: state.healthy && !state.shutting_down,
            shutting_down: state.shutting_down,
            rivals: state.rival_index.len(),
            configured_rivals: state.rivals.iter().flatten()
                .filter(|record| record.flags.contains(RivalFlags::CONFIGURED)).count(),
            blacklisted_rivals: state.rivals.iter().flatten()
                .filter(|record| record.flags.contains(RivalFlags::BLACKLISTED)).count(),
            leaders: state.leaders.len(),
            discovery_candidates: state.discovery.len(),
            tip_samples: state.tips.len(),
            counters: state.counters.clone(),
            emergency_depth: state.emergency.len(),
            uptime_ms: millis(self.started.elapsed()),
            wall_ms: unix_ms(),
        }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), IntelError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true;
        state.flush_in_progress = true;
        let batch: Vec<_> = state.emergency.iter().cloned().collect();
        let rivals = state.rival_index.len();
        let leaders = state.leaders.len();
        let counters = state.counters.clone();
        drop(state);
        let result = if batch.is_empty() { Ok(()) } else {
            self.journal.persist_emergency_atomic(&batch, self.config.journal_timeout)
        }.and_then(|_| self.journal.log(&JournalEvent::Flushed {
            rivals, leaders, counters, wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.config.journal_timeout));
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.emergency.clear(); state.flushed = true; }
        else { state.healthy = false; }
        state.flush_result = Some(result.clone());
        self.flush_cv.notify_all();
        result
    }

    fn journal_first(&self, event: JournalEvent) -> Result<(), IntelError> {
        match self.journal.log(&event, self.config.journal_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(IntelError::new(ErrorKind::Capacity,
                        "emergency journal full; operation blocked", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
    fn ensure_running(&self) -> Result<(), IntelError> {
        if self.state.lock().map_err(poison)?.shutting_down {
            Err(IntelError::new(ErrorKind::ShuttingDown,
                "competitive intelligence is shut down", false))
        } else { Ok(()) }
    }
}

fn ensure_rival(state: &mut State, config: &CompetitiveIntelConfig,
    identity: String, flags: RivalFlags) -> Result<usize, IntelError> {
    if let Some(index) = state.rival_index.get(&identity).copied() { return Ok(index); }
    if state.free_slots.is_empty() {
        let candidate = state.rivals.iter().enumerate().filter_map(|(index, record)| {
            let record = record.as_ref()?;
            (!record.flags.contains(RivalFlags::CONFIGURED))
                .then_some((index, record.last_seen))
        }).min_by_key(|(_, last_seen)| *last_seen).map(|(index, _)| index);
        let Some(index) = candidate else {
            return Err(IntelError::new(ErrorKind::Capacity,
                "rival capacity is reserved by configured identities", false));
        };
        if let Some(old) = state.rivals[index].take() {
            state.rival_index.remove(&old.identity);
            state.latency.remove(&old.identity);
            state.counters.rivals_evicted = state.counters.rivals_evicted.saturating_add(1);
        }
        state.free_slots.push(index);
    }
    let index = state.free_slots.pop().ok_or_else(|| IntelError::new(
        ErrorKind::Capacity, "no rival slot available", false))?;
    let now = Instant::now();
    let mut flags = flags;
    flags.insert(RivalFlags::ACTIVE);
    state.rivals[index] = Some(RivalRecord { identity: identity.clone(),
        tip_aggression_ppm: 0, bid_count: 0, last_seen_sequence: 0,
        last_seen: now, first_seen: now, win_rate_ppm: 500_000,
        average_tip_atomic: 0, maximum_tip_atomic: 0, escalation_atomic: 0,
        latency_p50_micros: 0, latency_p90_micros: 0, flags });
    state.rival_index.insert(identity, index);
    state.counters.rivals_created = state.counters.rivals_created.saturating_add(1);
    debug_assert!(state.rival_index.len() <= config.rival_capacity);
    Ok(index)
}
fn evict_rival(state: &mut State, identity: &str) -> bool {
    let Some(index) = state.rival_index.remove(identity) else { return false; };
    state.rivals[index] = None;
    state.free_slots.push(index);
    state.latency.remove(identity);
    state.counters.rivals_evicted = state.counters.rivals_evicted.saturating_add(1);
    true
}
fn evict_oldest_discovery(state: &mut State) {
    if let Some(oldest) = state.discovery.iter().min_by_key(|(_, value)| value.last_seen)
        .map(|(key, _)| key.clone()) {
        state.discovery.remove(&oldest);
    }
}
fn profile_latency(state: &mut State, config: &CompetitiveIntelConfig, identity: &str,
    latency: Duration) -> Result<(), IntelError> {
    let micros = u64::try_from(latency.as_micros()).unwrap_or(u64::MAX);
    let ring = state.latency.entry(identity.to_owned()).or_default();
    push_bounded(ring, micros, config.latency_capacity_per_rival);
    let mut sorted: Vec<u64> = ring.iter().copied().collect();
    sorted.sort_unstable();
    let p50 = percentile(&sorted, 50);
    let p90 = percentile(&sorted, 90);
    if let Some(index) = state.rival_index.get(identity).copied() {
        if let Some(record) = state.rivals[index].as_mut() {
            record.latency_p50_micros = p50;
            record.latency_p90_micros = p90;
        }
    }
    state.counters.latency_samples = state.counters.latency_samples.saturating_add(1);
    Ok(())
}
fn profile_from(record: &RivalRecord) -> RivalProfile {
    RivalProfile { identity: record.identity.clone(),
        tip_aggression_ppm: record.tip_aggression_ppm,
        bid_count: record.bid_count, last_seen_sequence: record.last_seen_sequence,
        age_ms: millis(record.first_seen.elapsed()), idle_ms: millis(record.last_seen.elapsed()),
        win_rate_ppm: record.win_rate_ppm,
        average_tip_atomic: record.average_tip_atomic,
        maximum_tip_atomic: record.maximum_tip_atomic,
        escalation_atomic: record.escalation_atomic,
        latency_p50_micros: record.latency_p50_micros,
        latency_p90_micros: record.latency_p90_micros,
        flags: record.flags }
}
fn distribution(mut values: Vec<u128>) -> DistributionStats {
    if values.is_empty() { return DistributionStats::default(); }
    values.sort_unstable();
    DistributionStats { median: percentile(&values, 50), p75: percentile(&values, 75),
        p90: percentile(&values, 90), maximum: *values.last().unwrap_or(&0),
        minimum: *values.first().unwrap_or(&0), count: values.len() }
}
fn percentile<T: Copy + Default>(sorted: &[T], percentile: usize) -> T {
    if sorted.is_empty() { return T::default(); }
    let index = ((sorted.len() - 1) * percentile.min(100)) / 100;
    sorted[index]
}
fn push_bounded<T>(queue: &mut VecDeque<T>, value: T, capacity: usize) {
    if queue.len() == capacity { queue.pop_front(); }
    queue.push_back(value);
}
fn ema_i64(current: i64, observed: i64, alpha_ppm: i64) -> Result<i64, IntelError> {
    let left = i128::from(current).checked_mul(i128::from(PPM_SCALE - alpha_ppm));
    let right = i128::from(observed).checked_mul(i128::from(alpha_ppm));
    let value = left.and_then(|left| right.and_then(|right| left.checked_add(right)))
        .ok_or_else(|| IntelError::new(ErrorKind::Arithmetic, "EMA overflow", false))?;
    i64::try_from(value / i128::from(PPM_SCALE)).map_err(|_| IntelError::new(
        ErrorKind::Arithmetic, "EMA output overflow", false))
}
fn ema_u128(current: u128, observed: u128, alpha_ppm: i64) -> Result<u128, IntelError> {
    if current == 0 { return Ok(observed); }
    let alpha = u128::try_from(alpha_ppm).map_err(|_| IntelError::invalid("negative EMA alpha"))?;
    current.checked_mul((PPM_SCALE as u128).saturating_sub(alpha))
        .and_then(|left| observed.checked_mul(alpha)
            .and_then(|right| left.checked_add(right)))
        .map(|value| value / PPM_SCALE as u128)
        .ok_or_else(|| IntelError::new(ErrorKind::Arithmetic, "atomic EMA overflow", false))
}
fn ratio_ppm(numerator: u128, denominator: u128) -> i64 {
    if denominator == 0 { return 0; }
    let value = numerator.saturating_mul(PPM_SCALE as u128) / denominator;
    i64::try_from(value.min(i64::MAX as u128)).unwrap_or(i64::MAX)
}
fn validated(value: &str, max: usize) -> Result<String, IntelError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(IntelError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> IntelError {
    IntelError::new(ErrorKind::Poisoned, "competitive-intelligence lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
