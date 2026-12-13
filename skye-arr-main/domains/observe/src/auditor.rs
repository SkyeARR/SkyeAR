//! Hardened Rust rewrite of `auditor/engine.js` v2.7.
//!
//! Intended behavior
//! -----------------
//! Registers bounded health adapters, audits them concurrently with per-adapter
//! deadlines, detects stale snapshots, offline processes, low capital, and excessive
//! drawdown, optionally performs allow-listed remediation, summarizes findings,
//! journals compact audit results, buffers failed journal records, and shuts down
//! adapters with terminal, idempotent semantics.
//!
//! Runtime characteristics
//! -----------------------
//! For A adapters and F returned findings, an audit performs O(A + F log F) local
//! work. Adapter checks execute concurrently, so wall time is bounded primarily by
//! the configured per-adapter timeout. Emergency persistence is O(E), with E bounded.
//! Memory is O(A + F + E), all subject to configured limits.
//!
//! Hardening corrections
//! ---------------------
//! Replaces dynamic module loading with explicit adapter registration, validates all
//! names and numeric snapshot fields, prevents NaN values from bypassing checks,
//! bounds adapters/findings/emergency records, uses integer USD micro-units for
//! capital checks, limits remediation to typed actions, separates monotonic live
//! timing from wall-clock audit data, does not hold state locks during adapter I/O,
//! retains emergency records until atomic persistence succeeds, reports adapter
//! timeouts as findings, and makes shutdown terminal and idempotent.
//!
//! Posture: Audits injected health adapters. skye does not start it. A finding is not a halt of the desk and not a broadcast.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "2.7-rust";

#[derive(Clone, Debug)]
#[doc = "Auditor Config."] pub struct AuditorConfig {
    #[doc = "Audit timeout."] pub audit_timeout: Duration,
    #[doc = "Adapter close timeout."] pub adapter_close_timeout: Duration,
    #[doc = "Stale data threshold."] pub stale_data_threshold: Duration,
    #[doc = "Max findings per run."] pub max_findings_per_run: usize,
    #[doc = "Max adapters."] pub max_adapters: usize,
    #[doc = "Max emergency records."] pub max_emergency_records: usize,
    #[doc = "Journal retry attempts."] pub journal_retry_attempts: u8,
    #[doc = "Journal retry base."] pub journal_retry_base: Duration,
    #[doc = "Persistence timeout."] pub persistence_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for AuditorConfig {
    fn default() -> Self {
        Self {
            audit_timeout: Duration::from_secs(25),
            adapter_close_timeout: Duration::from_secs(3),
            stale_data_threshold: Duration::from_secs(120),
            max_findings_per_run: 200,
            max_adapters: 256,
            max_emergency_records: 300,
            journal_retry_attempts: 3,
            journal_retry_base: Duration::from_millis(50),
            persistence_timeout: Duration::from_secs(2),
            max_identifier_len: 128,
        }
    }
}
impl AuditorConfig {
    fn validate(mut self) -> Result<Self, AuditorError> {
        if self.audit_timeout.is_zero() || self.persistence_timeout.is_zero()
            || self.adapter_close_timeout.is_zero()
        { return Err(AuditorError::invalid("timeouts must be positive")); }
        self.max_findings_per_run = self.max_findings_per_run.clamp(1, 10_000);
        self.max_adapters = self.max_adapters.clamp(1, 10_000);
        self.max_emergency_records = self.max_emergency_records.clamp(1, 100_000);
        self.journal_retry_attempts = self.journal_retry_attempts.clamp(1, 10);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 1_024);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind { #[doc = "Invalid Input."] InvalidInput, #[doc = "Capacity."] Capacity, #[doc = "Timeout."] Timeout, #[doc = "Adapter."] Adapter, #[doc = "Persistence."] Persistence, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned, #[doc = "Internal."] Internal }
#[derive(Clone, Debug)]
#[doc = "Auditor Error."] pub struct AuditorError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl AuditorError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message, false) }
}
impl fmt::Display for AuditorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for AuditorError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[doc = "Severity."] pub enum Severity { #[doc = "Critical."] Critical, #[doc = "High."] High, #[doc = "Medium."] Medium, #[doc = "Low."] Low, #[doc = "Ok."] Ok }
#[derive(Clone, Debug)]
#[doc = "Remediation."] pub enum Remediation { #[doc = "Add Funds."] AddFunds, #[doc = "Review Strategy."] ReviewStrategy, #[doc = "Restart Process."] RestartProcess }
#[derive(Clone, Debug)]
#[doc = "Finding."] pub struct Finding {
    #[doc = "Adapter."] pub adapter: String,
    #[doc = "Check."] pub check: &'static str,
    #[doc = "Severity."] pub severity: Severity,
    #[doc = "Message."] pub message: String,
    #[doc = "Remediation."] pub remediation: Option<Remediation>,
    #[doc = "Auto fixable."] pub auto_fixable: bool,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

#[derive(Clone, Debug)]
#[doc = "Adapter Snapshot."] pub struct AdapterSnapshot {
    #[doc = "Timestamp ms."] pub timestamp_ms: u64,
    #[doc = "Native balance atomic."] pub native_balance_atomic: u128,
    #[doc = "Native price microusd."] pub native_price_microusd: u128,
    #[doc = "Native decimals."] pub native_decimals: u8,
    #[doc = "Drawdown bps."] pub drawdown_bps: u32,
}
impl AdapterSnapshot {
    fn notional_microusd(&self) -> Result<u128, AuditorError> {
        if self.native_decimals > 38 || self.native_price_microusd == 0 {
            return Err(AuditorError::invalid("invalid snapshot denomination or price"));
        }
        let divisor = 10_u128.checked_pow(u32::from(self.native_decimals))
            .ok_or_else(|| AuditorError::invalid("native decimal scaling overflow"))?;
        self.native_balance_atomic.checked_mul(self.native_price_microusd)
            .map(|x| x / divisor)
            .ok_or_else(|| AuditorError::invalid("notional calculation overflow"))
    }
}

#[doc = "Contract for audit adapter."] pub trait AuditAdapter: Send + Sync + 'static {
    #[doc = "Snapshot."] fn snapshot(&self) -> Result<AdapterSnapshot, AuditorError>;
    #[doc = "Is running."] fn is_running(&self) -> Result<bool, AuditorError>;
    #[doc = "Perform action."] fn perform_action(&self, _action: &Remediation) -> Result<(), AuditorError> {
        Err(AuditorError::new(ErrorKind::Adapter, "remediation unsupported", false))
    }
    #[doc = "Close."] fn close(&self) -> Result<(), AuditorError> { Ok(()) }
}

#[derive(Clone, Debug)]
#[doc = "Chain Profile."] pub struct ChainProfile {
    #[doc = "Min capital microusd."] pub min_capital_microusd: u128,
    #[doc = "Max drawdown bps."] pub max_drawdown_bps: u32,
}
impl Default for ChainProfile {
    fn default() -> Self { Self { min_capital_microusd: 100_000_000, max_drawdown_bps: 2_000 } }
}
#[doc = "Contract for chain profile provider."] pub trait ChainProfileProvider: Send + Sync + 'static {
    #[doc = "Active chain."] fn active_chain(&self) -> Result<String, AuditorError>;
    #[doc = "Profile."] fn profile(&self, chain: &str) -> Result<ChainProfile, AuditorError>;
}

#[derive(Clone, Debug, Default)]
#[doc = "Audit Summary."] pub struct AuditSummary {
    #[doc = "Total."] pub total: usize,
    #[doc = "Issues."] pub issues: usize,
    #[doc = "By severity."] pub by_severity: BTreeMap<Severity, usize>,
}
#[derive(Clone, Debug)]
#[doc = "Audit Result."] pub struct AuditResult {
    #[doc = "Findings."] pub findings: Vec<Finding>,
    #[doc = "Summary."] pub summary: AuditSummary,
    #[doc = "Latency ms."] pub latency_ms: u64,
    #[doc = "Auto fix."] pub auto_fix: bool,
    #[doc = "Audit id."] pub audit_id: u64,
    #[doc = "Domain timestamp ms."] pub domain_timestamp_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Init."] Init { #[doc = "Version."] version: &'static str, #[doc = "Chain."] chain: String, #[doc = "Adapters."] adapters: usize, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Audit Completed."] AuditCompleted {
        #[doc = "Version."] version: &'static str, #[doc = "Audit id."] audit_id: u64, #[doc = "Total findings."] total_findings: usize,
        #[doc = "Issues."] issues: usize, #[doc = "Critical count."] critical_count: usize, #[doc = "Critical fingerprint."] critical_fingerprint: Option<u64>,
        #[doc = "Audit ms."] audit_ms: u64, #[doc = "Wall ms."] wall_ms: u64,
    },
    #[doc = "Flush."] Flush { #[doc = "Version."] version: &'static str, #[doc = "Total audits."] total_audits: u64, #[doc = "Wall ms."] wall_ms: u64 },
}
#[derive(Clone, Debug)]
#[doc = "Emergency Record."] pub struct EmergencyRecord { #[doc = "Sequence."] pub sequence: u64, #[doc = "Event."] pub event: JournalEvent, #[doc = "Critical findings."] pub critical_findings: Vec<Finding> }

#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), AuditorError>;
}
#[doc = "Contract for emergency store."] pub trait EmergencyStore: Send + Sync + 'static {
    #[doc = "Append atomic."] fn append_atomic(&self, records: &[EmergencyRecord], timeout: Duration) -> Result<(), AuditorError>;
}
#[doc = "Contract for domain clock."] pub trait DomainClock: Send + Sync + 'static { #[doc = "Now ms."] fn now_ms(&self) -> u64; }

#[derive(Clone, Debug)]
#[doc = "Auditor Status."] pub struct AuditorStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool,
    #[doc = "Last critical count."] pub last_critical_count: usize,
    #[doc = "Active chain."] pub active_chain: String,
    #[doc = "Registered adapters."] pub registered_adapters: usize,
    #[doc = "Total audits."] pub total_audits: u64,
    #[doc = "Avg audit ms."] pub avg_audit_ms: f64,
    #[doc = "Emergency buffer depth."] pub emergency_buffer_depth: usize,
    #[doc = "Dropped emergency records."] pub dropped_emergency_records: u64,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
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
}
struct State {
    healthy: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flushed: bool,
    audit_count: u64,
    last_critical_count: usize,
    last_audit: Option<Instant>,
    latency: Welford,
    emergency: VecDeque<EmergencyRecord>,
    emergency_sequence: u64,
    dropped_emergency_records: u64,
}

#[doc = "Auditor."] pub struct Auditor<J: Journal, E: EmergencyStore, C: DomainClock, P: ChainProfileProvider> {
    journal: Arc<J>, emergency_store: Arc<E>, clock: Arc<C>, profiles: Arc<P>,
    config: AuditorConfig, active_chain: String,
    adapters: RwLock<HashMap<String, Arc<dyn AuditAdapter>>>,
    state: Mutex<State>, flush_cv: Condvar, started: Instant,
}

impl<J: Journal, E: EmergencyStore, C: DomainClock, P: ChainProfileProvider> Auditor<J, E, C, P> {
    #[doc = "New."] pub fn new(journal: Arc<J>, emergency_store: Arc<E>, clock: Arc<C>, profiles: Arc<P>, config: AuditorConfig)
        -> Result<Self, AuditorError>
    {
        let config = config.validate()?;
        let active_chain = validate_identifier(&profiles.active_chain()?, config.max_identifier_len)?;
        let auditor = Self {
            journal, emergency_store, clock, profiles, config, active_chain,
            adapters: RwLock::new(HashMap::new()),
            state: Mutex::new(State { healthy: true, shutting_down: false, flush_in_progress: false,
                flushed: false, audit_count: 0, last_critical_count: 0, last_audit: None,
                latency: Welford::default(), emergency: VecDeque::new(), emergency_sequence: 0,
                dropped_emergency_records: 0 }),
            flush_cv: Condvar::new(), started: Instant::now(),
        };
        auditor.journal.log(&JournalEvent::Init { version: SCHEMA_VERSION,
            chain: auditor.active_chain.clone(), adapters: 0, wall_ms: auditor.clock.now_ms() },
            auditor.config.persistence_timeout)?;
        Ok(auditor)
    }

    #[doc = "Register adapter."] pub fn register_adapter(&self, name: &str, adapter: Arc<dyn AuditAdapter>) -> Result<(), AuditorError> {
        let name = validate_identifier(name, self.config.max_identifier_len)?.to_ascii_lowercase();
        let state = self.state.lock().map_err(poison)?;
        if state.shutting_down { return Err(AuditorError::new(ErrorKind::ShuttingDown, "auditor is shut down", false)); }
        drop(state);
        let mut adapters = self.adapters.write().map_err(poison)?;
        if !adapters.contains_key(&name) && adapters.len() >= self.config.max_adapters {
            return Err(AuditorError::new(ErrorKind::Capacity, "adapter capacity reached", false));
        }
        if adapters.insert(name, adapter).is_some() {
            return Err(AuditorError::new(ErrorKind::InvalidInput, "duplicate adapter name", false));
        }
        Ok(())
    }

    #[doc = "Run all."] pub fn run_all(&self, auto_fix: bool, timeout: Option<Duration>) -> Result<AuditResult, AuditorError> {
        { let state = self.state.lock().map_err(poison)?; if state.shutting_down {
            return Err(AuditorError::new(ErrorKind::ShuttingDown, "auditor is shut down", false));
        }}
        let started = Instant::now();
        let domain_ts = self.clock.now_ms();
        let profile = self.profiles.profile(&self.active_chain)?;
        let adapters: Vec<_> = self.adapters.read().map_err(poison)?.iter()
            .map(|(name, adapter)| (name.clone(), Arc::clone(adapter))).collect();
        let timeout = timeout.unwrap_or(self.config.audit_timeout).min(self.config.audit_timeout);
        let (tx, rx) = mpsc::channel();
        for (name, adapter) in &adapters {
            let name = name.clone(); let adapter = Arc::clone(adapter); let tx = tx.clone();
            let profile = profile.clone(); let stale = self.config.stale_data_threshold;
            thread::spawn(move || { let _ = tx.send(audit_adapter(name, adapter, profile, stale, auto_fix)); });
        }
        drop(tx);
        let deadline = Instant::now() + timeout;
        let mut findings = Vec::new();
        for _ in 0..adapters.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(mut result) => findings.append(&mut result),
                Err(_) => break,
            }
        }
        if findings.len() < adapters.len() {
            findings.push(finding("auditor", "AUDIT_TIMEOUT", Severity::High,
                "one or more adapter audits exceeded the deadline", None, false));
        }
        findings.sort_by_key(|f| f.severity);
        findings.truncate(self.config.max_findings_per_run);
        let summary = summarize(&findings);
        let latency_ms = millis(started.elapsed());
        let audit_id = {
            let mut state = self.state.lock().map_err(poison)?;
            state.audit_count = state.audit_count.saturating_add(1);
            state.last_audit = Some(Instant::now());
            state.latency.add(latency_ms as f64);
            state.last_critical_count = *summary.by_severity.get(&Severity::Critical).unwrap_or(&0);
            state.healthy = state.last_critical_count == 0;
            state.audit_count
        };
        let critical: Vec<_> = findings.iter().filter(|f| f.severity == Severity::Critical).cloned().collect();
        let event = JournalEvent::AuditCompleted { version: SCHEMA_VERSION, audit_id,
            total_findings: findings.len(), issues: summary.issues, critical_count: critical.len(),
            critical_fingerprint: fingerprint(&critical), audit_ms: latency_ms, wall_ms: domain_ts };
        if self.journal_with_retry(&event).is_err() { self.push_emergency(event, critical)?; }
        Ok(AuditResult { findings, summary, latency_ms, auto_fix, audit_id, domain_timestamp_ms: domain_ts })
    }

    #[doc = "Persist emergency."] pub fn persist_emergency(&self) -> Result<usize, AuditorError> {
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if batch.is_empty() { return Ok(0); }
        self.emergency_store.append_atomic(&batch, self.config.persistence_timeout)?;
        let last = batch.last().map(|x| x.sequence).unwrap_or(0);
        let mut state = self.state.lock().map_err(poison)?;
        while state.emergency.front().map(|x| x.sequence <= last).unwrap_or(false) { state.emergency.pop_front(); }
        Ok(batch.len())
    }

    #[doc = "Status."] pub fn status(&self) -> AuditorStatus {
        let state = match self.state.lock() { Ok(v) => v, Err(e) => e.into_inner() };
        AuditorStatus { component: "Auditor", version: SCHEMA_VERSION,
            healthy: state.healthy && !state.shutting_down, shutting_down: state.shutting_down,
            last_critical_count: state.last_critical_count, active_chain: self.active_chain.clone(),
            registered_adapters: self.adapters.read().map(|x| x.len()).unwrap_or(0),
            total_audits: state.audit_count, avg_audit_ms: state.latency.mean,
            emergency_buffer_depth: state.emergency.len(),
            dropped_emergency_records: state.dropped_emergency_records,
            uptime_ms: millis(self.started.elapsed()), wall_clock_ms: self.clock.now_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), AuditorError> {
        {
            let mut state = self.state.lock().map_err(poison)?;
            while state.flush_in_progress && !state.flushed { state = self.flush_cv.wait(state).map_err(poison)?; }
            if state.flushed { return Ok(()); }
            state.shutting_down = true; state.flush_in_progress = true;
        }
        let result = (|| {
            let adapters: Vec<_> = self.adapters.read().map_err(poison)?.values().cloned().collect();
            for adapter in adapters { close_with_timeout(adapter, self.config.adapter_close_timeout); }
            self.persist_emergency()?;
            let total = self.state.lock().map_err(poison)?.audit_count;
            self.journal.log(&JournalEvent::Flush { version: SCHEMA_VERSION,
                total_audits: total, wall_ms: self.clock.now_ms() }, self.config.persistence_timeout)
        })();
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false;
        if result.is_ok() { state.flushed = true; } else { state.healthy = false; }
        self.flush_cv.notify_all();
        result
    }

    fn journal_with_retry(&self, event: &JournalEvent) -> Result<(), AuditorError> {
        let mut last = AuditorError::new(ErrorKind::Persistence, "journal failed", true);
        for attempt in 0..self.config.journal_retry_attempts {
            match self.journal.log(event, self.config.persistence_timeout) {
                Ok(()) => return Ok(()),
                Err(error) => { last = error; if !last.retryable || attempt + 1 >= self.config.journal_retry_attempts { break; }
                    thread::sleep(self.config.journal_retry_base * u32::from(attempt + 1)); }
            }
        }
        Err(last)
    }
    fn push_emergency(&self, event: JournalEvent, critical: Vec<Finding>) -> Result<(), AuditorError> {
        let mut state = self.state.lock().map_err(poison)?;
        state.emergency_sequence = state.emergency_sequence.saturating_add(1);
        let sequence = state.emergency_sequence;
        if state.emergency.len() == self.config.max_emergency_records {
            state.emergency.pop_front();
            state.dropped_emergency_records = state.dropped_emergency_records.saturating_add(1);
            state.healthy = false;
        }
        state.emergency.push_back(EmergencyRecord { sequence, event, critical_findings: critical });
        Ok(())
    }
}

fn audit_adapter(name: String, adapter: Arc<dyn AuditAdapter>, profile: ChainProfile,
    stale: Duration, auto_fix: bool) -> Vec<Finding>
{
    let mut out = Vec::new();
    let running = adapter.is_running().unwrap_or(false);
    out.push(finding(&name, "PROCESS_HEALTH", if running { Severity::Ok } else { Severity::High },
        if running { "process running" } else { "process offline" },
        (!running).then_some(Remediation::RestartProcess), !running));
    let snapshot = match adapter.snapshot() {
        Ok(value) => value,
        Err(_) => { out.push(finding(&name, "SNAPSHOT_UNAVAILABLE", Severity::Critical,
            "snapshot unavailable", None, false)); return out; }
    };
    let age = unix_ms().saturating_sub(snapshot.timestamp_ms);
    if age > millis(stale) {
        out.push(finding(&name, "STALE_SNAPSHOT", Severity::Critical, "snapshot is stale", None, false));
    }
    match snapshot.notional_microusd() {
        Ok(value) if value < profile.min_capital_microusd => out.push(finding(&name, "CAPITAL_LOW",
            Severity::Critical, "capital below configured minimum", Some(Remediation::AddFunds), false)),
        Err(_) => out.push(finding(&name, "SNAPSHOT_INVALID", Severity::Critical,
            "snapshot contains invalid numeric values", None, false)),
        _ => {}
    }
    if snapshot.drawdown_bps > profile.max_drawdown_bps {
        out.push(finding(&name, "DRAWDOWN_HIGH", Severity::High,
            "drawdown exceeds configured maximum", Some(Remediation::ReviewStrategy), false));
    }
    if auto_fix {
        for item in out.iter().filter(|x| x.auto_fixable) {
            if let Some(action) = &item.remediation { let _ = adapter.perform_action(action); }
        }
    }
    out
}
fn close_with_timeout(adapter: Arc<dyn AuditAdapter>, timeout: Duration) {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || { let _ = tx.send(adapter.close()); });
    let _ = rx.recv_timeout(timeout);
}
fn finding(adapter: &str, check: &'static str, severity: Severity, message: &str,
    remediation: Option<Remediation>, auto_fixable: bool) -> Finding
{
    Finding { adapter: adapter.to_owned(), check, severity, message: message.to_owned(),
        remediation, auto_fixable, wall_clock_ms: unix_ms() }
}
fn summarize(findings: &[Finding]) -> AuditSummary {
    let mut by = BTreeMap::new();
    for finding in findings { *by.entry(finding.severity).or_insert(0) += 1; }
    AuditSummary { total: findings.len(), issues: findings.iter().filter(|x| x.severity != Severity::Ok).count(), by_severity: by }
}
fn fingerprint(findings: &[Finding]) -> Option<u64> {
    if findings.is_empty() { return None; }
    let mut hash = 0xcbf29ce484222325_u64;
    for item in findings {
        for byte in item.check.bytes().chain(item.adapter.bytes()) { hash ^= u64::from(byte); hash = hash.wrapping_mul(0x100000001b3); }
    }
    Some(hash)
}
fn validate_identifier(value: &str, max: usize) -> Result<String, AuditorError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|b| b.is_ascii_control() || matches!(b, b'/' | b'\\')) {
        Err(AuditorError::invalid("identifier is empty, oversized, or contains reserved characters"))
    } else { Ok(value.to_owned()) }
}
fn char_boundary(value: &str, max: usize) -> usize { let mut n = max.min(value.len()); while !value.is_char_boundary(n) { n -= 1; } n }
fn poison<T>(_e: std::sync::PoisonError<T>) -> AuditorError { AuditorError::new(ErrorKind::Poisoned, "auditor lock poisoned", false) }
fn millis(d: Duration) -> u64 { u64::try_from(d.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
