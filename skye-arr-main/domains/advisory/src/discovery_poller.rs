//! Runtime-neutral bounded discovery poller for newly created assets/objects.
use std::collections::{HashMap,VecDeque};use std::sync::{Arc,Mutex};use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
pub const VERSION:&str="2.0-rust";
#[derive(Clone,Debug)]pub struct PollerPolicy{pub poll_interval:Duration,pub min_poll:Duration,pub max_poll:Duration,pub maximum_buffer:usize,pub dedup_window:Duration,pub circuit_threshold:u32,pub circuit_reset:Duration,pub journal_timeout:Duration}impl Default for PollerPolicy{fn default()->Self{Self{poll_interval:Duration::from_secs(5),min_poll:Duration::from_secs(1),max_poll:Duration::from_secs(300),maximum_buffer:500,dedup_window:Duration::from_secs(60),circuit_threshold:4,circuit_reset:Duration::from_secs(30),journal_timeout:Duration::from_secs(2)}}}
#[derive(Clone,Debug)]pub struct PollerError(pub String);#[derive(Clone,Copy,Debug,Eq,PartialEq)]pub enum DiscoveryKind{Etching,Inscription}
#[derive(Clone,Debug)]pub struct Discovery{pub id:String,pub kind:DiscoveryKind,pub fields:HashMap<String,String>}#[derive(Clone,Debug)]pub struct BufferedDiscovery{pub discovery:Discovery,pub discovered_wall_ms:u64,pub poll_micros:u64}
pub trait DiscoverySource:Send+Sync+'static{fn new_etchings(&self)->Result<Vec<Discovery>,PollerError>;fn new_inscriptions(&self)->Result<Vec<Discovery>,PollerError>;}pub trait DiscoverySink:Send+Sync+'static{fn publish(&self,event:&BufferedDiscovery)->Result<(),PollerError>;}pub trait Journal:Send+Sync+'static{fn append(&self,event:&JournalEvent,timeout:Duration)->Result<(),PollerError>;}
#[derive(Clone,Debug)]pub enum JournalEvent{Initialized{poll_ms:u64,wall_ms:u64,mono_ms:u64},CleanShutdown{stats:PollerStats,wall_ms:u64,mono_ms:u64}}
#[derive(Clone,Debug,Default)]pub struct PollerStats{pub polls:u64,pub discovered:u64,pub dropped:u64,pub deduped:u64,pub source_failures:u64,pub circuit_opens:u64}
#[derive(Clone,Debug)]pub struct PollerStatus{pub component:&'static str,pub version:&'static str,pub healthy:bool,pub shutting_down:bool,pub polling:bool,pub buffered:usize,pub seen_ids:usize,pub stats:PollerStats,pub uptime_ms:u64,pub wall_ms:u64}
struct Circuit{failures:u32,opened:Option<Instant>}struct State{buffer:VecDeque<BufferedDiscovery>,seen:HashMap<String,Instant>,stats:PollerStats,circuit:Circuit,polling:bool,shutting_down:bool,flush:Option<Result<(),PollerError>>}
pub struct DiscoveryPoller{source:Arc<dyn DiscoverySource>,sink:Arc<dyn DiscoverySink>,journal:Arc<dyn Journal>,policy:PollerPolicy,state:Mutex<State>,started:Instant}
impl DiscoveryPoller{
 pub fn new(source:Arc<dyn DiscoverySource>,sink:Arc<dyn DiscoverySink>,journal:Arc<dyn Journal>,policy:PollerPolicy)->Result<Self,PollerError>{if policy.poll_interval<policy.min_poll||policy.poll_interval>policy.max_poll||policy.maximum_buffer==0{return Err(PollerError("invalid poller policy".into()))}let p=Self{source,sink,journal,policy,state:Mutex::new(State{buffer:VecDeque::new(),seen:HashMap::new(),stats:PollerStats::default(),circuit:Circuit{failures:0,opened:None},polling:false,shutting_down:false,flush:None}),started:Instant::now()};let _=p.journal.append(&JournalEvent::Initialized{poll_ms:ms(p.policy.poll_interval),wall_ms:wall(),mono_ms:ms(p.started.elapsed())},p.policy.journal_timeout);Ok(p)}
 pub fn poll_once(&self)->Result<(),PollerError>{let start=Instant::now();{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if s.shutting_down{return Err(PollerError("poller shut down".into()))}if let Some(t)=s.circuit.opened{if t.elapsed()<self.policy.circuit_reset{s.stats.circuit_opens+=1;return Ok(())}s.circuit.opened=None;s.circuit.failures=0;}s.polling=true;s.stats.polls+=1;let now=Instant::now();s.seen.retain(|_,exp|*exp>now);}let a=self.source.new_etchings();let b=self.source.new_inscriptions();let mut events=Vec::new();for result in [a,b]{match result{Ok(mut v)=>events.append(&mut v),Err(_)=>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());s.stats.source_failures+=1;s.circuit.failures+=1;if s.circuit.failures>=self.policy.circuit_threshold{s.circuit.opened=Some(Instant::now());}}}}for event in events{if event.id.trim().is_empty(){continue}let enriched={let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if s.seen.contains_key(&event.id){s.stats.deduped+=1;continue}s.seen.insert(event.id.clone(),Instant::now()+self.policy.dedup_window);let enriched=BufferedDiscovery{discovery:event,discovered_wall_ms:wall(),poll_micros:us(start.elapsed())};if s.buffer.len()>=self.policy.maximum_buffer{s.buffer.pop_front();s.stats.dropped+=1;}s.buffer.push_back(enriched.clone());s.stats.discovered+=1;enriched};let _=self.sink.publish(&enriched);}self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).polling=false;Ok(())}
 pub fn drain(&self)->Vec<BufferedDiscovery>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());s.buffer.drain(..).collect()}
 pub fn status(&self)->PollerStatus{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());PollerStatus{component:"DiscoveryPoller",version:VERSION,healthy:!s.shutting_down,shutting_down:s.shutting_down,polling:s.polling,buffered:s.buffer.len(),seen_ids:s.seen.len(),stats:s.stats.clone(),uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
 pub fn flush(&self)->Result<(),PollerError>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;let stats=s.stats.clone();drop(s);let r=self.journal.append(&JournalEvent::CleanShutdown{stats,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout);self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush=Some(r.clone());r}}
fn ms(d:Duration)->u64{u64::try_from(d.as_millis()).unwrap_or(u64::MAX)}fn us(d:Duration)->u64{u64::try_from(d.as_micros()).unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Down;
    impl DiscoverySource for Down {
        fn new_etchings(&self) -> Result<Vec<Discovery>, PollerError> { Err(PollerError("down".into())) }
        fn new_inscriptions(&self) -> Result<Vec<Discovery>, PollerError> { Err(PollerError("down".into())) }
    }
    struct Sink(AtomicUsize);
    impl DiscoverySink for Sink {
        fn publish(&self, _event: &BufferedDiscovery) -> Result<(), PollerError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    struct Quiet;
    impl Journal for Quiet {
        fn append(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), PollerError> { Ok(()) }
    }

    #[test]
    fn a_failed_source_publishes_nothing() {
        let sink = Arc::new(Sink(AtomicUsize::new(0)));
        let poller = match DiscoveryPoller::new(Arc::new(Down), Arc::clone(&sink) as Arc<dyn DiscoverySink>, Arc::new(Quiet), PollerPolicy::default()) {
            Ok(poller) => poller,
            Err(_) => unreachable!("poller must construct"),
        };
        assert!(poller.poll_once().is_ok());
        assert_eq!(sink.0.load(Ordering::SeqCst), 0);
        assert!(poller.status().stats.source_failures >= 1);
    }
}
