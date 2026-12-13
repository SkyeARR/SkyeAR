//! Hardened Rust rewrite of `mev_protection.js` v11.2 from `mev_e.docx`.
//!
//! Intended behavior
//! -----------------
//! Protects a signed trade submission with randomized timing, bounded priority
//! tips, balance checks, retry/deadline policy, per-mint anomaly detection, and
//! escalating cooldowns. Submission attempts and terminal outcomes are persisted
//! through an injected atomic event store. Statistics and recent outcomes remain
//! bounded, observable, and safe to read concurrently.
//!
//! Runtime characteristics
//! -----------------------
//! Each trade uses O(R) provider calls for R bounded retries and O(1) local state
//! updates. Welford anomaly detection is O(1). Summary generation is O(B), where
//! B is the bounded recent-bundle ring. Memory is O(M + B), where M is capped by
//! `max_mints`. Provider and persistence latency are implementation-dependent.
//!
//! Hardening corrections
//! ---------------------
//! A successful submission is no longer counted as landed before confirmation.
//! Failed attempts cannot silently return `None`; they return typed errors. Balance
//! lookup failures remain errors rather than becoming a false zero balance. Each
//! attempt has a deadline, retries are limited to retryable failures, cooldown is
//! based on the detection instant, anomaly baselines are updated only after testing
//! the current observation, mint/action/IDs are validated and bounded, counters use
//! saturating arithmetic, state capacity is bounded, event names are collision-free,
//! and shutdown is terminal and idempotent.
//!
//! Posture: Can delay and tip a signed submission when a caller wires a submitter. skye does not call it. It does not mint AuthorizedPlan. A tip is not a hybrid signature.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "11.2-rust";

#[derive(Clone, Debug)]
#[doc = "Mev Config."] pub struct MevConfig {
    #[doc = "Base tip units."] pub base_tip_units: u128,
    #[doc = "Max tip multiplier pct."] pub max_tip_multiplier_pct: u128,
    #[doc = "Fat tip multiplier pct."] pub fat_tip_multiplier_pct: u128,
    #[doc = "Fat tip probability pct."] pub fat_tip_probability_pct: u8,
    #[doc = "Min jitter."] pub min_jitter: Duration,
    #[doc = "Max jitter."] pub max_jitter: Duration,
    #[doc = "Max bundle retries."] pub max_bundle_retries: u8,
    #[doc = "Retry base."] pub retry_base: Duration,
    #[doc = "Bundle timeout."] pub bundle_timeout: Duration,
    #[doc = "Anomaly sigma milli."] pub anomaly_sigma_milli: i128,
    #[doc = "Min anomaly samples."] pub min_anomaly_samples: u64,
    #[doc = "Cooldown base."] pub cooldown_base: Duration,
    #[doc = "Cooldown max."] pub cooldown_max: Duration,
    #[doc = "New mint protection bps."] pub new_mint_protection_bps: i128,
    #[doc = "Recent bundle capacity."] pub recent_bundle_capacity: usize,
    #[doc = "Max mints."] pub max_mints: usize,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for MevConfig {
    fn default() -> Self {
        Self {
            base_tip_units: 300_000,
            max_tip_multiplier_pct: 250,
            fat_tip_multiplier_pct: 500,
            fat_tip_probability_pct: 12,
            min_jitter: Duration::from_millis(80),
            max_jitter: Duration::from_millis(950),
            max_bundle_retries: 3,
            retry_base: Duration::from_millis(500),
            bundle_timeout: Duration::from_secs(10),
            anomaly_sigma_milli: 3_000,
            min_anomaly_samples: 12,
            cooldown_base: Duration::from_secs(60),
            cooldown_max: Duration::from_secs(600),
            new_mint_protection_bps: 150,
            recent_bundle_capacity: 32,
            max_mints: 100_000,
            max_identifier_len: 128,
        }
    }
}
impl MevConfig {
    fn validate(mut self) -> Result<Self, MevError> {
        if self.base_tip_units == 0 || self.max_tip_multiplier_pct == 0
            || self.fat_tip_multiplier_pct < self.max_tip_multiplier_pct
            || self.fat_tip_probability_pct > 100
        { return Err(MevError::invalid("invalid tip configuration")); }
        if self.min_jitter > self.max_jitter || self.bundle_timeout.is_zero()
            || self.cooldown_base.is_zero() || self.cooldown_max < self.cooldown_base
        { return Err(MevError::invalid("invalid duration configuration")); }
        self.max_bundle_retries = self.max_bundle_retries.clamp(1, 10);
        self.recent_bundle_capacity = self.recent_bundle_capacity.clamp(1, 1_024);
        self.max_mints = self.max_mints.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 1_024);
        if self.anomaly_sigma_milli <= 0 || self.min_anomaly_samples < 2
            || self.new_mint_protection_bps < 0
        { return Err(MevError::invalid("invalid anomaly configuration")); }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Trade Error Code."] pub enum TradeErrorCode {
    #[doc = "Slippage Exceeded."] SlippageExceeded,
    #[doc = "Insufficient Funds."] InsufficientFunds,
    #[doc = "Blockhash Expired."] BlockhashExpired,
    #[doc = "Timeout."] Timeout,
    #[doc = "Cooldown."] Cooldown,
    #[doc = "Invalid Input."] InvalidInput,
    #[doc = "Provider."] Provider,
    #[doc = "Persistence."] Persistence,
    #[doc = "Shutting Down."] ShuttingDown,
    #[doc = "Capacity."] Capacity,
    #[doc = "Internal."] Internal,
}

#[derive(Clone, Debug)]
#[doc = "Mev Error."] pub struct MevError {
    #[doc = "Code."] pub code: TradeErrorCode,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl MevError {
    #[doc = "New."] pub fn new(code: TradeErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { code, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(TradeErrorCode::InvalidInput, message, false)
    }
}
impl fmt::Display for MevError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}
impl Error for MevError {}

#[derive(Clone, Debug)]
#[doc = "Signed Transaction."] pub struct SignedTransaction(Vec<u8>);
impl SignedTransaction {
    #[doc = "New."] pub fn new(bytes: Vec<u8>) -> Result<Self, MevError> {
        if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 {
            return Err(MevError::invalid("signed transaction size is invalid"));
        }
        Ok(Self(bytes))
    }
    #[doc = "As bytes."] pub fn as_bytes(&self) -> &[u8] { &self.0 }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
#[doc = "Identifier."] pub struct Identifier(String);
impl Identifier {
    #[doc = "Parse."] pub fn parse(value: impl Into<String>, max_len: usize) -> Result<Self, MevError> {
        let value = value.into();
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.len() > max_len
            || trimmed.bytes().any(|b| b.is_ascii_control())
        { return Err(MevError::invalid("identifier is empty, oversized, or contains controls")); }
        Ok(Self(trimmed.to_owned()))
    }
    #[doc = "As str."] pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Clone, Debug)]
#[doc = "Bundle Submission."] pub struct BundleSubmission { #[doc = "Bundle id."] pub bundle_id: Identifier }
#[derive(Clone, Debug)]
#[doc = "Bundle Confirmation."] pub struct BundleConfirmation {
    #[doc = "Landed."] pub landed: bool,
    #[doc = "Realized slippage bps."] pub realized_slippage_bps: Option<i128>,
}

#[doc = "Contract for mev bundle provider."] pub trait MevBundleProvider: Send + Sync + 'static {
    #[doc = "Submit bundle."] fn submit_bundle(
        &self,
        transaction: &SignedTransaction,
        tip_units: u128,
        timeout: Duration,
    ) -> Result<BundleSubmission, MevError>;

    #[doc = "Get balance."] fn get_balance(&self, public_key: &Identifier, timeout: Duration)
        -> Result<u128, MevError>;

    #[doc = "Confirm bundle."] fn confirm_bundle(
        &self,
        bundle_id: &Identifier,
        mint: &Identifier,
        timeout: Duration,
    ) -> Result<BundleConfirmation, MevError>;
}

#[derive(Clone, Debug)]
#[doc = "Audit Event."] pub enum AuditEvent {
    #[doc = "Init."] Init { #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Trade Attempted."] TradeAttempted {
        #[doc = "Request id."] request_id: u64,
        #[doc = "Mint."] mint: String,
        #[doc = "Action."] action: String,
        #[doc = "Slippage bps."] slippage_bps: i128,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Bundle Submitted."] BundleSubmitted {
        #[doc = "Request id."] request_id: u64,
        #[doc = "Bundle id prefix."] bundle_id_prefix: String,
        #[doc = "Attempt."] attempt: u8,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Bundle Landed."] BundleLanded {
        #[doc = "Request id."] request_id: u64,
        #[doc = "Bundle id prefix."] bundle_id_prefix: String,
        #[doc = "Attempt."] attempt: u8,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Bundle Failed."] BundleFailed {
        #[doc = "Request id."] request_id: u64,
        #[doc = "Attempt."] attempt: u8,
        #[doc = "Code."] code: TradeErrorCode,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Sandwich Anomaly."] SandwichAnomaly {
        #[doc = "Request id."] request_id: u64,
        #[doc = "Mint."] mint: String,
        #[doc = "Action."] action: String,
        #[doc = "Cooldown ms."] cooldown_ms: u64,
        #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Flush."] Flush {
        #[doc = "Bundles sent."] bundles_sent: u64,
        #[doc = "Bundles landed."] bundles_landed: u64,
        #[doc = "Anomalies detected."] anomalies_detected: u64,
        #[doc = "Wall ms."] wall_ms: u64,
    },
}

#[doc = "Contract for event store."] pub trait EventStore: Send + Sync + 'static {
    /// Must durably and atomically append or replace a uniquely keyed event.
    fn write_atomic(&self, event_id: &str, event: &AuditEvent) -> Result<(), MevError>;
}

#[doc = "Contract for random source."] pub trait RandomSource: Send + Sync + 'static {
    #[doc = "Uniform u64."] fn uniform_u64(&self, upper_exclusive: u64) -> Result<u64, MevError>;
}

#[derive(Clone, Debug)]
#[doc = "Protected Trade Request."] pub struct ProtectedTradeRequest {
    #[doc = "Mint."] pub mint: Identifier,
    #[doc = "Action."] pub action: Identifier,
    #[doc = "Wallet public key."] pub wallet_public_key: Identifier,
    #[doc = "Slippage delta bps."] pub slippage_delta_bps: i128,
}

#[derive(Clone, Debug)]
#[doc = "Trade Receipt."] pub struct TradeReceipt {
    #[doc = "Request id."] pub request_id: u64,
    #[doc = "Bundle id."] pub bundle_id: Identifier,
    #[doc = "Landed."] pub landed: bool,
    #[doc = "Anomaly detected."] pub anomaly_detected: bool,
    #[doc = "Tip units."] pub tip_units: u128,
    #[doc = "Attempts."] pub attempts: u8,
}

#[derive(Clone, Debug)]
#[doc = "Recent Bundle."] pub struct RecentBundle {
    #[doc = "Monotonic ms."] pub monotonic_ms: u64,
    #[doc = "Mint."] pub mint: String,
    #[doc = "Action."] pub action: String,
    #[doc = "Success."] pub success: bool,
    #[doc = "Bundle id prefix."] pub bundle_id_prefix: Option<String>,
    #[doc = "Error code."] pub error_code: Option<TradeErrorCode>,
}

#[derive(Clone, Debug)]
#[doc = "Mev Summary."] pub struct MevSummary {
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Bundles sent."] pub bundles_sent: u64,
    #[doc = "Bundles landed."] pub bundles_landed: u64,
    #[doc = "Land rate bps."] pub land_rate_bps: u16,
    #[doc = "Anomalies detected."] pub anomalies_detected: u64,
    #[doc = "Active cooldowns."] pub active_cooldowns: usize,
    #[doc = "Recent bundles."] pub recent_bundles: Vec<RecentBundle>,
}

#[derive(Clone, Debug)]
#[doc = "Mev Status."] pub struct MevStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Summary."] pub summary: MevSummary,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

#[derive(Clone, Debug, Default)]
struct WelfordI128 { n: u64, mean: i128, m2: u128 }
impl WelfordI128 {
    fn count(&self) -> u64 { self.n }
    fn mean(&self) -> i128 { self.mean }
    fn std_dev(&self) -> u128 {
        if self.n < 2 { 0 } else { integer_sqrt(self.m2 / u128::from(self.n - 1)) }
    }
    fn update(&mut self, value: i128) {
        self.n = self.n.saturating_add(1);
        let delta = value.saturating_sub(self.mean);
        self.mean = self.mean.saturating_add(delta / i128::from(self.n));
        let delta2 = value.saturating_sub(self.mean);
        self.m2 = self.m2.saturating_add(delta.unsigned_abs().saturating_mul(delta2.unsigned_abs()));
    }
}

struct MintData {
    stats: WelfordI128,
    cooldown_until: Option<Instant>,
    detections: u32,
    last_seen: Instant,
}
struct State {
    bundles_sent: u64,
    bundles_landed: u64,
    anomalies_detected: u64,
    recent: VecDeque<RecentBundle>,
    mints: HashMap<String, MintData>,
    shutting_down: bool,
    flushed: bool,
    next_request_id: u64,
}

#[doc = "Anti Sandwich."] pub struct AntiSandwich<P: MevBundleProvider, E: EventStore, R: RandomSource> {
    provider: Arc<P>,
    events: Arc<E>,
    random: Arc<R>,
    config: MevConfig,
    state: Mutex<State>,
    started: Instant,
}

impl<P: MevBundleProvider, E: EventStore, R: RandomSource> AntiSandwich<P, E, R> {
    #[doc = "New."] pub fn new(
        provider: Arc<P>,
        events: Arc<E>,
        random: Arc<R>,
        config: MevConfig,
    ) -> Result<Self, MevError> {
        let config = config.validate()?;
        let engine = Self {
            provider,
            events,
            random,
            state: Mutex::new(State {
                bundles_sent: 0,
                bundles_landed: 0,
                anomalies_detected: 0,
                recent: VecDeque::with_capacity(config.recent_bundle_capacity),
                mints: HashMap::new(),
                shutting_down: false,
                flushed: false,
                next_request_id: 0,
            }),
            config,
            started: Instant::now(),
        };
        engine.persist("init", AuditEvent::Init { wall_ms: unix_ms() })?;
        Ok(engine)
    }

    #[doc = "Protected trade."] pub fn protected_trade<F>(
        &self,
        request: ProtectedTradeRequest,
        build_and_sign: F,
    ) -> Result<TradeReceipt, MevError>
    where
        F: FnOnce() -> Result<SignedTransaction, MevError>,
    {
        self.ensure_available(&request.mint)?;
        if request.slippage_delta_bps.unsigned_abs() > 1_000_000 {
            return Err(MevError::invalid("slippage delta is outside the accepted range"));
        }

        let request_id = {
            let mut state = self.state.lock().map_err(poison)?;
            state.next_request_id = state.next_request_id.saturating_add(1);
            state.next_request_id
        };

        thread::sleep(self.calculate_jitter()?);
        let transaction = build_and_sign()?;
        let tip_units = self.calculate_tip()?;
        let balance = self.provider.get_balance(&request.wallet_public_key, self.config.bundle_timeout)?;
        if balance < tip_units {
            return Err(MevError::new(
                TradeErrorCode::InsufficientFunds,
                "tip balance is below the required amount",
                false,
            ));
        }

        self.persist(
            &format!("trade-{request_id}"),
            AuditEvent::TradeAttempted {
                request_id,
                mint: request.mint.as_str().to_owned(),
                action: request.action.as_str().to_owned(),
                slippage_bps: request.slippage_delta_bps,
                wall_ms: unix_ms(),
            },
        )?;

        let mut last_error = MevError::new(TradeErrorCode::Provider, "bundle not submitted", true);
        for attempt in 1..=self.config.max_bundle_retries {
            match self.provider.submit_bundle(&transaction, tip_units, self.config.bundle_timeout) {
                Ok(submission) => {
                    {
                        let mut state = self.state.lock().map_err(poison)?;
                        state.bundles_sent = state.bundles_sent.saturating_add(1);
                    }
                    self.persist(
                        &format!("submitted-{request_id}-{attempt}"),
                        AuditEvent::BundleSubmitted {
                            request_id,
                            bundle_id_prefix: prefix(submission.bundle_id.as_str(), 16),
                            attempt,
                            wall_ms: unix_ms(),
                        },
                    )?;

                    let confirmation = self.provider.confirm_bundle(
                        &submission.bundle_id,
                        &request.mint,
                        self.config.bundle_timeout,
                    )?;
                    if !confirmation.landed {
                        last_error = MevError::new(
                            TradeErrorCode::Provider,
                            "bundle was submitted but not confirmed as landed",
                            true,
                        );
                        self.record_recent(&request, false, Some(&submission.bundle_id), Some(last_error.code));
                        if attempt < self.config.max_bundle_retries && last_error.retryable {
                            thread::sleep(self.retry_delay(attempt));
                            continue;
                        }
                        break;
                    }

                    {
                        let mut state = self.state.lock().map_err(poison)?;
                        state.bundles_landed = state.bundles_landed.saturating_add(1);
                    }
                    self.persist(
                        &format!("landed-{request_id}-{attempt}"),
                        AuditEvent::BundleLanded {
                            request_id,
                            bundle_id_prefix: prefix(submission.bundle_id.as_str(), 16),
                            attempt,
                            wall_ms: unix_ms(),
                        },
                    )?;

                    let realized = confirmation
                        .realized_slippage_bps
                        .unwrap_or(request.slippage_delta_bps);
                    let anomaly = self.observe_slippage(&request.mint, realized)?;
                    if anomaly {
                        let cooldown = self.activate_cooldown(&request.mint)?;
                        self.persist(
                            &format!("anomaly-{request_id}"),
                            AuditEvent::SandwichAnomaly {
                                request_id,
                                mint: request.mint.as_str().to_owned(),
                                action: request.action.as_str().to_owned(),
                                cooldown_ms: millis(cooldown),
                                wall_ms: unix_ms(),
                            },
                        )?;
                    }
                    self.record_recent(&request, true, Some(&submission.bundle_id), None);
                    return Ok(TradeReceipt {
                        request_id,
                        bundle_id: submission.bundle_id,
                        landed: true,
                        anomaly_detected: anomaly,
                        tip_units,
                        attempts: attempt,
                    });
                }
                Err(error) => {
                    last_error = error;
                    self.record_recent(&request, false, None, Some(last_error.code));
                    self.persist(
                        &format!("failed-{request_id}-{attempt}"),
                        AuditEvent::BundleFailed {
                            request_id,
                            attempt,
                            code: last_error.code,
                            wall_ms: unix_ms(),
                        },
                    )?;
                    if attempt >= self.config.max_bundle_retries || !last_error.retryable {
                        break;
                    }
                    thread::sleep(self.retry_delay(attempt));
                }
            }
        }
        Err(last_error)
    }

    #[doc = "Summary."] pub fn summary(&self) -> MevSummary {
        let now = Instant::now();
        let state = match self.state.lock() {
            Ok(value) => value,
            Err(error) => error.into_inner(),
        };
        let rate = if state.bundles_sent == 0 {
            0
        } else {
            ((u128::from(state.bundles_landed) * 10_000) / u128::from(state.bundles_sent))
                .min(10_000) as u16
        };
        MevSummary {
            version: SCHEMA_VERSION,
            bundles_sent: state.bundles_sent,
            bundles_landed: state.bundles_landed,
            land_rate_bps: rate,
            anomalies_detected: state.anomalies_detected,
            active_cooldowns: state
                .mints
                .values()
                .filter(|m| m.cooldown_until.map(|until| now < until).unwrap_or(false))
                .count(),
            recent_bundles: state.recent.iter().rev().take(8).cloned().collect(),
        }
    }

    #[doc = "Status."] pub fn status(&self) -> MevStatus {
        let healthy = self.state.lock().map(|s| !s.shutting_down).unwrap_or(false);
        MevStatus {
            component: "AntiSandwich",
            version: SCHEMA_VERSION,
            healthy,
            summary: self.summary(),
            uptime_ms: millis(self.started.elapsed()),
            wall_clock_ms: unix_ms(),
        }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), MevError> {
        let (sent, landed, anomalies) = {
            let mut state = self.state.lock().map_err(poison)?;
            if state.flushed { return Ok(()); }
            state.shutting_down = true;
            (state.bundles_sent, state.bundles_landed, state.anomalies_detected)
        };
        self.persist(
            "flush",
            AuditEvent::Flush {
                bundles_sent: sent,
                bundles_landed: landed,
                anomalies_detected: anomalies,
                wall_ms: unix_ms(),
            },
        )?;
        let mut state = self.state.lock().map_err(poison)?;
        state.flushed = true;
        Ok(())
    }

    fn ensure_available(&self, mint: &Identifier) -> Result<(), MevError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.shutting_down {
            return Err(MevError::new(TradeErrorCode::ShuttingDown, "engine is shut down", false));
        }
        if let Some(data) = state.mints.get(mint.as_str()) {
            if data.cooldown_until.map(|until| Instant::now() < until).unwrap_or(false) {
                return Err(MevError::new(TradeErrorCode::Cooldown, "mint cooldown is active", false));
            }
        }
        if !state.mints.contains_key(mint.as_str()) && state.mints.len() >= self.config.max_mints {
            if let Some(victim) = state.mints.iter().min_by_key(|(_, value)| value.last_seen).map(|(key, _)| key.clone()) {
                state.mints.remove(&victim);
            } else {
                return Err(MevError::new(TradeErrorCode::Capacity, "mint capacity reached", false));
            }
        }
        state.mints.entry(mint.as_str().to_owned()).or_insert_with(|| MintData {
            stats: WelfordI128::default(),
            cooldown_until: None,
            detections: 0,
            last_seen: Instant::now(),
        }).last_seen = Instant::now();
        Ok(())
    }

    fn observe_slippage(&self, mint: &Identifier, value: i128) -> Result<bool, MevError> {
        let mut state = self.state.lock().map_err(poison)?;
        let data = state.mints.get_mut(mint.as_str()).ok_or_else(|| {
            MevError::new(TradeErrorCode::Internal, "mint state is missing", false)
        })?;
        let anomaly = if data.stats.count() < self.config.min_anomaly_samples {
            value > self.config.new_mint_protection_bps
        } else {
            let std = data.stats.std_dev();
            if std == 0 {
                value != data.stats.mean()
            } else {
                let distance = value.saturating_sub(data.stats.mean()).unsigned_abs();
                distance.saturating_mul(1_000)
                    > std.saturating_mul(self.config.anomaly_sigma_milli as u128)
            }
        };
        data.stats.update(value);
        data.last_seen = Instant::now();
        Ok(anomaly)
    }

    fn activate_cooldown(&self, mint: &Identifier) -> Result<Duration, MevError> {
        let mut state = self.state.lock().map_err(poison)?;
        let data = state.mints.get_mut(mint.as_str()).ok_or_else(|| {
            MevError::new(TradeErrorCode::Internal, "mint state is missing", false)
        })?;
        data.detections = data.detections.saturating_add(1);
        let shift = data.detections.saturating_sub(1).min(20);
        let multiplier = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
        let cooldown = self.config.cooldown_base
            .checked_mul(multiplier)
            .unwrap_or(self.config.cooldown_max)
            .min(self.config.cooldown_max);
        data.cooldown_until = Some(Instant::now() + cooldown);
        data.last_seen = Instant::now();
        state.anomalies_detected = state.anomalies_detected.saturating_add(1);
        Ok(cooldown)
    }

    fn calculate_jitter(&self) -> Result<Duration, MevError> {
        let min = millis(self.config.min_jitter);
        let max = millis(self.config.max_jitter);
        if max <= min { return Ok(self.config.min_jitter); }
        let extra = self.random.uniform_u64(max - min + 1)?;
        Ok(Duration::from_millis(min.saturating_add(extra)))
    }

    fn calculate_tip(&self) -> Result<u128, MevError> {
        let roll = self.random.uniform_u64(100)?;
        let multiplier = if roll < u64::from(self.config.fat_tip_probability_pct) {
            self.config.fat_tip_multiplier_pct
        } else {
            self.config.max_tip_multiplier_pct
        };
        self.config.base_tip_units
            .checked_mul(multiplier)
            .map(|value| value / 100)
            .ok_or_else(|| MevError::new(TradeErrorCode::Internal, "tip calculation overflow", false))
    }

    fn retry_delay(&self, attempt: u8) -> Duration {
        self.config.retry_base.checked_mul(u32::from(attempt)).unwrap_or(self.config.bundle_timeout)
    }

    fn record_recent(
        &self,
        request: &ProtectedTradeRequest,
        success: bool,
        bundle_id: Option<&Identifier>,
        error_code: Option<TradeErrorCode>,
    ) {
        if let Ok(mut state) = self.state.lock() {
            if state.recent.len() == self.config.recent_bundle_capacity { state.recent.pop_front(); }
            state.recent.push_back(RecentBundle {
                monotonic_ms: millis(self.started.elapsed()),
                mint: request.mint.as_str().to_owned(),
                action: request.action.as_str().to_owned(),
                success,
                bundle_id_prefix: bundle_id.map(|id| prefix(id.as_str(), 16)),
                error_code,
            });
        }
    }

    fn persist(&self, key: &str, event: AuditEvent) -> Result<(), MevError> {
        let event_id = format!("{}-{}-{}", SCHEMA_VERSION, unix_ms(), key);
        self.events.write_atomic(&event_id, &event)
    }
}

fn integer_sqrt(n: u128) -> u128 {
    if n < 2 { return n; }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x { x = y; y = (x + n / x) / 2; }
    x
}
fn prefix(value: &str, max_chars: usize) -> String { value.chars().take(max_chars).collect() }
fn char_boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len());
    while !value.is_char_boundary(n) { n = n.saturating_sub(1); }
    n
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> MevError {
    MevError::new(TradeErrorCode::Internal, "state lock poisoned", false)
}
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)
}

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::Arc;

    struct Provider;
    impl MevBundleProvider for Provider {
        fn submit_bundle(&self, _transaction: &SignedTransaction, _tip_units: u128, _timeout: Duration)
            -> Result<BundleSubmission, MevError> {
            Err(MevError::invalid("submit must not be called"))
        }
        fn get_balance(&self, _public_key: &Identifier, _timeout: Duration) -> Result<u128, MevError> {
            Ok(0)
        }
        fn confirm_bundle(&self, _bundle_id: &Identifier, _mint: &Identifier, _timeout: Duration)
            -> Result<BundleConfirmation, MevError> {
            Err(MevError::invalid("confirm must not be called"))
        }
    }
    struct Events;
    impl EventStore for Events {
        fn write_atomic(&self, _event_id: &str, _event: &AuditEvent) -> Result<(), MevError> { Ok(()) }
    }
    struct Zero;
    impl RandomSource for Zero {
        fn uniform_u64(&self, _upper_exclusive: u64) -> Result<u64, MevError> { Ok(0) }
    }

    #[test]
    fn slippage_outside_the_range_does_not_sign() {
        let engine = match AntiSandwich::new(Arc::new(Provider), Arc::new(Events), Arc::new(Zero), MevConfig::default()) {
            Ok(engine) => engine,
            Err(_) => unreachable!("mev engine must construct"),
        };
        let request = ProtectedTradeRequest {
            mint: match Identifier::parse("mint", 128) { Ok(v) => v, Err(_) => unreachable!("mint") },
            action: match Identifier::parse("buy", 128) { Ok(v) => v, Err(_) => unreachable!("action") },
            wallet_public_key: match Identifier::parse("wallet", 128) { Ok(v) => v, Err(_) => unreachable!("wallet") },
            slippage_delta_bps: 2_000_000,
        };
        let mut signed = 0u32;
        let error = match engine.protected_trade(request, || {
            signed += 1;
            Err(MevError::invalid("must not sign"))
        }) {
            Err(error) => error,
            Ok(_) => unreachable!("out-of-range slippage must halt"),
        };
        assert_eq!(error.code, TradeErrorCode::InvalidInput);
        assert_eq!(signed, 0);
    }
}
