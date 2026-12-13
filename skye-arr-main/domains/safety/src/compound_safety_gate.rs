//! CompoundSafetyGate v1.2-rust: fail-closed compound safety decision authority.
//!
//! Posture: Fail-closed compound decision. skye does not call it. A true result is not AuthorizedPlan. The pipeline's SafetyAuthority is a separate trait.
use std::sync::{Arc,Condvar,Mutex};use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
#[doc = "VERSION."] pub const VERSION:&str="1.2-rust";#[doc = "PPM."] pub const PPM:u32=1_000_000;
#[derive(Clone,Debug)]#[doc = "Gate Policy."] pub struct GatePolicy{#[doc = "Journal timeout."] pub journal_timeout:Duration,#[doc = "Evaluation timeout."] pub evaluation_timeout:Duration,#[doc = "Throttle factor ppm."] pub throttle_factor_ppm:u32}impl Default for GatePolicy{fn default()->Self{Self{journal_timeout:Duration::from_secs(2),evaluation_timeout:Duration::from_secs(5),throttle_factor_ppm:500_000}}}
#[derive(Clone,Debug)]#[doc = "Gate Error."] pub struct GateError(pub String);#[derive(Clone,Debug)]#[doc = "Ledger Status."] pub struct LedgerStatus{#[doc = "Is breached."] pub is_breached:bool,#[doc = "Current score."] pub current_score:i128,#[doc = "Threshold."] pub threshold:i128,#[doc = "Entries in window."] pub entries_in_window:u64}#[derive(Clone,Debug)]#[doc = "Health Status."] pub struct HealthStatus{#[doc = "Is critical."] pub is_critical:bool,#[doc = "Drift score ppm."] pub drift_score_ppm:Option<u32>,#[doc = "Knowledge throughput ppm."] pub knowledge_throughput_ppm:Option<u32>}impl Default for HealthStatus{fn default()->Self{Self{is_critical:false,drift_score_ppm:None,knowledge_throughput_ppm:None}}}#[derive(Clone,Debug)]#[doc = "Regime Status."] pub struct RegimeStatus{#[doc = "Is unstable."] pub is_unstable:bool,#[doc = "Pressure ppm."] pub pressure_ppm:u32}
#[doc = "Contract for tombstone ledger."] pub trait TombstoneLedger:Send+Sync+'static{#[doc = "Status."] fn status(&self,timeout:Duration)->Result<LedgerStatus,GateError>;}#[doc = "Agent Health Filter."] pub trait AgentHealthFilter:Send+Sync+'static{#[doc = "Status."] fn status(&self,timeout:Duration)->Result<HealthStatus,GateError>;}#[doc = "Regime Detector."] pub trait RegimeDetector:Send+Sync+'static{#[doc = "Current regime."] fn current_regime(&self,timeout:Duration)->Result<RegimeStatus,GateError>;}#[doc = "Journal."] pub trait Journal:Send+Sync+'static{#[doc = "Append."] fn append(&self,event:&JournalEvent,timeout:Duration)->Result<(),GateError>;}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]#[doc = "Action."] pub enum Action{#[doc = "Hitl."] Hitl,#[doc = "Throttle."] Throttle,#[doc = "Continue."] Continue}#[derive(Clone,Debug)]#[doc = "Detail."] pub struct Detail{#[doc = "Tombstone score."] pub tombstone_score:Option<i128>,#[doc = "Threshold."] pub threshold:Option<i128>,#[doc = "Entries in window."] pub entries_in_window:Option<u64>,#[doc = "Drift score ppm."] pub drift_score_ppm:Option<u32>,#[doc = "Knowledge throughput ppm."] pub knowledge_throughput_ppm:Option<u32>,#[doc = "Regime pressure ppm."] pub regime_pressure_ppm:Option<u32>,#[doc = "Throttle factor ppm."] pub throttle_factor_ppm:Option<u32>,#[doc = "Error."] pub error:Option<String>}impl Detail{fn empty()->Self{Self{tombstone_score:None,threshold:None,entries_in_window:None,drift_score_ppm:None,knowledge_throughput_ppm:None,regime_pressure_ppm:None,throttle_factor_ppm:None,error:None}}}
#[derive(Clone,Debug)]#[doc = "Decision."] pub struct Decision{#[doc = "Action."] pub action:Action,#[doc = "Reason."] pub reason:Option<String>,#[doc = "Details."] pub details:Detail,#[doc = "Wall ms."] pub wall_ms:u64,#[doc = "Mono ms."] pub mono_ms:u64}
#[derive(Clone,Debug)]#[doc = "Journal Event."] pub enum JournalEvent{#[doc = "Initialized."] Initialized{#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64},#[doc = "Hitl."] Hitl{#[doc = "Reason."] reason:String,#[doc = "Details."] details:Detail,#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64},#[doc = "Flushed."] Flushed{#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64}}
#[derive(Clone,Debug)]#[doc = "Gate Status."] pub struct GateStatus{#[doc = "Component."] pub component:&'static str,#[doc = "Version."] pub version:&'static str,#[doc = "Healthy."] pub healthy:bool,#[doc = "Last action."] pub last_action:Action,#[doc = "Last reason."] pub last_reason:String,#[doc = "Last evaluation ms."] pub last_evaluation_ms:u64,#[doc = "Last evaluation wall ms."] pub last_evaluation_wall_ms:u64,#[doc = "Uptime ms."] pub uptime_ms:u64,#[doc = "Wall ms."] pub wall_ms:u64,#[doc = "Mono ms."] pub mono_ms:u64}
struct State{last_action:Action,last_reason:String,last_eval_ms:u64,last_eval_wall:u64,evaluating:bool,shutting_down:bool,flush:Option<Result<(),GateError>>}
#[doc = "Compound Safety Gate."] pub struct CompoundSafetyGate{ledger:Arc<dyn TombstoneLedger>,health:Option<Arc<dyn AgentHealthFilter>>,regime:Arc<dyn RegimeDetector>,journal:Arc<dyn Journal>,policy:GatePolicy,state:Mutex<State>,cv:Condvar,started:Instant}
impl CompoundSafetyGate{
 pub fn new(ledger:Arc<dyn TombstoneLedger>,health:Option<Arc<dyn AgentHealthFilter>>,regime:Arc<dyn RegimeDetector>,journal:Arc<dyn Journal>,policy:GatePolicy)->Result<Self,GateError>{if policy.journal_timeout.is_zero()||policy.evaluation_timeout.is_zero()||policy.throttle_factor_ppm>PPM{return Err(GateError("invalid safety-gate policy".into()))}let gate=Self{ledger,health,regime,journal,policy,state:Mutex::new(State{last_action:Action::Continue,last_reason:String::new(),last_eval_ms:0,last_eval_wall:0,evaluating:false,shutting_down:false,flush:None}),cv:Condvar::new(),started:Instant::now()};let _=gate.journal.append(&JournalEvent::Initialized{wall_ms:wall(),mono_ms:ms(gate.started.elapsed())},gate.policy.journal_timeout);Ok(gate)}
 pub fn evaluate(&self)->Decision{let started=Instant::now();{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if s.shutting_down{return decision(Action::Hitl,Some("shutting_down"),Detail::empty(),self.started.elapsed())}while s.evaluating&&!s.shutting_down{s=self.cv.wait(s).unwrap_or_else(|poisoned| poisoned.into_inner());}if s.shutting_down{return decision(Action::Hitl,Some("shutting_down"),Detail::empty(),self.started.elapsed())}s.evaluating=true;}let(result,journaled)=self.evaluate_inner();let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());s.evaluating=false;if journaled{s.last_action=result.action;s.last_reason=result.reason.clone().unwrap_or_default();s.last_eval_ms=ms(started.elapsed());s.last_eval_wall=result.wall_ms;}self.cv.notify_all();result} /// The bool reports whether the decision was durably journaled. A Hitl
 /// decision whose journal write failed stays Hitl but does not transition
 /// the recorded state: the gate remains halted on the previous record.
 fn evaluate_inner(&self)->(Decision,bool){let ledger=match self.ledger.status(self.policy.evaluation_timeout){Ok(v)=>v,Err(e)=>return self.failure(e)};let health=match &self.health{Some(h)=>match h.status(self.policy.evaluation_timeout){Ok(v)=>v,Err(e)=>return self.failure(e)},None=>HealthStatus::default()};let regime=match self.regime.current_regime(self.policy.evaluation_timeout){Ok(v)=>v,Err(e)=>return self.failure(e)};if ledger.is_breached{let mut d=Detail::empty();d.tombstone_score=Some(ledger.current_score);d.threshold=Some(ledger.threshold);d.entries_in_window=Some(ledger.entries_in_window);return self.hitl("TOMBSTONE_THRESHOLD",d)}if health.is_critical&&regime.is_unstable{let mut d=Detail::empty();d.drift_score_ppm=health.drift_score_ppm;d.knowledge_throughput_ppm=health.knowledge_throughput_ppm;d.regime_pressure_ppm=Some(regime.pressure_ppm);return self.hitl("HEALTH_REGIME_COMPOUND",d)}if regime.is_unstable&&!health.is_critical{let mut d=Detail::empty();d.throttle_factor_ppm=Some(self.policy.throttle_factor_ppm);d.regime_pressure_ppm=Some(regime.pressure_ppm);return(decision(Action::Throttle,Some("UNSTABLE_REGIME"),d,self.started.elapsed()),true)}(decision(Action::Continue,None,Detail::empty(),self.started.elapsed()),true)}
 fn hitl(&self,reason:&str,details:Detail)->(Decision,bool){let out=decision(Action::Hitl,Some(reason),details.clone(),self.started.elapsed());if self.journal.append(&JournalEvent::Hitl{reason:reason.into(),details,wall_ms:out.wall_ms,mono_ms:out.mono_ms},self.policy.journal_timeout).is_ok(){return(out,true)}let mut d=Detail::empty();d.error=Some("journal write failed; decision not recorded".into());(decision(Action::Hitl,Some(reason),d,self.started.elapsed()),false)}
 fn failure(&self,error:GateError)->(Decision,bool){let mut d=Detail::empty();d.error=Some(error.0);self.hitl("SAFETY_EVALUATION_FAILED",d)}
 pub fn get_skye_status(&self)->GateStatus{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());GateStatus{component:"CompoundSafetyGate",version:VERSION,healthy:!s.shutting_down,last_action:s.last_action,last_reason:s.last_reason.clone(),last_evaluation_ms:s.last_eval_ms,last_evaluation_wall_ms:s.last_eval_wall,uptime_ms:ms(self.started.elapsed()),wall_ms:wall(),mono_ms:ms(self.started.elapsed())}}
 pub fn flush(&self)->Result<(),GateError>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;while s.evaluating{s=self.cv.wait(s).unwrap_or_else(|poisoned| poisoned.into_inner());}drop(s);let r=self.journal.append(&JournalEvent::Flushed{wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout);self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush=Some(r.clone());r}}fn decision(action:Action,reason:Option<&str>,details:Detail,uptime:Duration)->Decision{Decision{action,reason:reason.map(str::to_owned),details,wall_ms:wall(),mono_ms:ms(uptime)}}fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod tests {
    use super::*;

    struct BreachedLedger;
    impl TombstoneLedger for BreachedLedger {
        fn status(&self, _timeout: Duration) -> Result<LedgerStatus,GateError> {
            Ok(LedgerStatus { is_breached: true, current_score: 5,
                threshold: 1, entries_in_window: 1 })
        }
    }
    struct CalmRegime;
    impl RegimeDetector for CalmRegime {
        fn current_regime(&self, _timeout: Duration) -> Result<RegimeStatus,GateError> {
            Ok(RegimeStatus { is_unstable: false, pressure_ppm: 0 })
        }
    }
    struct OkJournal;
    impl Journal for OkJournal {
        fn append(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(),GateError> { Ok(()) }
    }
    struct FailingJournal;
    impl Journal for FailingJournal {
        fn append(&self, _event: &JournalEvent, _timeout: Duration)
            -> Result<(),GateError> { Err(GateError("journal down".into())) }
    }

    fn gate(journal: Arc<dyn Journal>) -> CompoundSafetyGate {
        match CompoundSafetyGate::new(Arc::new(BreachedLedger), None, Arc::new(CalmRegime),
            journal, GatePolicy::default()) {
            Ok(g) => g,
            Err(_) => unreachable!("test gate must construct"),
        }
    }

    #[test]
    fn hitl_with_failed_journal_write_stays_halted_and_does_not_transition() {
        let gate = gate(Arc::new(FailingJournal));
        let decision = gate.evaluate();
        assert_eq!(decision.action, Action::Hitl);
        assert!(decision.details.error.is_some());
        // The recorded state must not transition: it keeps its initial record.
        assert_eq!(gate.get_skye_status().last_action, Action::Continue);
    }

    #[test]
    fn hitl_with_successful_journal_write_transitions_state() {
        let gate = gate(Arc::new(OkJournal));
        let decision = gate.evaluate();
        assert_eq!(decision.action, Action::Hitl);
        assert_eq!(gate.get_skye_status().last_action, Action::Hitl);
    }
}
