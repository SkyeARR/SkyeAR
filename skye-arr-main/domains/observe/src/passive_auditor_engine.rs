//! Passive, deterministic system auditor.
//!
//! Audits registered adapters without mutating them. Critical findings are hashed
//! and journaled; failed journal writes are retained in a bounded emergency buffer.
//!
//! Posture: Reads adapters and does not mutate them. Critical findings are hashed for the journal. That hash is not Ed25519 + ML-DSA-65. skye does not call it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.7-rust";

#[derive(Clone, Debug)]
#[doc = "Auditor Policy."] pub struct AuditorPolicy {
    #[doc = "Audit timeout."] pub audit_timeout: Duration,
    #[doc = "Stale data threshold."] pub stale_data_threshold: Duration,
    #[doc = "Maximum findings."] pub maximum_findings: usize,
    #[doc = "Maximum emergency entries."] pub maximum_emergency_entries: usize,
    #[doc = "Retained after overflow."] pub retained_after_overflow: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
}
impl Default for AuditorPolicy {
    fn default() -> Self {
        Self { audit_timeout: Duration::from_secs(25),
            stale_data_threshold: Duration::from_secs(120), maximum_findings: 200,
            maximum_emergency_entries: 300, retained_after_overflow: 100,
            journal_timeout: Duration::from_secs(2) }
    }
}
#[derive(Clone, Debug)]#[doc = "Auditor Error."] pub struct AuditorError(pub String);
#[derive(Clone, Debug)]#[doc = "Adapter Snapshot."] pub struct AdapterSnapshot {
    #[doc = "Timestamp wall ms."] pub timestamp_wall_ms: Option<u64>,
    #[doc = "Native balance atomic."] pub native_balance_atomic: u128,
    #[doc = "Native price quote atomic."] pub native_price_quote_atomic: u128,
    #[doc = "Quote scale."] pub quote_scale: u128,
    #[doc = "Drawdown ppm."] pub drawdown_ppm: u32,
}
#[derive(Clone, Debug)]#[doc = "Hierarchy Status."] pub struct HierarchyStatus {
    #[doc = "Level."] pub level: u8, #[doc = "Principal market id."] pub principal_market_id: Option<String>,
}
#[doc = "Contract for auditable adapter."] pub trait AuditableAdapter: Send + Sync + 'static {
    #[doc = "Name."] fn name(&self) -> &str;
    #[doc = "Snapshot."] fn snapshot(&self, timeout: Duration) -> Result<Option<AdapterSnapshot>,AuditorError>;
    #[doc = "Is running."] fn is_running(&self, timeout: Duration) -> Result<bool,AuditorError>;
    #[doc = "Hierarchy status."] fn hierarchy_status(&self, timeout: Duration) -> Result<Option<HierarchyStatus>,AuditorError>;
    #[doc = "Close."] fn close(&self, timeout: Duration) -> Result<(),AuditorError>;
}
#[derive(Clone, Debug)]#[doc = "Chain Profile."] pub struct ChainProfile {
    #[doc = "Minimum capital quote atomic."] pub minimum_capital_quote_atomic: u128,
    #[doc = "Maximum drawdown ppm."] pub maximum_drawdown_ppm: u32,
}
#[doc = "Contract for chain profile source."] pub trait ChainProfileSource: Send + Sync + 'static {
    #[doc = "Profile."] fn profile(&self, chain: &str) -> Result<ChainProfile,AuditorError>;
}
#[doc = "Contract for digest."] pub trait Digest: Send + Sync + 'static {
    #[doc = "Digest hex."] fn digest_hex(&self, bytes: &[u8]) -> Result<String,AuditorError>;
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(),AuditorError>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[doc = "Severity."] pub enum Severity { #[doc = "Critical."] Critical, #[doc = "High."] High, #[doc = "Medium."] Medium, #[doc = "Low."] Low, #[doc = "Ok."] Ok }
#[derive(Clone, Debug)]#[doc = "Finding."] pub struct Finding {
    #[doc = "Adapter."] pub adapter: String, #[doc = "Check."] pub check: String, #[doc = "Severity."] pub severity: Severity,
    #[doc = "Message."] pub message: String, #[doc = "Timestamp wall ms."] pub timestamp_wall_ms: u64,
}
#[derive(Clone, Debug)]#[doc = "Audit Summary."] pub struct AuditSummary {
    #[doc = "Total."] pub total: usize, #[doc = "Issues."] pub issues: usize, #[doc = "By severity."] pub by_severity: BTreeMap<String,usize>,
}
#[derive(Clone, Debug)]#[doc = "Audit Report."] pub struct AuditReport {
    #[doc = "Findings."] pub findings: Vec<Finding>, #[doc = "Summary."] pub summary: AuditSummary,
    #[doc = "Latency ms."] pub latency_ms: u64, #[doc = "Audit id."] pub audit_id: u64,
}
#[derive(Clone, Debug)]#[doc = "Emergency Entry."] pub struct EmergencyEntry {
    #[doc = "Critical findings."] pub critical_findings: Vec<Finding>, #[doc = "Wall ms."] pub wall_ms: u64,
}
#[derive(Clone, Debug)]#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Initialized."] Initialized { #[doc = "Chain."] chain: String, #[doc = "Adapters."] adapters: usize, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Audit Completed."] AuditCompleted { #[doc = "Audit id."] audit_id: u64, #[doc = "Findings."] findings: usize, #[doc = "Issues."] issues: usize,
        #[doc = "Critical count."] critical_count: usize, #[doc = "Critical hash."] critical_hash: Option<String>, #[doc = "Audit ms."] audit_ms: u64,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Total audits."] total_audits: u64, #[doc = "Emergency buffer size."] emergency_buffer_size: usize,
        #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[derive(Clone, Debug, Default)]#[doc = "Running Moments."] pub struct RunningMoments {
    #[doc = "Count."] pub count: u64, #[doc = "Mean milli."] pub mean_milli: i128, #[doc = "M2 milli squared."] pub m2_milli_squared: u128,
}
impl RunningMoments {
    fn push(&mut self, value: u64) {
        let value = i128::from(value) * 1000; self.count += 1;
        let d = value - self.mean_milli; self.mean_milli += d / i128::from(self.count);
        let d2 = value - self.mean_milli; self.m2_milli_squared += d.saturating_mul(d2).unsigned_abs();
    }
}
#[derive(Clone, Debug)]#[doc = "Auditor Status."] pub struct AuditorStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Active chain."] pub active_chain: String, #[doc = "Registered adapters."] pub registered_adapters: usize, #[doc = "Total audits."] pub total_audits: u64,
    #[doc = "Average audit ms milli."] pub average_audit_ms_milli: i128, #[doc = "Emergency buffer size."] pub emergency_buffer_size: usize,
    #[doc = "Shutting down."] pub shutting_down: bool, #[doc = "Uptime ms."] pub uptime_ms: u64, #[doc = "Wall ms."] pub wall_ms: u64,
}
struct State {
    adapters: BTreeMap<String,Arc<dyn AuditableAdapter>>,
    emergency: VecDeque<EmergencyEntry>, audits: u64, latency: RunningMoments,
    healthy: bool, auditing: bool, shutting_down: bool,
    flush: Option<Result<(),AuditorError>>,
}
#[doc = "Passive Auditor Engine."] pub struct PassiveAuditorEngine {
    chain: String, profiles: Arc<dyn ChainProfileSource>, digest: Arc<dyn Digest>,
    journal: Arc<dyn Journal>, policy: AuditorPolicy, state: Mutex<State>, started: Instant,
}
impl PassiveAuditorEngine {
    #[doc = "New."] pub fn new(chain: &str, profiles: Arc<dyn ChainProfileSource>, digest: Arc<dyn Digest>,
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
    #[doc = "Register adapter."] pub fn register_adapter(&self, name: &str, adapter: Arc<dyn AuditableAdapter>) -> bool {
        let name = name.trim().to_ascii_lowercase(); if name.is_empty() { return false; }
        self.state.lock().map(|mut s| { s.adapters.insert(name,adapter); true }).unwrap_or(false)
    }
    #[doc = "Run all."] pub fn run_all(&self) -> Result<AuditReport,AuditorError> {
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
    #[doc = "Emergency buffer."] pub fn emergency_buffer(&self)->Vec<EmergencyEntry>{self.state.lock().map(|s|s.emergency.iter().cloned().collect()).unwrap_or_default()}
    #[doc = "Status."] pub fn status(&self)->AuditorStatus{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());AuditorStatus{component:"PassiveAuditorEngine",version:VERSION,healthy:s.healthy&&!s.shutting_down,active_chain:self.chain.clone(),registered_adapters:s.adapters.len(),total_audits:s.audits,average_audit_ms_milli:s.latency.mean_milli,emergency_buffer_size:s.emergency.len(),shutting_down:s.shutting_down,uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
    #[doc = "Flush."] pub fn flush(&self)->Result<(),AuditorError>{let adapters={let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;s.adapters.values().cloned().collect::<Vec<_>>()};for a in adapters{let _=a.close(self.policy.audit_timeout);}let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());let event=JournalEvent::Flushed{total_audits:s.audits,emergency_buffer_size:s.emergency.len(),wall_ms:wall(),mono_ms:ms(self.started.elapsed())};drop(s);let r=self.journal.append(&event,self.policy.journal_timeout);self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush=Some(r.clone());r}}
fn finding(adapter:&str,check:&str,severity:Severity,message:&str)->Finding{Finding{adapter:adapter.into(),check:check.into(),severity,message:message.into(),timestamp_wall_ms:wall()}}
fn summarize(f:&[Finding])->AuditSummary{let mut map=BTreeMap::new();for v in f{*map.entry(format!("{:?}",v.severity)).or_insert(0)+=1;}AuditSummary{total:f.len(),issues:f.iter().filter(|v|v.severity!=Severity::Ok).count(),by_severity:map}}
fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}
