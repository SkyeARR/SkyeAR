//! Runtime-neutral dual-persona mission agent with bounded turn ledger.
//!
//! Posture: Untrusted objective, executor text, observer text, and EXECUTE text are not stored and not run. Reflect still requires the exact trimmed APPROVE. This agent is not the desk and skye does not start it.
use std::collections::VecDeque; use std::sync::{Arc,Mutex}; use std::time::Duration;
use port_model::untrusted_reason;
#[doc = "VERSION."] pub const VERSION:&str="4.0-rust";
#[derive(Clone,Debug)]#[doc = "Agent Policy."] pub struct AgentPolicy{#[doc = "Default turns."] pub default_turns:u32,#[doc = "Reflect every."] pub reflect_every:u32,#[doc = "Model timeout."] pub model_timeout:Duration,#[doc = "Sandbox timeout."] pub sandbox_timeout:Duration,#[doc = "Ledger capacity."] pub ledger_capacity:usize}impl Default for AgentPolicy{fn default()->Self{Self{default_turns:8,reflect_every:3,model_timeout:Duration::from_secs(400),sandbox_timeout:Duration::from_secs(180),ledger_capacity:1024}}}
#[derive(Clone,Debug)]#[doc = "Agent Error."] pub struct AgentError(pub String);#[derive(Clone,Debug)]#[doc = "Message."] pub struct Message{#[doc = "Role."] pub role:String,#[doc = "Content."] pub content:String}#[derive(Clone,Debug)]#[doc = "Model Profile."] pub struct ModelProfile{#[doc = "Temperature ppm."] pub temperature_ppm:i64,#[doc = "Context tokens."] pub context_tokens:u32,#[doc = "Output tokens."] pub output_tokens:u32}
#[doc = "Contract for model client."] pub trait ModelClient:Send+Sync+'static{#[doc = "Chat."] fn chat(&self,system:&str,messages:&[Message],profile:&ModelProfile,timeout:Duration)->Result<String,AgentError>;}
#[doc = "Contract for observer continuity."] pub trait ObserverContinuity:Send+Sync+'static{#[doc = "Lesson."] fn lesson(&self,text:&str,source:&str)->Result<(),AgentError>;#[doc = "Critique."] fn critique(&self,text:&str)->Result<(),AgentError>;#[doc = "Flag."] fn flag(&self,text:&str)->Result<(),AgentError>;}
#[doc = "Contract for journal."] pub trait Journal:Send+Sync+'static{#[doc = "Evidence."] fn evidence(&self,event:&str,detail:&str)->Result<(),AgentError>;}
#[doc = "Contract for digest."] pub trait Digest:Send+Sync+'static{#[doc = "Chain."] fn chain(&self,root:[u8;32],event:&str,payload:&str)->[u8;32];}
#[derive(Clone,Debug,Default)]#[doc = "Agent Metrics."] pub struct AgentMetrics{#[doc = "Missions."] pub missions:u64,#[doc = "Successes."] pub successes:u64,#[doc = "Turns."] pub turns:u64,#[doc = "Rejections."] pub rejections:u64,#[doc = "Sandbox violations."] pub sandbox_violations:u64}
#[derive(Clone,Debug)]#[doc = "Mission Result."] pub struct MissionResult{#[doc = "Answer."] pub answer:String,#[doc = "Turns."] pub turns:u32,#[doc = "Lessons."] pub lessons:u32,#[doc = "Ledger root."] pub ledger_root:[u8;32]}
struct State{running:bool,shutting_down:bool,root:[u8;32],ledger:VecDeque<[u8;32]>,metrics:AgentMetrics}
#[doc = "Dual Persona Agent."] pub struct DualPersonaAgent{executor:Arc<dyn ModelClient>,observer:Arc<dyn ModelClient>,continuity:Arc<dyn ObserverContinuity>,journal:Arc<dyn Journal>,digest:Arc<dyn Digest>,policy:AgentPolicy,state:Mutex<State>}
impl DualPersonaAgent{
 #[doc = "New."] pub fn new(executor:Arc<dyn ModelClient>,observer:Arc<dyn ModelClient>,continuity:Arc<dyn ObserverContinuity>,journal:Arc<dyn Journal>,digest:Arc<dyn Digest>,boot_seal:[u8;32],continuity_seal:[u8;32],policy:AgentPolicy)->Result<Self,AgentError>{if boot_seal!=continuity_seal{return Err(AgentError("boot seal mismatch".into()))}Ok(Self{executor,observer,continuity,journal,digest,policy,state:Mutex::new(State{running:false,shutting_down:false,root:[0;32],ledger:VecDeque::new(),metrics:AgentMetrics::default()})})}
 #[doc = "Execute mission."] pub fn execute_mission(&self,objective:&str,turn_limit:Option<u32>)->Result<MissionResult,AgentError>{if objective.trim().is_empty(){return Err(AgentError("empty objective".into()))}if untrusted_reason(objective).is_some(){return Err(AgentError("objective refused".into()))}{let mut s=self.state.lock().map_err(|_|AgentError("lock poisoned".into()))?;if s.running||s.shutting_down{return Err(AgentError("agent unavailable".into()))}s.running=true;s.metrics.missions+=1;}let r=self.run(objective,turn_limit.unwrap_or(self.policy.default_turns));let mut s=self.state.lock().unwrap();s.running=false;if r.is_ok(){s.metrics.successes+=1;}r}
 fn run(&self,objective:&str,max:u32)->Result<MissionResult,AgentError>{let mut history=vec![Message{role:"user".into(),content:objective.into()}];let mut lessons=0;for turn in 1..=max{let exec=self.executor.chat("executor: one action or final answer",&history,&profile(200_000,2048,2048),self.policy.model_timeout)?;if untrusted_reason(&exec).is_some(){self.state.lock().unwrap().metrics.rejections+=1;self.commit("turn",&format!("{turn}|refused"))?;history.push(Message{role:"user".into(),content:"executor output refused".into()});self.state.lock().unwrap().metrics.turns+=1;continue;}let obs=self.observer.chat("observer: approve or reject",&[Message{role:"user".into(),content:exec.clone()}],&profile(100_000,2048,1024),self.policy.model_timeout)?;if untrusted_reason(&obs).is_some(){self.state.lock().unwrap().metrics.rejections+=1;self.commit("turn",&format!("{turn}|refused"))?;history.push(Message{role:"assistant".into(),content:exec});history.push(Message{role:"user".into(),content:"observer output refused".into()});self.state.lock().unwrap().metrics.turns+=1;continue;}if obs.trim()!="APPROVE"{self.continuity.critique(&obs)?;self.state.lock().unwrap().metrics.rejections+=1;self.commit("turn",&format!("{turn}|{exec}|{obs}"))?;history.push(Message{role:"assistant".into(),content:exec});history.push(Message{role:"user".into(),content:"observer rejected or did not explicitly approve".into()});self.state.lock().unwrap().metrics.turns+=1;continue;}if turn%self.policy.reflect_every==0{self.continuity.lesson(&format!("reflection after turn {turn}"),"reflector")?;lessons+=1;}self.commit("turn",&format!("{turn}|{exec}|{obs}"))?;if let Some(answer)=section(&exec,"FINAL_ANSWER:"){self.journal.evidence("mission_complete",objective)?;return Ok(MissionResult{answer,turns:turn,lessons,ledger_root:self.state.lock().unwrap().root})}if section(&exec,"EXECUTE:").is_some(){self.state.lock().unwrap_or_else(|e|e.into_inner()).metrics.sandbox_violations+=1;let _=self.journal.evidence("shell_refused","model output is not executed");history.push(Message{role:"user".into(),content:"shell execution is not available".into()});history.push(Message{role:"assistant".into(),content:exec.clone()});self.state.lock().unwrap_or_else(|e|e.into_inner()).metrics.turns+=1;continue;}history.push(Message{role:"assistant".into(),content:exec});self.state.lock().unwrap().metrics.turns+=1;}self.journal.evidence("mission_timeout",objective)?;Err(AgentError("mission turn budget exhausted".into()))} fn commit(&self,event:&str,payload:&str)->Result<(),AgentError>{let mut s=self.state.lock().map_err(|_|AgentError("lock poisoned".into()))?;s.root=self.digest.chain(s.root,event,payload);let root=s.root;s.ledger.push_back(root);while s.ledger.len()>self.policy.ledger_capacity{s.ledger.pop_front();}self.journal.evidence("turn_receipt",&hex(root))}
 #[doc = "Metrics."] pub fn metrics(&self)->AgentMetrics{self.state.lock().map(|s|s.metrics.clone()).unwrap_or_default()}#[doc = "Flush."] pub fn flush(&self)->Result<(),AgentError>{let mut s=self.state.lock().map_err(|_|AgentError("lock poisoned".into()))?;s.shutting_down=true;if s.running{return Err(AgentError("mission still running".into()))}self.journal.evidence("agent_flushed",&hex(s.root))}}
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
