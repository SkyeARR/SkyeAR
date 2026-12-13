//! Central lifecycle registry for runtime adapters.
//!
//! `lineage` boots the three memory chains through this file. They refuse
//! broadcast. `allow(dead_code)` is unused methods, not an unused file.
//!
//! Posture: lineage boots solana, bitcoin, and ethereum as RefusingChain. Those adapters report equity 0 and do not broadcast. allow(dead_code) is unused methods.
#![allow(dead_code)]
use std::collections::BTreeMap;use std::sync::{Arc,Mutex};use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
pub(crate) const VERSION:&str="1.3-rust";
#[derive(Clone,Debug)]pub(crate) struct RegistryError(pub String);#[derive(Clone,Debug)]pub(crate) struct AdapterHealth{pub name:String,pub healthy:bool,pub equity_atomic:u128,pub detail:String}
pub(crate) trait ManagedAdapter:Send+Sync+'static{fn name(&self)->&str;fn wait_ready(&self,timeout:Duration)->Result<(),RegistryError>;fn health(&self,timeout:Duration)->Result<AdapterHealth,RegistryError>;fn flush(&self,timeout:Duration)->Result<(),RegistryError>;}
pub(crate) trait Journal:Send+Sync+'static{fn append(&self,event:&JournalEvent,timeout:Duration)->Result<(),RegistryError>;}
#[derive(Clone,Debug)]pub(crate) enum JournalEvent{Initialized{wall_ms:u64,mono_ms:u64},Booted{registered:usize,succeeded:usize,failed:usize,boot_ms:u64,wall_ms:u64,mono_ms:u64},Flushed{registered:usize,failed:usize,wall_ms:u64,mono_ms:u64}}
#[derive(Clone,Debug)]pub(crate) struct RegistryPolicy{pub health_cooldown:Duration,pub boot_timeout:Duration,pub health_timeout:Duration,pub flush_timeout:Duration,pub journal_timeout:Duration,pub required_adapters:Vec<String>}impl Default for RegistryPolicy{fn default()->Self{Self{health_cooldown:Duration::from_secs(60),boot_timeout:Duration::from_secs(10),health_timeout:Duration::from_secs(4),flush_timeout:Duration::from_secs(4),journal_timeout:Duration::from_secs(2),required_adapters:Vec::new()}}}
#[derive(Clone,Debug)]pub(crate) struct GlobalSnapshot{pub total_equity_atomic:u128,pub active_adapters:usize,pub wall_ms:u64,pub mono_ms:u64}
#[derive(Clone,Debug)]pub(crate) struct RegistryStatus{pub component:&'static str,pub version:&'static str,pub booted:bool,pub shutting_down:bool,pub registered_adapters:Vec<String>,pub total_adapters:usize,pub healthy_adapters:usize,pub last_health_wall_ms:Option<u64>,pub uptime_ms:u64,pub wall_ms:u64}
struct State{adapters:BTreeMap<String,Arc<dyn ManagedAdapter>>,last_health:Vec<AdapterHealth>,last_health_at:Option<Instant>,last_health_wall:Option<u64>,booted:bool,shutting_down:bool,flush:Option<Result<(),RegistryError>>}
pub(crate) struct AdapterRegistry{journal:Arc<dyn Journal>,policy:RegistryPolicy,state:Mutex<State>,started:Instant}
impl AdapterRegistry{
 pub(crate) fn new(journal:Arc<dyn Journal>,policy:RegistryPolicy)->Result<Self,RegistryError>{let r=Self{journal,policy,state:Mutex::new(State{adapters:BTreeMap::new(),last_health:vec![],last_health_at:None,last_health_wall:None,booted:false,shutting_down:false,flush:None}),started:Instant::now()};r.journal.append(&JournalEvent::Initialized{wall_ms:wall(),mono_ms:ms(r.started.elapsed())},r.policy.journal_timeout)?;Ok(r)}
 /// Boots every definition. Any `wait_ready` failure, a missing required
 /// adapter, or a failed boot journal append returns an error and leaves
 /// `booted` false. Partial success never marks the registry booted.
 pub(crate) fn boot(&self,definitions:Vec<(String,Arc<dyn ManagedAdapter>)>)->Result<(),RegistryError>{let started=Instant::now();{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if s.shutting_down{return Err(RegistryError("cannot boot during shutdown".into()))}if s.booted{return Ok(())}} let mut loaded:Vec<(String,Arc<dyn ManagedAdapter>)>=Vec::with_capacity(definitions.len());
 for(key,adapter)in definitions{adapter.wait_ready(self.policy.boot_timeout).map_err(|e|RegistryError(format!("adapter '{key}' failed to become ready: {}",e.0)))?;loaded.push((key,adapter));}
 for required in &self.policy.required_adapters{if !loaded.iter().any(|(key,_)|key==required){return Err(RegistryError(format!("required adapter '{required}' did not boot")))}}
 let registered=loaded.len();
 self.journal.append(&JournalEvent::Booted{registered,succeeded:registered,failed:0,boot_ms:ms(started.elapsed()),wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout).map_err(|e|RegistryError(format!("boot journal append failed: {}",e.0)))?;
 let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());for(key,adapter)in loaded{s.adapters.insert(key,adapter);}s.booted=true;Ok(())}
 pub(crate) fn get(&self,key:&str)->Result<Arc<dyn ManagedAdapter>,RegistryError>{self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).adapters.get(key).cloned().ok_or_else(||RegistryError(format!("adapter '{key}' not found")))}
 pub(crate) fn keys(&self)->Vec<String>{self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).adapters.keys().cloned().collect()}
 pub(crate) fn get_health(&self,force:bool)->Vec<AdapterHealth>{let adapters={let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if !force&&s.last_health_at.map(|t|t.elapsed()<=self.policy.health_cooldown).unwrap_or(false){return s.last_health.clone()}s.adapters.values().cloned().collect::<Vec<_>>()};let results=adapters.into_iter().map(|a|a.health(self.policy.health_timeout).unwrap_or(AdapterHealth{name:a.name().into(),healthy:false,equity_atomic:0,detail:"health check failed".into()})).collect::<Vec<_>>();let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());s.last_health=results.clone();s.last_health_at=Some(Instant::now());s.last_health_wall=Some(wall());results}
 pub(crate) fn global_snapshot(&self)->GlobalSnapshot{let values=self.get_health(false);GlobalSnapshot{total_equity_atomic:values.iter().map(|v|v.equity_atomic).sum(),active_adapters:self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).adapters.len(),wall_ms:wall(),mono_ms:ms(self.started.elapsed())}}
 pub(crate) fn status(&self)->RegistryStatus{let health=self.get_health(false);let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());RegistryStatus{component:"AdapterRegistry",version:VERSION,booted:s.booted,shutting_down:s.shutting_down,registered_adapters:s.adapters.keys().cloned().collect(),total_adapters:s.adapters.len(),healthy_adapters:health.iter().filter(|h|h.healthy).count(),last_health_wall_ms:s.last_health_wall,uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
 pub(crate) fn flush(&self)->Result<(),RegistryError>{let adapters={let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;s.adapters.values().cloned().collect::<Vec<_>>()};let mut failed=0;for adapter in &adapters{if adapter.flush(self.policy.flush_timeout).is_err(){failed+=1}}let r=self.journal.append(&JournalEvent::Flushed{registered:adapters.len(),failed,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout);self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush=Some(r.clone());r}}fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod tests {
    use super::*;

    struct Adapter { ready: bool }
    impl ManagedAdapter for Adapter {
        fn name(&self) -> &'static str { "probe" }
        fn wait_ready(&self, _timeout: Duration) -> Result<(),RegistryError> {
            if self.ready { Ok(()) } else { Err(RegistryError("not ready".into())) }
        }
        fn health(&self, _timeout: Duration) -> Result<AdapterHealth,RegistryError> {
            Ok(AdapterHealth { name: "probe".into(), healthy: true,
                equity_atomic: 0, detail: String::new() })
        }
        fn flush(&self, _timeout: Duration) -> Result<(),RegistryError> { Ok(()) }
    }

    struct OkJournal;
    impl Journal for OkJournal {
        fn append(&self, _event: &JournalEvent, _timeout: Duration)
            -> Result<(),RegistryError> { Ok(()) }
    }
    struct FailingJournal;
    impl Journal for FailingJournal {
        fn append(&self, _event: &JournalEvent, _timeout: Duration)
            -> Result<(),RegistryError> { Err(RegistryError("journal down".into())) }
    }

    fn registry(journal: Arc<dyn Journal>, required: Vec<String>) -> AdapterRegistry {
        let policy = RegistryPolicy { required_adapters: required,
            ..RegistryPolicy::default() };
        match AdapterRegistry::new(journal, policy) {
            Ok(r) => r,
            Err(_) => unreachable!("test registry must construct"),
        }
    }

    fn ready(name: &str) -> (String, Arc<dyn ManagedAdapter>) {
        (name.to_string(), Arc::new(Adapter { ready: true }))
    }

    #[test]
    fn any_adapter_failure_fails_boot_and_leaves_booted_false() {
        let r = registry(Arc::new(OkJournal), Vec::new());
        let bad: (String, Arc<dyn ManagedAdapter>) =
            ("bad".into(), Arc::new(Adapter { ready: false }));
        assert!(r.boot(vec![ready("solana"), bad]).is_err());
        assert!(!r.status().booted);
    }

    #[test]
    fn missing_required_adapter_fails_boot() {
        let r = registry(Arc::new(OkJournal), vec!["ethereum".into()]);
        assert!(r.boot(vec![ready("solana")]).is_err());
        assert!(!r.status().booted);
    }

    struct FailOnBootJournal;
    impl Journal for FailOnBootJournal {
        fn append(&self, event: &JournalEvent, _timeout: Duration)
            -> Result<(),RegistryError> {
            match event {
                JournalEvent::Booted { .. } => Err(RegistryError("journal down".into())),
                _ => Ok(()),
            }
        }
    }

    #[test]
    fn failed_boot_journal_append_is_fatal() {
        let r = registry(Arc::new(FailOnBootJournal), Vec::new());
        assert!(r.boot(vec![ready("solana")]).is_err());
        assert!(!r.status().booted);
    }

    #[test]
    fn construction_fails_when_journal_is_down() {
        assert!(AdapterRegistry::new(Arc::new(FailingJournal),
            RegistryPolicy::default()).is_err());
    }

    #[test]
    fn full_boot_marks_booted() {
        let r = registry(Arc::new(OkJournal), vec!["solana".into()]);
        assert!(r.boot(vec![ready("solana")]).is_ok());
        assert!(r.status().booted);
    }
}
