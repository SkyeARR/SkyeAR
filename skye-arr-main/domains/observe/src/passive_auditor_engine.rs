//! Passive, deterministic system auditor.
//!
//! Audits registered adapters without mutating them. Critical findings are hashed
//! and journaled; failed journal writes are retained in a bounded emergency buffer.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.7-rust";

#[derive(Clone, Debug)]
pub struct AuditorPolicy {
    pub audit_timeout: Duration,
    pub stale_data_threshold: Duration,
    pub maximum_findings: usize,
    pub maximum_emergency_entries: usize,
    pub retained_after_overflow: usize,
    pub journal_timeout: Duration,
}
impl Default for AuditorPolicy {
    fn default() -> Self {
        Self { audit_timeout: Duration::from_secs(25),
            stale_data_threshold: Duration::from_secs(120), maximum_findings: 200,
            maximum_emergency_entries: 300, retained_after_overflow: 100,
            journal_timeout: Duration::from_secs(2) }
    }
}
#[derive(Clone, Debug)]pub struct AuditorError(pub String);
#[derive(Clone, Debug)]pub struct AdapterSnapshot {
    pub timestamp_wall_ms: Option<u64>,
    pub native_balance_atomic: u128,
    pub native_price_quote_atomic: u128,
    pub quote_scale: u128,
    pub drawdown_ppm: u32,
}
#[derive(Clone, Debug)]pub struct HierarchyStatus {
    pub level: u8, pub principal_market_id: Option<String>,
}
pub trait AuditableAdapter: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn snapshot(&self, timeout: Duration) -> Result<Option<AdapterSnapshot>,AuditorError>;
    fn is_running(&self, timeout: Duration) -> Result<bool,AuditorError>;
    fn hierarchy_status(&self, timeout: Duration) -> Result<Option<HierarchyStatus>,AuditorError>;
    fn close(&self, timeout: Duration) -> Result<(),AuditorError>;
}
#[derive(Clone, Debug)]pub struct ChainProfile {
    pub minimum_capital_quote_atomic: u128,
    pub maximum_drawdown_ppm: u32,
}
pub trait ChainProfileSource: Send + Sync + 'static {
    fn profile(&self, chain: &str) -> Result<ChainProfile,AuditorError>;
}
pub trait Digest: Send + Sync + 'static {
    fn digest_hex(&self, bytes: &[u8]) -> Result<String,AuditorError>;
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(),AuditorError>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Severity { Critical, High, Medium, Low, Ok }
#[derive(Clone, Debug)]pub struct Finding {
    pub adapter: String, pub check: String, pub severity: Severity,
    pub message: String, pub timestamp_wall_ms: u64,
}
#[derive(Clone, Debug)]pub struct AuditSummary {
    pub total: usize, pub issues: usize, pub by_severity: BTreeMap<String,usize>,
}
#[derive(Clone, Debug)]pub struct AuditReport {
    pub findings: Vec<Finding>, pub summary: AuditSummary,
    pub latency_ms: u64, pub audit_id: u64,
}
#[derive(Clone, Debug)]pub struct EmergencyEntry {
    pub critical_findings: Vec<Finding>, pub wall_ms: u64,
}
#[derive(Clone, Debug)]pub enum JournalEvent {
    Initialized { chain: String, adapters: usize, wall_ms: u64, mono_ms: u64 },
    AuditCompleted { audit_id: u64, findings: usize, issues: usize,
        critical_count: usize, critical_hash: Option<String>, audit_ms: u64,
        wall_ms: u64, mono_ms: u64 },
    Flushed { total_audits: u64, emergency_buffer_size: usize,
        wall_ms: u64, mono_ms: u64 },
}
#[derive(Clone, Debug, Default)]pub struct RunningMoments {
    pub count: u64, pub mean_milli: i128, pub m2_milli_squared: u128,
}
impl RunningMoments {
    fn push(&mut self, value: u64) {
        let value = i128::from(value) * 1000; self.count += 1;
        let d = value - self.mean_milli; self.mean_milli += d / i128::from(self.count);
        let d2 = value - self.mean_milli; self.m2_milli_squared += d.saturating_mul(d2).unsigned_abs();
    }
}
#[derive(Clone, Debug)]pub struct AuditorStatus {
    pub component: &'static str, pub version: &'static str, pub healthy: bool,
    pub active_chain: String, pub registered_adapters: usize, pub total_audits: u64,
    pub average_audit_ms_milli: i128, pub emergency_buffer_size: usize,
    pub shutting_down: bool, pub uptime_ms: u64, pub wall_ms: u64,
}
struct State {
    adapters: BTreeMap<String,Arc<dyn AuditableAdapter>>,
    emergency: VecDeque<EmergencyEntry>, audits: u64, latency: RunningMoments,
    healthy: bool, auditing: bool, shutting_down: bool,
    flush: Option<Result<(),AuditorError>>,
}
pub struct PassiveAuditorEngine {
    chain: String, profiles: Arc<dyn ChainProfileSource>, digest: Arc<dyn Digest>,
    journal: Arc<dyn Journal>, policy: AuditorPolicy, state: Mutex<State>, started: Instant,
}
impl PassiveAuditorEngine {
    pub fn new(chain: &str, profiles: Arc<dyn ChainProfileSource>, digest: Arc<dyn Digest>,
        journal: Arc<dyn Journal>, policy: AuditorPolicy) -> Result<Self,AuditorError> {
        if chain.trim().is_empty() || policy.audit_timeout.is_zero()
            || policy.maximum_findings == 0 || policy.maximum_emergency_entries == 0 {
            return Err(AuditorError("invalid auditor configuration".into()));
        }
        let engine = Self { chain: chain.trim().to_ascii_lowercase(), profiles, digest,
            journal, policy, state: Mutex::new(State { adapters: BTreeMap::new(),
                emergency: VecDeque::new(), audits: 0, latency: RunningMoments::default(),
                healthy: true, auditing: false, shutting_down: false, flush: None }),
            started: Instant::now() };
        engine.journal.append(&JournalEvent::Initialized { chain: engine.chain.clone(),
            adapters: 0, wall_ms: wall(), mono_ms: ms(engine.started.elapsed()) },
            engine.policy.journal_timeout)?;
        Ok(engine)
    }
    pub fn register_adapter(&self, name: &str, adapter: Arc<dyn AuditableAdapter>) -> bool {
        let name = name.trim().to_ascii_lowercase(); if name.is_empty() { return false; }
        self.state.lock().map(|mut s| { s.adapters.insert(name,adapter); true }).unwrap_or(false)
    }
    pub fn run_all(&self) -> Result<AuditReport,AuditorError> {
        let started = Instant::now();
        let adapters = { let mut s=self.state.lock().map_err(|_|AuditorError("lock poisoned".into()))?;
            if s.shutting_down { return Err(AuditorError("auditor shutting down".into())); }
            if s.auditing { return Err(AuditorError("audit already running".into())); }
            s.auditing = true; s.audits += 1; s.adapters.values().cloned().collect::<Vec<_>>() };
        let audit_id = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).audits;
        let profile = self.profiles.profile(&self.chain).unwrap_or(ChainProfile {
            minimum_capital_quote_atomic: 100, maximum_drawdown_ppm: 200_000 });
        let mut findings = Vec::new();
        for adapter in adapters {
            findings.extend(self.audit_one(adapter.as_ref(), &profile));
            if findings.len() >= self.policy.maximum_findings { break; }
        }
        findings.truncate(self.policy.maximum_findings);
        findings.sort_by_key(|f| f.severity);
        let summary = summarize(&findings);
        let latency = ms(started.elapsed());
        let critical = findings.iter().filter(|f|f.severity==Severity::Critical).cloned().collect::<Vec<_>>();
        let hash = if critical.is_empty() { None } else {
            let payload = critical.iter().map(|f|f.check.as_str()).collect::<Vec<_>>().join("|");
            Some(self.digest.digest_hex(payload.as_bytes())?.chars().take(16).collect())
        };
        let event = JournalEvent::AuditCompleted { audit_id, findings: findings.len(),
            issues: summary.issues, critical_count: critical.len(), critical_hash: hash,
            audit_ms: latency, wall_ms: wall(), mono_ms: ms(self.started.elapsed()) };
        if self.journal.append(&event,self.policy.journal_timeout).is_err() {
            let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            s.emergency.push_back(EmergencyEntry { critical_findings: critical, wall_ms: wall() });
            if s.emergency.len() > self.policy.maximum_emergency_entries {
                while s.emergency.len() > self.policy.retained_after_overflow { s.emergency.pop_front(); }
            }
        }
        let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()); s.latency.push(latency); s.auditing=false;
        Ok(AuditReport { findings, summary, latency_ms: latency, audit_id })
    }
    fn audit_one(&self, adapter: &dyn AuditableAdapter, profile: &ChainProfile) -> Vec<Finding> {
        let mut out=Vec::new(); let name=adapter.name().to_owned();
        let snapshot=adapter.snapshot(self.policy.audit_timeout).ok().flatten();
        if let Some(s)=&snapshot { if let Some(ts)=s.timestamp_wall_ms {
            if wall().saturating_sub(ts)>ms(self.policy.stale_data_threshold) {
                out.push(finding(&name,"STALE_SNAPSHOT",Severity::Critical,"snapshot is stale"));
            }}}
        let running=adapter.is_running(self.policy.audit_timeout).unwrap_or(false);
        out.push(finding(&name,"PROCESS_HEALTH",if running{Severity::Ok}else{Severity::High},if running{"adapter is running"}else{"adapter is offline"}));
        let Some(snapshot)=snapshot else { out.push(finding(&name,"SNAPSHOT_UNAVAILABLE",Severity::Critical,"snapshot unavailable")); return out; };
        let notional=snapshot.native_balance_atomic.saturating_mul(snapshot.native_price_quote_atomic)/snapshot.quote_scale.max(1);
        if notional<profile.minimum_capital_quote_atomic { out.push(finding(&name,"CAPITAL_LOW",Severity::Critical,"capital below configured minimum")); }
        if snapshot.drawdown_ppm>profile.maximum_drawdown_ppm { out.push(finding(&name,"DRAWDOWN_HIGH",Severity::High,"drawdown above configured maximum")); }
        if let Ok(Some(h))=adapter.hierarchy_status(self.policy.audit_timeout) { if h.level>1 {
            out.push(finding(&name,"HIERARCHY_DEGRADATION",if h.level==3{Severity::Critical}else{Severity::High},"valuation hierarchy degraded"));
        }} out
    }
    pub fn emergency_buffer(&self)->Vec<EmergencyEntry>{self.state.lock().map(|s|s.emergency.iter().cloned().collect()).unwrap_or_default()}
    pub fn status(&self)->AuditorStatus{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());AuditorStatus{component:"PassiveAuditorEngine",version:VERSION,healthy:s.healthy&&!s.shutting_down,active_chain:self.chain.clone(),registered_adapters:s.adapters.len(),total_audits:s.audits,average_audit_ms_milli:s.latency.mean_milli,emergency_buffer_size:s.emergency.len(),shutting_down:s.shutting_down,uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
    pub fn flush(&self)->Result<(),AuditorError>{let adapters={let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;s.adapters.values().cloned().collect::<Vec<_>>()};for a in adapters{let _=a.close(self.policy.audit_timeout);}let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());let event=JournalEvent::Flushed{total_audits:s.audits,emergency_buffer_size:s.emergency.len(),wall_ms:wall(),mono_ms:ms(self.started.elapsed())};drop(s);let r=self.journal.append(&event,self.policy.journal_timeout);self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush=Some(r.clone());r}
}
fn finding(adapter:&str,check:&str,severity:Severity,message:&str)->Finding{Finding{adapter:adapter.into(),check:check.into(),severity,message:message.into(),timestamp_wall_ms:wall()}}
fn summarize(f:&[Finding])->AuditSummary{let mut map=BTreeMap::new();for v in f{*map.entry(format!("{:?}",v.severity)).or_insert(0)+=1;}AuditSummary{total:f.len(),issues:f.iter().filter(|v|v.severity!=Severity::Ok).count(),by_severity:map}}
fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}
