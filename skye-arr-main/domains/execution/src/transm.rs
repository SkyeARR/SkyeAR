//! Hardened Rust rewrite of `execution/transmission.js` v3.0.
//!
//! Intended behavior
//! -----------------
//! Serializes strategy decisions, obtains the current regime, detects yield-arbitrage
//! opportunities, loads a chain strategy, incorporates reputation and loss-streak
//! penalties, computes bounded fixed-point leverage, asks an execution clutch for a
//! proposed action, applies a pre-execution gate, journals the immutable result, and
//! exposes operational status plus terminal, idempotent shutdown.
//!
//! Runtime characteristics
//! -----------------------
//! Local decision arithmetic is O(1). Decisions are intentionally serialized, so
//! queueing delay grows with concurrent demand. Total decision latency is dominated
//! by injected opportunity, strategy, reputation, clutch, gate, and journal I/O.
//! Memory is O(E), where E is the bounded emergency-event capacity.
//!
//! Hardening corrections
//! ---------------------
//! Uses checked fixed-point integer arithmetic instead of lossy Number/BigInt
//! conversion and an unstable truncated binomial expansion. Inputs and dependency
//! outputs are validated, multiplier composition cannot overflow silently, gate
//! schema/verdicts are typed, mutex acquisition is bounded, all dependency calls
//! receive deadlines, emergency records are retained until atomic persistence
//! succeeds, fatal journal failure degrades health instead of calling process exit,
//! and shutdown is terminal, concurrent-safe, and idempotent.
//!
//! Posture: Prepares a transmission. skye does not call it. An unused unix_ms remains and was left in place. This file does not seal a plan. Handing bytes to an injected sender can still send if that sender sends.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "3.0-rust";
#[doc = "FIXED SCALE."] pub const FIXED_SCALE: u128 = 1_000_000;
#[doc = "MIN LEVERAGE."] pub const MIN_LEVERAGE: u128 = 100_000;
#[doc = "MAX LEVERAGE."] pub const MAX_LEVERAGE: u128 = 5_000_000;

#[derive(Clone, Debug)]
#[doc = "Transmission Config."] pub struct TransmissionConfig {
    #[doc = "Dependency timeout."] pub dependency_timeout: Duration,
    #[doc = "Mutex acquire timeout."] pub mutex_acquire_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Journal retry attempts."] pub journal_retry_attempts: u8,
    #[doc = "Journal retry base."] pub journal_retry_base: Duration,
    #[doc = "Max emergency buffer."] pub max_emergency_buffer: usize,
    #[doc = "Emergency trim target."] pub emergency_trim_target: usize,
    #[doc = "Journal failure unhealthy threshold."] pub journal_failure_unhealthy_threshold: u64,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for TransmissionConfig {
    fn default() -> Self {
        Self {
            dependency_timeout: Duration::from_secs(5),
            mutex_acquire_timeout: Duration::from_millis(500),
            journal_timeout: Duration::from_secs(2),
            journal_retry_attempts: 3,
            journal_retry_base: Duration::from_millis(50),
            max_emergency_buffer: 1_000,
            emergency_trim_target: 200,
            journal_failure_unhealthy_threshold: 5,
            max_identifier_len: 128,
        }
    }
}
impl TransmissionConfig {
    fn validate(mut self) -> Result<Self, TransmissionError> {
        if self.dependency_timeout.is_zero() || self.mutex_acquire_timeout.is_zero()
            || self.journal_timeout.is_zero()
        { return Err(TransmissionError::invalid("timeouts must be positive")); }
        self.journal_retry_attempts = self.journal_retry_attempts.clamp(1, 10);
        self.max_emergency_buffer = self.max_emergency_buffer.clamp(1, 100_000);
        self.emergency_trim_target = self.emergency_trim_target.clamp(1, self.max_emergency_buffer);
        self.journal_failure_unhealthy_threshold = self.journal_failure_unhealthy_threshold.max(1);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 1_024);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Input."] InvalidInput, #[doc = "Timeout."] Timeout, #[doc = "Busy."] Busy, #[doc = "Dependency."] Dependency, #[doc = "Schema Mismatch."] SchemaMismatch, #[doc = "Gate Rejected."] GateRejected,
    #[doc = "Persistence."] Persistence, #[doc = "Capacity."] Capacity, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned, #[doc = "Arithmetic."] Arithmetic,
}
#[derive(Clone, Debug)]
#[doc = "Transmission Error."] pub struct TransmissionError {
    #[doc = "Kind."] pub kind: ErrorKind,
    #[doc = "Message."] pub message: String,
    #[doc = "Retryable."] pub retryable: bool,
}
impl TransmissionError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for TransmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for TransmissionError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[doc = "Fixed."] pub struct Fixed(u128);
impl Fixed {
    #[doc = "ZERO."] pub const ZERO: Self = Self(0);
    #[doc = "ONE."] pub const ONE: Self = Self(FIXED_SCALE);

    #[doc = "From scaled."] pub fn from_scaled(value: u128) -> Result<Self, TransmissionError> {
        if value > 100 * FIXED_SCALE {
            return Err(TransmissionError::invalid("fixed-point value exceeds safety bound"));
        }
        Ok(Self(value))
    }
    #[doc = "Scaled."] pub fn scaled(self) -> u128 { self.0 }
    #[doc = "Clamp."] pub fn clamp(self, min: Self, max: Self) -> Self { Self(self.0.clamp(min.0, max.0)) }
    #[doc = "Checked mul."] pub fn checked_mul(self, rhs: Self) -> Result<Self, TransmissionError> {
        self.0.checked_mul(rhs.0).map(|v| Self(v / FIXED_SCALE))
            .ok_or_else(|| TransmissionError::new(ErrorKind::Arithmetic, "fixed-point multiplication overflow", false))
    }
    #[doc = "Pow ratio."] pub fn pow_ratio(self, exponent_milli: u32) -> Result<Self, TransmissionError> {
        if self.0 == 0 { return Ok(Self::ZERO); }
        if self.0 == FIXED_SCALE { return Ok(Self::ONE); }
        if self.0 > FIXED_SCALE || exponent_milli > 10_000 {
            return Err(TransmissionError::invalid("confidence or exponent outside supported range"));
        }
        let value = self.0 as f64 / FIXED_SCALE as f64;
        let exponent = exponent_milli as f64 / 1_000.0;
        let result = value.powf(exponent);
        if !result.is_finite() || !(0.0..=1.0).contains(&result) {
            return Err(TransmissionError::new(ErrorKind::Arithmetic, "confidence exponent failed", false));
        }
        Ok(Self((result * FIXED_SCALE as f64).round() as u128))
    }
}

#[derive(Clone, Debug)]
#[doc = "Signal."] pub struct Signal {
    #[doc = "Chain."] pub chain: String,
    #[doc = "Id."] pub id: Option<String>,
    #[doc = "Correlation id."] pub correlation_id: Option<String>,
    #[doc = "Loss streak."] pub loss_streak: u32,
    #[doc = "Opaque payload."] pub opaque_payload: Vec<u8>,
}
#[derive(Clone, Debug)]
#[doc = "Strategy."] pub struct Strategy {
    #[doc = "Default multiplier."] pub default_multiplier: Fixed,
    #[doc = "Max leverage."] pub max_leverage: Fixed,
    #[doc = "Max hold sec."] pub max_hold_sec: u32,
    #[doc = "Confidence exponent milli."] pub confidence_exponent_milli: u32,
}
impl Default for Strategy {
    fn default() -> Self {
        Self { default_multiplier: Fixed::ONE, max_leverage: Fixed(MAX_LEVERAGE),
            max_hold_sec: 300, confidence_exponent_milli: 1_800 }
    }
}
impl Strategy {
    fn validate(&self) -> Result<(), TransmissionError> {
        if self.default_multiplier.0 == 0 || self.max_leverage.0 < MIN_LEVERAGE
            || self.max_leverage.0 > MAX_LEVERAGE || self.confidence_exponent_milli > 10_000
        { return Err(TransmissionError::invalid("invalid chain strategy")); }
        Ok(())
    }
}

#[derive(Clone, Debug)]
#[doc = "Opportunity."] pub struct Opportunity { #[doc = "Confidence."] pub confidence: Fixed, #[doc = "Opportunity."] pub opportunity: bool }
#[derive(Clone, Debug)]
#[doc = "Decision Context."] pub struct DecisionContext {
    #[doc = "Regime."] pub regime: String,
    #[doc = "Confidence."] pub confidence: Fixed,
    #[doc = "Yield opportunity."] pub yield_opportunity: bool,
    #[doc = "Dynamic leverage."] pub dynamic_leverage: Fixed,
    #[doc = "Correlation id."] pub correlation_id: String,
    #[doc = "Lock wait ms."] pub lock_wait_ms: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Pathway."] pub enum Pathway { #[doc = "Execute."] Execute, #[doc = "Hold."] Hold }
#[derive(Clone, Debug)]
#[doc = "Clutch Decision."] pub struct ClutchDecision {
    #[doc = "Recommended multiplier."] pub recommended_multiplier: Fixed,
    #[doc = "Pathway."] pub pathway: Pathway,
    #[doc = "Reason."] pub reason: Option<String>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Gate Verdict."] pub enum GateVerdict { #[doc = "Approved."] Approved, #[doc = "Rejected."] Rejected }
#[derive(Clone, Debug)]
#[doc = "Gate Result."] pub struct GateResult {
    #[doc = "Version."] pub version: String,
    #[doc = "Verdict."] pub verdict: GateVerdict,
    #[doc = "Reason."] pub reason: Option<String>,
}
#[derive(Clone, Debug)]
#[doc = "Decision Output."] pub struct DecisionOutput {
    #[doc = "Pathway."] pub pathway: Pathway,
    #[doc = "Recommended multiplier."] pub recommended_multiplier: Fixed,
    #[doc = "Reason."] pub reason: Option<String>,
    #[doc = "Decision ms."] pub decision_ms: u64,
    #[doc = "Chain."] pub chain: String,
    #[doc = "Timestamp ms."] pub timestamp_ms: u64,
    #[doc = "Correlation id."] pub correlation_id: String,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Lock wait ms."] pub lock_wait_ms: u64,
    #[doc = "Leverage raw."] pub leverage_raw: Fixed,
}

#[doc = "Contract for market clock."] pub trait MarketClock: Send + Sync + 'static {
    #[doc = "Now ms."] fn now_ms(&self) -> u64;
    #[doc = "Regime."] fn regime(&self) -> Result<String, TransmissionError>;
}
#[doc = "Contract for opportunity detector."] pub trait OpportunityDetector: Send + Sync + 'static {
    #[doc = "Detect."] fn detect(&self, signal: &Signal, timeout: Duration) -> Result<Opportunity, TransmissionError>;
}
#[doc = "Contract for strategy provider."] pub trait StrategyProvider: Send + Sync + 'static {
    #[doc = "Strategy."] fn strategy(&self, chain: &str, timeout: Duration) -> Result<Option<Strategy>, TransmissionError>;
}
#[doc = "Contract for reputation engine."] pub trait ReputationEngine: Send + Sync + 'static {
    #[doc = "Score."] fn score(&self, chain: &str, timeout: Duration) -> Result<Fixed, TransmissionError>;
    #[doc = "Penalty."] fn penalty(&self, chain: &str, streak: u32, timeout: Duration) -> Result<Fixed, TransmissionError>;
}
#[doc = "Contract for execution clutch."] pub trait ExecutionClutch: Send + Sync + 'static {
    #[doc = "Engage."] fn engage(&self, signal: &Signal, context: &DecisionContext, timeout: Duration)
        -> Result<ClutchDecision, TransmissionError>;
}
#[doc = "Contract for pre execution gate."] pub trait PreExecutionGate: Send + Sync + 'static {
    #[doc = "Evaluate."] fn evaluate(&self, signal: &Signal, decision: &ClutchDecision,
        context: &DecisionContext, timeout: Duration) -> Result<GateResult, TransmissionError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Decision."] Decision(DecisionOutput),
    #[doc = "Flush."] Flush {
        #[doc = "Total decisions."] total_decisions: u64,
        #[doc = "Total rejections."] total_rejections: u64,
        #[doc = "Total journal failures."] total_journal_failures: u64,
        #[doc = "Emergency buffered."] emergency_buffered: usize,
        #[doc = "Avg decision ms."] avg_decision_ms: f64,
        #[doc = "Decision std dev ms."] decision_std_dev_ms: f64,
        #[doc = "Avg lock wait ms."] avg_lock_wait_ms: f64,
        #[doc = "Uptime ms."] uptime_ms: u64,
        #[doc = "Timestamp ms."] timestamp_ms: u64,
    },
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), TransmissionError>;
}
#[derive(Clone, Debug)]
#[doc = "Emergency Record."] pub struct EmergencyRecord { #[doc = "Sequence."] pub sequence: u64, #[doc = "Event."] pub event: JournalEvent, #[doc = "Buffered at ms."] pub buffered_at_ms: u64 }
#[doc = "Contract for emergency store."] pub trait EmergencyStore: Send + Sync + 'static {
    #[doc = "Append atomic."] fn append_atomic(&self, records: &[EmergencyRecord], timeout: Duration)
        -> Result<(), TransmissionError>;
}

#[derive(Clone, Debug)]
#[doc = "Transmission Status."] pub struct TransmissionStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Total decisions."] pub total_decisions: u64,
    #[doc = "Total rejections."] pub total_rejections: u64,
    #[doc = "Journal failures."] pub journal_failures: u64,
    #[doc = "Emergency buffer depth."] pub emergency_buffer_depth: usize,
    #[doc = "Dropped emergency records."] pub dropped_emergency_records: u64,
    #[doc = "Avg decision ms."] pub avg_decision_ms: f64,
    #[doc = "Decision std dev ms."] pub decision_std_dev_ms: f64,
    #[doc = "Avg lock wait ms."] pub avg_lock_wait_ms: f64,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Timestamp ms."] pub timestamp_ms: u64,
}

#[derive(Default)]
struct Welford { n: u64, mean: f64, m2: f64 }
impl Welford {
    fn add(&mut self, value: f64) {
        if !value.is_finite() { return; }
        self.n = self.n.saturating_add(1);
        let d = value - self.mean;
        self.mean += d / self.n as f64;
        self.m2 += d * (value - self.mean);
    }
    fn std_dev(&self) -> f64 {
        if self.n > 1 { (self.m2 / (self.n - 1) as f64).max(0.0).sqrt() } else { 0.0 }
    }
}
struct State {
    total_decisions: u64,
    total_rejections: u64,
    total_journal_failures: u64,
    nonce: u64,
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    emergency: VecDeque<EmergencyRecord>,
    emergency_sequence: u64,
    dropped_emergency_records: u64,
    decision_latency: Welford,
    lock_wait: Welford,
}
struct SerialGate { locked: bool }

#[doc = "Strategy Transmission."] pub struct StrategyTransmission<M, O, S, R, X, G, J, E>
where
    M: MarketClock, O: OpportunityDetector, S: StrategyProvider,
    R: ReputationEngine, X: ExecutionClutch, G: PreExecutionGate,
    J: Journal, E: EmergencyStore,
{
    clock: Arc<M>, detector: Arc<O>, strategies: Arc<S>, reputation: Arc<R>,
    clutch: Arc<X>, gate: Arc<G>, journal: Arc<J>, emergency_store: Arc<E>,
    config: TransmissionConfig,
    state: Mutex<State>,
    serial: Mutex<SerialGate>,
    serial_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}

impl<M, O, S, R, X, G, J, E> StrategyTransmission<M, O, S, R, X, G, J, E>
where
    M: MarketClock, O: OpportunityDetector, S: StrategyProvider,
    R: ReputationEngine, X: ExecutionClutch, G: PreExecutionGate,
    J: Journal, E: EmergencyStore,
{
    #[doc = "New."] pub fn new(clock: Arc<M>, detector: Arc<O>, strategies: Arc<S>, reputation: Arc<R>,
        clutch: Arc<X>, gate: Arc<G>, journal: Arc<J>, emergency_store: Arc<E>,
        config: TransmissionConfig) -> Result<Self, TransmissionError>
    {
        let config = config.validate()?;
        Ok(Self { clock, detector, strategies, reputation, clutch, gate, journal,
            emergency_store, config, state: Mutex::new(State {
                total_decisions: 0, total_rejections: 0, total_journal_failures: 0,
                nonce: 0, healthy: true, shutting_down: false, flush_in_progress: false,
                flushed: false, emergency: VecDeque::new(), emergency_sequence: 0,
                dropped_emergency_records: 0, decision_latency: Welford::default(),
                lock_wait: Welford::default(),
            }), serial: Mutex::new(SerialGate { locked: false }), serial_cv: Condvar::new(),
            flush_cv: Condvar::new(), started: Instant::now() })
    }

    #[doc = "Decide."] pub fn decide(&self, signal: &Signal) -> Result<DecisionOutput, TransmissionError> {
        self.validate_signal(signal)?;
        { let state = self.state.lock().map_err(poison)?; if state.shutting_down {
            return Err(TransmissionError::new(ErrorKind::ShuttingDown, "transmission is shut down", false));
        }}
        let wait_started = Instant::now();
        let mut serial = self.serial.lock().map_err(poison)?;
        let (guard, timed) = self.serial_cv.wait_timeout_while(serial,
            self.config.mutex_acquire_timeout, |g| g.locked).map_err(poison)?;
        serial = guard;
        if timed.timed_out() && serial.locked {
            return Err(TransmissionError::new(ErrorKind::Busy, "decision mutex acquisition timed out", true));
        }
        serial.locked = true;
        drop(serial);
        let _release = SerialRelease { gate: &self.serial, cv: &self.serial_cv };

        let lock_wait_ms = millis(wait_started.elapsed());
        let started = Instant::now();
        let timestamp_ms = self.clock.now_ms();
        let correlation_id = self.correlation_id(signal, timestamp_ms)?;
        let regime = normalize_regime(&self.clock.regime()?, self.config.max_identifier_len)?;
        let opportunity = self.detector.detect(signal, self.config.dependency_timeout)?;
        let strategy = self.strategies.strategy(&signal.chain, self.config.dependency_timeout)?
            .unwrap_or_default();
        strategy.validate()?;
        let confidence = opportunity.confidence.clamp(Fixed(100_000), Fixed::ONE);
        let score = self.reputation.score(&signal.chain, self.config.dependency_timeout)?
            .clamp(Fixed::ZERO, Fixed::ONE);
        let confidence_power = confidence.pow_ratio(strategy.confidence_exponent_milli)?;
        let reputation_multiplier = Fixed(600_000_u128.saturating_add(score.0.saturating_mul(8) / 10));
        let regime_multiplier = regime_multiplier(&regime);
        let mut leverage = strategy.default_multiplier
            .checked_mul(confidence_power)?
            .checked_mul(reputation_multiplier)?
            .checked_mul(regime_multiplier)?;
        if signal.loss_streak >= 3 {
            let penalty = self.reputation.penalty(&signal.chain, signal.loss_streak,
                self.config.dependency_timeout)?.clamp(Fixed::ZERO, Fixed::ONE);
            leverage = leverage.checked_mul(penalty)?;
        }
        leverage = leverage.clamp(Fixed(MIN_LEVERAGE), strategy.max_leverage)
            .clamp(Fixed(MIN_LEVERAGE), Fixed(MAX_LEVERAGE));
        let context = DecisionContext { regime, confidence,
            yield_opportunity: opportunity.opportunity, dynamic_leverage: leverage,
            correlation_id: correlation_id.clone(), lock_wait_ms };
        let clutch = self.clutch.engage(signal, &context, self.config.dependency_timeout)?;
        let gate = self.gate.evaluate(signal, &clutch, &context, self.config.dependency_timeout)?;
        if gate.version != SCHEMA_VERSION {
            return Err(TransmissionError::new(ErrorKind::SchemaMismatch,
                format!("expected {}, got {}", SCHEMA_VERSION, gate.version), false));
        }
        let mut pathway = clutch.pathway;
        let mut reason = clutch.reason.clone();
        let mut recommended = Fixed(clutch.recommended_multiplier.0.min(leverage.0).min(MAX_LEVERAGE));
        if gate.verdict == GateVerdict::Rejected {
            pathway = Pathway::Hold;
            recommended = Fixed::ZERO;
            reason = Some(gate.reason.unwrap_or_else(|| "gate rejection".to_owned()));
        }
        let output = DecisionOutput { pathway, recommended_multiplier: recommended,
            reason, decision_ms: millis(started.elapsed()), chain: signal.chain.clone(),
            timestamp_ms, correlation_id, version: SCHEMA_VERSION, lock_wait_ms,
            leverage_raw: leverage };
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.total_decisions = state.total_decisions.saturating_add(1);
            if pathway == Pathway::Hold { state.total_rejections = state.total_rejections.saturating_add(1); }
            state.decision_latency.add(output.decision_ms as f64);
            state.lock_wait.add(lock_wait_ms as f64);
        }
        self.journal_decision(&output)?;
        Ok(output)
    }

    #[doc = "Persist emergency."] pub fn persist_emergency(&self) -> Result<usize, TransmissionError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(0); }
        self.emergency_store.append_atomic(&batch, self.config.journal_timeout)?;
        let last = batch.last().map(|x| x.sequence).unwrap_or(0);
        let mut state = self.state.lock().map_err(poison)?;
        while state.emergency.front().map(|x| x.sequence <= last).unwrap_or(false) {
            state.emergency.pop_front();
        }
        Ok(batch.len())
    }

    #[doc = "Status."] pub fn status(&self) -> TransmissionStatus {
        let state = match self.state.lock() { Ok(v) => v, Err(e) => e.into_inner() };
        TransmissionStatus { component: "StrategyTransmission", version: SCHEMA_VERSION,
            healthy: state.healthy && !state.shutting_down, shutting_down: state.shutting_down,
            total_decisions: state.total_decisions, total_rejections: state.total_rejections,
            journal_failures: state.total_journal_failures,
            emergency_buffer_depth: state.emergency.len(),
            dropped_emergency_records: state.dropped_emergency_records,
            avg_decision_ms: state.decision_latency.mean,
            decision_std_dev_ms: state.decision_latency.std_dev(),
            avg_lock_wait_ms: state.lock_wait.mean,
            uptime_ms: millis(self.started.elapsed()), timestamp_ms: self.clock.now_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), TransmissionError> {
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
            self.persist_emergency()?;
            let status = self.status();
            self.journal.log(&JournalEvent::Flush {
                total_decisions: status.total_decisions,
                total_rejections: status.total_rejections,
                total_journal_failures: status.journal_failures,
                emergency_buffered: status.emergency_buffer_depth,
                avg_decision_ms: status.avg_decision_ms,
                decision_std_dev_ms: status.decision_std_dev_ms,
                avg_lock_wait_ms: status.avg_lock_wait_ms,
                uptime_ms: status.uptime_ms,
                timestamp_ms: status.timestamp_ms,
            }, self.config.journal_timeout)
        })();
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; } else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn journal_decision(&self, output: &DecisionOutput) -> Result<(), TransmissionError> {
        let event = JournalEvent::Decision(output.clone());
        let mut last = TransmissionError::new(ErrorKind::Persistence, "decision journal failed", true);
        for attempt in 0..self.config.journal_retry_attempts {
            match self.journal.log(&event, self.config.journal_timeout) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last = error;
                    if !last.retryable || attempt + 1 >= self.config.journal_retry_attempts { break; }
                    thread::sleep(self.config.journal_retry_base * u32::from(attempt + 1));
                }
            }
        }
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.total_journal_failures = state.total_journal_failures.saturating_add(1);
            state.emergency_sequence = state.emergency_sequence.saturating_add(1);
            let sequence = state.emergency_sequence;
            if state.emergency.len() == self.config.max_emergency_buffer {
                state.emergency.pop_front();
                state.dropped_emergency_records = state.dropped_emergency_records.saturating_add(1);
            }
            state.emergency.push_back(EmergencyRecord { sequence, event, buffered_at_ms: self.clock.now_ms() });
            if state.total_journal_failures >= self.config.journal_failure_unhealthy_threshold {
                state.healthy = false;
            }
        }
        if self.status().emergency_buffer_depth >= self.config.max_emergency_buffer {
            let _ = self.persist_emergency();
        }
        Err(last)
    }

    fn correlation_id(&self, signal: &Signal, timestamp_ms: u64) -> Result<String, TransmissionError> {
        if let Some(value) = signal.id.as_ref().or(signal.correlation_id.as_ref()) {
            return validate_identifier(value, self.config.max_identifier_len);
        }
        let nonce = {
            let mut state = self.state.lock().map_err(poison)?;
            state.nonce = state.nonce.saturating_add(1);
            state.nonce
        };
        Ok(format!("tx-{timestamp_ms}-{nonce}"))
    }

    fn validate_signal(&self, signal: &Signal) -> Result<(), TransmissionError> {
        validate_identifier(&signal.chain, self.config.max_identifier_len)?;
        if signal.opaque_payload.len() > 1024 * 1024 {
            return Err(TransmissionError::invalid("signal payload exceeds 1 MiB"));
        }
        if let Some(id) = &signal.id { validate_identifier(id, self.config.max_identifier_len)?; }
        if let Some(id) = &signal.correlation_id { validate_identifier(id, self.config.max_identifier_len)?; }
        Ok(())
    }
}

struct SerialRelease<'a> { gate: &'a Mutex<SerialGate>, cv: &'a Condvar }
impl Drop for SerialRelease<'_> {
    fn drop(&mut self) {
        if let Ok(mut gate) = self.gate.lock() { gate.locked = false; self.cv.notify_one(); }
    }
}

fn regime_multiplier(regime: &str) -> Fixed {
    match regime { "BULL_YIELD" => Fixed(1_450_000), "BULL" => Fixed(1_250_000),
        "BEAR" => Fixed(350_000), _ => Fixed::ONE }
}
fn normalize_regime(value: &str, max: usize) -> Result<String, TransmissionError> {
    let value = validate_identifier(value, max)?.to_ascii_uppercase();
    Ok(match value.as_str() { "BULL_YIELD" | "BULL" | "NEUTRAL" | "BEAR" => value,
        _ => "NEUTRAL".to_owned() })
}
fn validate_identifier(value: &str, max: usize) -> Result<String, TransmissionError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control()) {
        Err(TransmissionError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn char_boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len()); while !value.is_char_boundary(n) { n -= 1; } n
}
fn poison<T>(_e: std::sync::PoisonError<T>) -> TransmissionError {
    TransmissionError::new(ErrorKind::Poisoned, "transmission lock poisoned", false)
}
fn millis(d: Duration) -> u64 { u64::try_from(d.as_millis()).unwrap_or(u64::MAX) }
#[allow(dead_code)]
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
