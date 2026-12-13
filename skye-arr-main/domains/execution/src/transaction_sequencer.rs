//! Chain-agnostic sequential transaction-marker allocator.
use std::collections::HashMap;use std::error::Error;use std::fmt;use std::sync::{Arc,Condvar,Mutex};use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
pub const VERSION:&str="3.0-rust";
#[derive(Clone,Copy,Debug,Eq,PartialEq)]pub enum ChainModel{AccountSequence,UtxoSequence}
#[derive(Clone,Debug)]pub struct SequencerPolicy{pub rpc_stale_after:Duration,pub rpc_timeout:Duration,pub circuit_failures:u32,pub circuit_reset:Duration,pub journal_timeout:Duration,pub max_identifier_len:usize}impl Default for SequencerPolicy{fn default()->Self{Self{rpc_stale_after:Duration::from_secs(60),rpc_timeout:Duration::from_secs(10),circuit_failures:4,circuit_reset:Duration::from_secs(30),journal_timeout:Duration::from_secs(2),max_identifier_len:256}}}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]pub enum ErrorKind{InvalidInput,Rpc,CircuitOpen,Persistence,ShuttingDown,Poisoned}
#[derive(Clone,Debug)]pub struct SequencerError{pub kind:ErrorKind,pub message:String,pub retryable:bool}impl SequencerError{fn new(k:ErrorKind,m:impl Into<String>,r:bool)->Self{Self{kind:k,message:m.into(),retryable:r}}}impl fmt::Display for SequencerError{fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{write!(f,"{:?}: {}",self.kind,self.message)}}impl Error for SequencerError{}
pub trait SequenceSource:Send+Sync+'static{fn pending_mark(&self,chain:&str,model:ChainModel,timeout:Duration)->Result<u128,SequencerError>;}
pub trait Journal:Send+Sync+'static{fn append(&self,event:&JournalEvent,timeout:Duration)->Result<(),SequencerError>;}
#[derive(Clone,Debug)]pub enum JournalEvent{Initialized{chain:String,mark:u128,wall_ms:u64,mono_ms:u64},Issued{chain:String,mark:u128,wall_ms:u64,mono_ms:u64},Confirmed{chain:String,mark:u128,wall_ms:u64,mono_ms:u64},Recovered{chain:String,old_mark:u128,new_mark:u128,wall_ms:u64,mono_ms:u64},Flushed{chain:String,mark:u128,wall_ms:u64,mono_ms:u64}}
#[derive(Clone,Debug,Default)]pub struct SequencerStats{pub issued:u128,pub confirmed:u128,pub dropped:u128,pub recoveries:u64}
#[derive(Clone,Debug)]pub struct SequencerStatus{pub component:&'static str,pub version:&'static str,pub chain:String,pub model:ChainModel,pub healthy:bool,pub shutting_down:bool,pub current:u128,pub in_flight:usize,pub is_synced:bool,pub last_rpc_age_ms:Option<u64>,pub circuit_open:bool,pub stats:SequencerStats,pub uptime_ms:u64,pub wall_ms:u64}
struct Circuit{failures:u32,opened:Option<Instant>}impl Circuit{fn permit(&mut self,p:&SequencerPolicy)->Result<(),SequencerError>{if let Some(t)=self.opened{if t.elapsed()<p.circuit_reset{return Err(SequencerError::new(ErrorKind::CircuitOpen,"sequence source circuit is open",true));}self.opened=None;self.failures=0;}Ok(())}fn success(&mut self){self.failures=0;self.opened=None}fn fail(&mut self,p:&SequencerPolicy){self.failures=self.failures.saturating_add(1);if self.failures>=p.circuit_failures{self.opened=Some(Instant::now())}}}
struct State{mark:u128,in_flight:HashMap<String,u128>,stats:SequencerStats,last_rpc:Option<Instant>,circuit:Circuit,ready:bool,busy:bool,shutting_down:bool,flush:Option<Result<(),SequencerError>>}
pub struct TransactionSequencer{chain:String,model:ChainModel,source:Arc<dyn SequenceSource>,journal:Arc<dyn Journal>,policy:SequencerPolicy,state:Mutex<State>,cv:Condvar,started:Instant}
impl TransactionSequencer{
 pub fn new(chain:&str,model:ChainModel,source:Arc<dyn SequenceSource>,journal:Arc<dyn Journal>,policy:SequencerPolicy)->Result<Self,SequencerError>{let chain=valid(chain,policy.max_identifier_len)?;let s=Self{chain,model,source,journal,policy,state:Mutex::new(State{mark:0,in_flight:HashMap::new(),stats:SequencerStats::default(),last_rpc:None,circuit:Circuit{failures:0,opened:None},ready:false,busy:false,shutting_down:false,flush:None}),cv:Condvar::new(),started:Instant::now()};s.synchronize()?;Ok(s)}
 pub fn synchronize(&self)->Result<u128,SequencerError>{let mut g=self.state.lock().map_err(poison)?;while g.busy{g=self.cv.wait(g).map_err(poison)?;}if g.shutting_down{return Err(SequencerError::new(ErrorKind::ShuttingDown,"sequencer shut down",false));}g.circuit.permit(&self.policy)?;g.busy=true;drop(g);let result=self.source.pending_mark(&self.chain,self.model,self.policy.rpc_timeout);let mut g=self.state.lock().map_err(poison)?;g.busy=false;self.cv.notify_all();match result{Ok(mark)=>{g.mark=mark;g.last_rpc=Some(Instant::now());g.circuit.success();let init=!g.ready;g.ready=true;drop(g);if init{self.journal.append(&JournalEvent::Initialized{chain:self.chain.clone(),mark,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout)?;}Ok(mark)},Err(e)=>{g.circuit.fail(&self.policy);Err(e)}}}
 pub fn next_mark(&self,operation_id:&str)->Result<u128,SequencerError>{let op=valid(operation_id,self.policy.max_identifier_len)?;let mut g=self.state.lock().map_err(poison)?;while g.busy{g=self.cv.wait(g).map_err(poison)?;}if g.shutting_down||!g.ready{return Err(SequencerError::new(ErrorKind::ShuttingDown,"sequencer unavailable",false));}let mark=g.mark;g.mark=g.mark.checked_add(1).ok_or_else(||SequencerError::new(ErrorKind::InvalidInput,"sequence overflow",false))?;g.in_flight.insert(op,mark);g.stats.issued=g.stats.issued.saturating_add(1);drop(g);self.journal.append(&JournalEvent::Issued{chain:self.chain.clone(),mark,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout)?;Ok(mark)}
 pub fn confirm(&self,operation_id:&str,mark:u128)->Result<(),SequencerError>{let mut g=self.state.lock().map_err(poison)?;g.in_flight.remove(operation_id);g.stats.confirmed=g.stats.confirmed.saturating_add(1);g.mark=g.mark.max(mark.saturating_add(1));drop(g);self.journal.append(&JournalEvent::Confirmed{chain:self.chain.clone(),mark,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout)}
 pub fn drop_operation(&self,operation_id:&str){if let Ok(mut g)=self.state.lock(){if g.in_flight.remove(operation_id).is_some(){g.stats.dropped=g.stats.dropped.saturating_add(1);}}}
 pub fn recover(&self)->Result<u128,SequencerError>{let old=self.state.lock().map_err(poison)?.mark;let new=self.synchronize()?;let mut g=self.state.lock().map_err(poison)?;g.in_flight.clear();g.stats.recoveries=g.stats.recoveries.saturating_add(1);drop(g);self.journal.append(&JournalEvent::Recovered{chain:self.chain.clone(),old_mark:old,new_mark:new,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout)?;Ok(new)}
 pub fn reset_local(&self){if let Ok(mut g)=self.state.lock(){g.mark=0;g.in_flight.clear();g.ready=false;}}
 pub fn status(&self)->SequencerStatus{let g=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());SequencerStatus{component:"TransactionSequencer",version:VERSION,chain:self.chain.clone(),model:self.model,healthy:!g.shutting_down,shutting_down:g.shutting_down,current:g.mark,in_flight:g.in_flight.len(),is_synced:g.last_rpc.map(|t|t.elapsed()<self.policy.rpc_stale_after).unwrap_or(false),last_rpc_age_ms:g.last_rpc.map(|t|ms(t.elapsed())),circuit_open:g.circuit.opened.is_some(),stats:g.stats.clone(),uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
 pub fn flush(&self)->Result<(),SequencerError>{let mut g=self.state.lock().map_err(poison)?;if let Some(r)=&g.flush{return r.clone()}g.shutting_down=true;while g.busy{g=self.cv.wait(g).map_err(poison)?;}let mark=g.mark;drop(g);let r=self.journal.append(&JournalEvent::Flushed{chain:self.chain.clone(),mark,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout);self.state.lock().map_err(poison)?.flush=Some(r.clone());r}}
fn valid(v:&str,max:usize)->Result<String,SequencerError>{let v=v.trim();if v.is_empty()||v.len()>max||v.bytes().any(|b|b.is_ascii_control()){Err(SequencerError::new(ErrorKind::InvalidInput,"invalid identifier",false))}else{Ok(v.into())}}fn poison<T>(_:std::sync::PoisonError<T>)->SequencerError{SequencerError::new(ErrorKind::Poisoned,"sequencer lock poisoned",false)}fn ms(d:Duration)->u64{u64::try_from(d.as_millis()).unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Source;
    impl SequenceSource for Source {
        fn pending_mark(&self, _chain: &str, _model: ChainModel, _timeout: Duration) -> Result<u128, SequencerError> {
            Ok(1)
        }
    }
    struct Issued(AtomicUsize);
    impl Journal for Issued {
        fn append(&self, event: &JournalEvent, _timeout: Duration) -> Result<(), SequencerError> {
            if matches!(event, JournalEvent::Issued { .. }) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    #[test]
    fn a_reset_sequencer_does_not_issue_a_mark() {
        let issued = Arc::new(Issued(AtomicUsize::new(0)));
        let sequencer = match TransactionSequencer::new(
            "solana", ChainModel::AccountSequence, Arc::new(Source),
            Arc::clone(&issued) as Arc<dyn Journal>, SequencerPolicy::default(),
        ) {
            Ok(sequencer) => sequencer,
            Err(_) => unreachable!("sequencer must construct"),
        };
        sequencer.reset_local();
        assert!(sequencer.next_mark("op-1").is_err());
        assert_eq!(issued.0.load(Ordering::SeqCst), 0);
    }
}
