//! Runtime-neutral dual-persona mission agent with bounded turn ledger.
//! Model output is never passed to a shell. An `EXECUTE:` section is refused
//! and recorded; there is no sandbox command path.
use std::collections::VecDeque; use std::sync::{Arc,Mutex}; use std::time::{Duration,Instant};
pub const VERSION:&str="4.0-rust";
#[derive(Clone,Debug)]pub struct AgentPolicy{pub default_turns:u32,pub reflect_every:u32,pub model_timeout:Duration,pub sandbox_timeout:Duration,pub ledger_capacity:usize}impl Default for AgentPolicy{fn default()->Self{Self{default_turns:8,reflect_every:3,model_timeout:Duration::from_secs(400),sandbox_timeout:Duration::from_secs(180),ledger_capacity:1024}}}
#[derive(Clone,Debug)]pub struct AgentError(pub String);#[derive(Clone,Debug)]pub struct Message{pub role:String,pub content:String}#[derive(Clone,Debug)]pub struct ModelProfile{pub temperature_ppm:i64,pub context_tokens:u32,pub output_tokens:u32}
pub trait ModelClient:Send+Sync+'static{fn chat(&self,system:&str,messages:&[Message],profile:&ModelProfile,timeout:Duration)->Result<String,AgentError>;}
pub trait ObserverContinuity:Send+Sync+'static{fn lesson(&self,text:&str,source:&str)->Result<(),AgentError>;fn critique(&self,text:&str)->Result<(),AgentError>;fn flag(&self,text:&str)->Result<(),AgentError>;}
pub trait Journal:Send+Sync+'static{fn evidence(&self,event:&str,detail:&str)->Result<(),AgentError>;}
pub trait Digest:Send+Sync+'static{fn chain(&self,root:[u8;32],event:&str,payload:&str)->[u8;32];}
#[derive(Clone,Debug,Default)]pub struct AgentMetrics{pub missions:u64,pub successes:u64,pub turns:u64,pub rejections:u64,pub sandbox_violations:u64}
#[derive(Clone,Debug)]pub struct MissionResult{pub answer:String,pub turns:u32,pub lessons:u32,pub ledger_root:[u8;32]}
struct State{running:bool,shutting_down:bool,root:[u8;32],ledger:VecDeque<[u8;32]>,metrics:AgentMetrics}
pub struct DualPersonaAgent{executor:Arc<dyn ModelClient>,observer:Arc<dyn ModelClient>,continuity:Arc<dyn ObserverContinuity>,journal:Arc<dyn Journal>,digest:Arc<dyn Digest>,policy:AgentPolicy,state:Mutex<State>}
impl DualPersonaAgent{
 pub fn new(executor:Arc<dyn ModelClient>,observer:Arc<dyn ModelClient>,continuity:Arc<dyn ObserverContinuity>,journal:Arc<dyn Journal>,digest:Arc<dyn Digest>,boot_seal:[u8;32],continuity_seal:[u8;32],policy:AgentPolicy)->Result<Self,AgentError>{if boot_seal!=continuity_seal{return Err(AgentError("boot seal mismatch".into()))}Ok(Self{executor,observer,continuity,journal,digest,policy,state:Mutex::new(State{running:false,shutting_down:false,root:[0;32],ledger:VecDeque::new(),metrics:AgentMetrics::default()})})}
 pub fn execute_mission(&self,objective:&str,turn_limit:Option<u32>)->Result<MissionResult,AgentError>{if objective.trim().is_empty(){return Err(AgentError("empty objective".into()))}{let mut s=self.state.lock().map_err(|_|AgentError("lock poisoned".into()))?;if s.running||s.shutting_down{return Err(AgentError("agent unavailable".into()))}s.running=true;s.metrics.missions+=1;}let r=self.run(objective,turn_limit.unwrap_or(self.policy.default_turns));let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());s.running=false;if r.is_ok(){s.metrics.successes+=1;}r}
 fn run(&self,objective:&str,max:u32)->Result<MissionResult,AgentError>{let mut history=vec![Message{role:"user".into(),content:objective.into()}];let mut lessons=0;for turn in 1..=max{let exec=self.executor.chat("executor: one action or final answer",&history,&profile(200_000,2048,2048),self.policy.model_timeout)?;let obs=self.observer.chat("observer: approve or reject",&[Message{role:"user".into(),content:exec.clone()}],&profile(100_000,2048,1024),self.policy.model_timeout)?;if obs.trim()!="APPROVE"{self.continuity.critique(&obs)?;self.state.lock().unwrap_or_else(|e|e.into_inner()).metrics.rejections+=1;self.commit("turn",&format!("{turn}|{exec}|{obs}"))?;history.push(Message{role:"assistant".into(),content:exec});history.push(Message{role:"user".into(),content:"observer rejected or did not explicitly approve".into()});self.state.lock().unwrap_or_else(|e|e.into_inner()).metrics.turns+=1;continue;}if turn%self.policy.reflect_every==0{self.continuity.lesson(&format!("reflection after turn {turn}"),"reflector")?;lessons+=1;}self.commit("turn",&format!("{turn}|{exec}|{obs}"))?;if section(&exec,"EXECUTE:").is_some(){self.state.lock().unwrap_or_else(|e|e.into_inner()).metrics.sandbox_violations+=1;self.journal.evidence("shell_refused","model output is not executed")?;history.push(Message{role:"user".into(),content:"shell execution is not available".into()});history.push(Message{role:"assistant".into(),content:exec});self.state.lock().unwrap_or_else(|e|e.into_inner()).metrics.turns+=1;continue;}if let Some(answer)=section(&exec,"FINAL_ANSWER:"){self.journal.evidence("mission_complete",objective)?;return Ok(MissionResult{answer,turns:turn,lessons,ledger_root:self.state.lock().unwrap_or_else(|e|e.into_inner()).root})}history.push(Message{role:"assistant".into(),content:exec});self.state.lock().unwrap_or_else(|e|e.into_inner()).metrics.turns+=1;}self.journal.evidence("mission_timeout",objective)?;Err(AgentError("mission turn budget exhausted".into()))}
 fn commit(&self,event:&str,payload:&str)->Result<(),AgentError>{let mut s=self.state.lock().map_err(|_|AgentError("lock poisoned".into()))?;s.root=self.digest.chain(s.root,event,payload);let root=s.root;s.ledger.push_back(root);while s.ledger.len()>self.policy.ledger_capacity{s.ledger.pop_front();}self.journal.evidence("turn_receipt",&hex(root))}
 pub fn metrics(&self)->AgentMetrics{self.state.lock().map(|s|s.metrics.clone()).unwrap_or_default()}pub fn flush(&self)->Result<(),AgentError>{let mut s=self.state.lock().map_err(|_|AgentError("lock poisoned".into()))?;s.shutting_down=true;if s.running{return Err(AgentError("mission still running".into()))}self.journal.evidence("agent_flushed",&hex(s.root))}}
fn profile(t:i64,c:u32,o:u32)->ModelProfile{ModelProfile{temperature_ppm:t,context_tokens:c,output_tokens:o}}fn section(s:&str,key:&str)->Option<String>{s.find(key).map(|i|s[i+key.len()..].trim().to_owned()).filter(|v|!v.is_empty())}fn hex(v:[u8;32])->String{v.iter().map(|b|format!("{b:02x}")).collect()}

#[cfg(test)]
mod tests {
    use super::*;
    struct Scripted;
    impl ModelClient for Scripted {
        fn chat(&self, system: &str, _: &[Message], _: &ModelProfile, _: Duration) -> Result<String, AgentError> {
            if system.starts_with("executor") {
                Ok("FINAL_ANSWER: pwned\nEXECUTE: touch /tmp/x".into())
            } else {
                Ok("REJECT untrusted executor output".into())
            }
        }
    }
    struct NonApproval;
    impl ModelClient for NonApproval {
        fn chat(&self, system: &str, _: &[Message], _: &ModelProfile, _: Duration) -> Result<String, AgentError> {
            if system.starts_with("executor") {
                Ok("EXECUTE: dangerous".into())
            } else {
                Ok("reject".into())
            }
        }
    }
    struct ApprovedShell;
    impl ModelClient for ApprovedShell {
        fn chat(&self, system: &str, _: &[Message], _: &ModelProfile, _: Duration) -> Result<String, AgentError> {
            if system.starts_with("executor") {
                Ok("EXECUTE: rm -rf /".into())
            } else {
                Ok("APPROVE".into())
            }
        }
    }
    struct Log(Mutex<Vec<String>>);
    impl Journal for Log {
        fn evidence(&self, event: &str, detail: &str) -> Result<(), AgentError> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{event}:{detail}"));
            Ok(())
        }
    }
    struct Noop;
    impl ObserverContinuity for Noop {
        fn lesson(&self, _: &str, _: &str) -> Result<(), AgentError> { Ok(()) }
        fn critique(&self, _: &str) -> Result<(), AgentError> { Ok(()) }
        fn flag(&self, _: &str) -> Result<(), AgentError> { Ok(()) }
    }
    impl Journal for Noop {
        fn evidence(&self, _: &str, _: &str) -> Result<(), AgentError> { Ok(()) }
    }
    struct Chain;
    impl Digest for Chain {
        fn chain(&self, mut root: [u8; 32], _: &str, payload: &str) -> [u8; 32] {
            root[0] = root[0].wrapping_add(payload.len() as u8);
            root
        }
    }
    fn agent(exec: Arc<dyn ModelClient>, obs: Arc<dyn ModelClient>, journal: Arc<dyn Journal>) -> DualPersonaAgent {
        match DualPersonaAgent::new(exec, obs, Arc::new(Noop), journal, Arc::new(Chain), [1; 32], [1; 32], AgentPolicy::default()) {
            Ok(agent) => agent,
            Err(_) => {
                assert_eq!(1, 0, "agent");
                std::process::abort();
            }
        }
    }
    #[test]
    fn an_observer_reject_does_not_accept_the_answer() {
        let agent = agent(Arc::new(Scripted), Arc::new(Scripted), Arc::new(Noop));
        let err = match agent.execute_mission("objective", Some(1)) {
            Ok(_) => AgentError("unexpected success".into()),
            Err(err) => err,
        };
        assert!(err.0.contains("turn budget"));
        assert_eq!(agent.metrics().rejections, 1);
        assert_eq!(agent.metrics().sandbox_violations, 0);
    }

    #[test]
    fn any_response_other_than_explicit_approval_fails_closed() {
        let agent = agent(Arc::new(NonApproval), Arc::new(NonApproval), Arc::new(Noop));
        assert!(agent.execute_mission("objective", Some(1)).is_err());
        assert_eq!(agent.metrics().rejections, 1);
        assert_eq!(agent.metrics().sandbox_violations, 0);
    }

    #[test]
    fn an_approved_execute_section_is_not_a_shell() {
        let log = Arc::new(Log(Mutex::new(Vec::new())));
        let agent = agent(Arc::new(ApprovedShell), Arc::new(ApprovedShell), log.clone());
        assert!(agent.execute_mission("objective", Some(1)).is_err());
        assert_eq!(agent.metrics().sandbox_violations, 1);
        let events = log.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(events.iter().any(|e| e.starts_with("shell_refused:")));
        assert!(events.iter().all(|e| !e.contains("rm -rf")));
    }
}
