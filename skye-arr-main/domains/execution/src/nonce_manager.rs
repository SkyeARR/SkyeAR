//! Account-sequence nonce manager with journal-backed issue and recovery.
//!
//! Posture: Issues and recovers an account nonce through a journal. skye does not call it. A nonce is not a signature and not a send.
use std::collections::HashMap;use std::error::Error;use std::fmt;use std::sync::{Arc,Condvar,Mutex};use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
#[doc = "VERSION."] pub const VERSION:&str="3.0-rust";
#[derive(Clone,Debug)]#[doc = "Nonce Policy."] pub struct NoncePolicy{#[doc = "Rpc stale after."] pub rpc_stale_after:Duration,#[doc = "Rpc timeout."] pub rpc_timeout:Duration,#[doc = "Pending timeout."] pub pending_timeout:Duration,#[doc = "Journal timeout."] pub journal_timeout:Duration,#[doc = "Max identifier len."] pub max_identifier_len:usize}impl Default for NoncePolicy{fn default()->Self{Self{rpc_stale_after:Duration::from_secs(60),rpc_timeout:Duration::from_secs(10),pending_timeout:Duration::from_secs(10),journal_timeout:Duration::from_secs(2),max_identifier_len:256}}}
#[derive(Clone,Debug)]#[doc = "Nonce Error."] pub struct NonceError(pub String);impl fmt::Display for NonceError{fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.write_str(&self.0)}}impl Error for NonceError{}
#[doc = "Contract for pending nonce source."] pub trait PendingNonceSource:Send+Sync+'static{#[doc = "Pending Nonce Source."] fn pending_nonce(&self,chain:&str,timeout:Duration)->Result<u128,NonceError>;}#[doc = "Nonce Store."] pub trait NonceStore:Send+Sync+'static{#[doc = "Load."] fn load(&self,chain:&str)->Result<Option<u128>,NonceError>;#[doc = "Save atomic."] fn save_atomic(&self,chain:&str,next:u128)->Result<(),NonceError>;}#[doc = "Journal."] pub trait Journal:Send+Sync+'static{#[doc = "Append."] fn append(&self,event:&JournalEvent,timeout:Duration)->Result<(),NonceError>;}
#[derive(Clone,Debug)]#[doc = "Journal Event."] pub enum JournalEvent{#[doc = "Initialized."] Initialized{#[doc = "Chain."] chain:String,#[doc = "Nonce."] nonce:u128,#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64},#[doc = "Issued."] Issued{#[doc = "Chain."] chain:String,#[doc = "Nonce."] nonce:u128,#[doc = "Operation id."] operation_id:String,#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64},#[doc = "Confirmed."] Confirmed{#[doc = "Chain."] chain:String,#[doc = "Nonce."] nonce:u128,#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64},#[doc = "Recovered."] Recovered{#[doc = "Chain."] chain:String,#[doc = "Stuck."] stuck:Option<u128>,#[doc = "Next."] next:u128,#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64},#[doc = "Flushed."] Flushed{#[doc = "Chain."] chain:String,#[doc = "Nonce."] nonce:u128,#[doc = "Wall ms."] wall_ms:u64,#[doc = "Mono ms."] mono_ms:u64}}
#[derive(Clone,Debug,Default)]#[doc = "Nonce Stats."] pub struct NonceStats{#[doc = "Issued."] pub issued:u128,#[doc = "Confirmed."] pub confirmed:u128,#[doc = "Recoveries."] pub recoveries:u64,#[doc = "Expired."] pub expired:u64}
#[derive(Clone,Debug)]#[doc = "Nonce Status."] pub struct NonceStatus{#[doc = "Component."] pub component:&'static str,#[doc = "Version."] pub version:&'static str,#[doc = "Chain."] pub chain:String,#[doc = "Healthy."] pub healthy:bool,#[doc = "Shutting down."] pub shutting_down:bool,#[doc = "Current."] pub current:u128,#[doc = "Pending."] pub pending:usize,#[doc = "Is synced."] pub is_synced:bool,#[doc = "Stats."] pub stats:NonceStats,#[doc = "Uptime ms."] pub uptime_ms:u64,#[doc = "Wall ms."] pub wall_ms:u64}
struct State{next:u128,pending:HashMap<u128,(String,Instant)>,stats:NonceStats,last_rpc:Option<Instant>,busy:bool,shutting_down:bool,flush:Option<Result<(),NonceError>>}
#[doc = "Nonce Manager."] pub struct NonceManager{chain:String,source:Arc<dyn PendingNonceSource>,store:Arc<dyn NonceStore>,journal:Arc<dyn Journal>,policy:NoncePolicy,state:Mutex<State>,cv:Condvar,started:Instant}
impl NonceManager{
 #[doc = "New."] pub fn new(chain:&str,source:Arc<dyn PendingNonceSource>,store:Arc<dyn NonceStore>,journal:Arc<dyn Journal>,policy:NoncePolicy)->Result<Self,NonceError>{let chain=valid(chain,policy.max_identifier_len)?;let persisted=store.load(&chain)?.unwrap_or(0);let m=Self{chain,source,store,journal,policy,state:Mutex::new(State{next:persisted,pending:HashMap::new(),stats:NonceStats::default(),last_rpc:None,busy:false,shutting_down:false,flush:None}),cv:Condvar::new(),started:Instant::now()};let synced=m.sync().unwrap_or(persisted);m.journal.append(&JournalEvent::Initialized{chain:m.chain.clone(),nonce:synced,wall_ms:wall(),mono_ms:ms(m.started.elapsed())},m.policy.journal_timeout)?;Ok(m)}
 #[doc = "Sync."] pub fn sync(&self)->Result<u128,NonceError>{let mut g=self.state.lock().map_err(poison)?;while g.busy{g=self.cv.wait(g).map_err(poison)?;}if g.shutting_down{return Err(NonceError("nonce manager shut down".into()))}g.busy=true;drop(g);let remote=self.source.pending_nonce(&self.chain,self.policy.rpc_timeout);let mut g=self.state.lock().map_err(poison)?;match remote{Ok(n)=>{g.next=g.next.max(n);g.last_rpc=Some(Instant::now());let next=g.next;drop(g);let persisted=self.store.save_atomic(&self.chain,next);let mut g=self.state.lock().map_err(poison)?;g.busy=false;self.cv.notify_all();persisted.map(|_|next)},Err(e)=>{g.busy=false;self.cv.notify_all();Err(e)}}}
 #[doc = "Next nonce."] pub fn next_nonce(&self,operation_id:&str)->Result<u128,NonceError>{let op=valid(operation_id,self.policy.max_identifier_len)?;let mut g=self.state.lock().map_err(poison)?;while g.busy{g=self.cv.wait(g).map_err(poison)?;}if g.shutting_down{return Err(NonceError("nonce manager shut down".into()))}expire(&mut g,self.policy.pending_timeout);let nonce=g.next;let next=nonce.checked_add(1).ok_or_else(||NonceError("nonce overflow".into()))?;g.next=next;g.pending.insert(nonce,(op.clone(),Instant::now()));g.stats.issued=g.stats.issued.saturating_add(1);g.busy=true;drop(g);let persisted=self.journal.append(&JournalEvent::Issued{chain:self.chain.clone(),nonce,operation_id:op.clone(),wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout).and_then(|_|self.store.save_atomic(&self.chain,next));let mut g=self.state.lock().map_err(poison)?;g.busy=false;self.cv.notify_all();if let Err(err)=persisted{if g.pending.get(&nonce).map(|(id,_)|id==&op).unwrap_or(false){g.pending.remove(&nonce);if g.next==next{g.next=nonce;}g.stats.issued=g.stats.issued.saturating_sub(1);}return Err(err)}Ok(nonce)}
 #[doc = "Confirm."] pub fn confirm(&self,nonce:u128)->Result<(),NonceError>{let mut g=self.state.lock().map_err(poison)?;while g.busy{g=self.cv.wait(g).map_err(poison)?;}if g.shutting_down{return Err(NonceError("nonce manager shut down".into()))}g.busy=true;g.pending.remove(&nonce);g.next=g.next.max(nonce.saturating_add(1));g.stats.confirmed=g.stats.confirmed.saturating_add(1);let next=g.next;drop(g);let persisted=self.store.save_atomic(&self.chain,next);let mut g=self.state.lock().map_err(poison)?;g.busy=false;self.cv.notify_all();persisted?;self.journal.append(&JournalEvent::Confirmed{chain:self.chain.clone(),nonce,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout)}
 #[doc = "Recover stuck."] pub fn recover_stuck(&self,stuck:Option<u128>)->Result<u128,NonceError>{let remote=self.sync()?;let mut g=self.state.lock().map_err(poison)?;while g.busy{g=self.cv.wait(g).map_err(poison)?;}if g.shutting_down{return Err(NonceError("nonce manager shut down".into()))}g.busy=true;g.pending.clear();g.stats.recoveries=g.stats.recoveries.saturating_add(1);g.next=g.next.max(remote);let next=g.next;drop(g);let persisted=self.store.save_atomic(&self.chain,next);let mut g=self.state.lock().map_err(poison)?;g.busy=false;self.cv.notify_all();persisted?;self.journal.append(&JournalEvent::Recovered{chain:self.chain.clone(),stuck,next,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout)?;Ok(next)}
 #[doc = "Reset local."] pub fn reset_local(&self)->Result<(),NonceError>{let mut g=self.state.lock().map_err(poison)?;while g.busy{g=self.cv.wait(g).map_err(poison)?;}if g.shutting_down{return Err(NonceError("nonce manager shut down".into()))}g.busy=true;g.next=0;g.pending.clear();drop(g);let persisted=self.store.save_atomic(&self.chain,0);let mut g=self.state.lock().map_err(poison)?;g.busy=false;self.cv.notify_all();persisted}
 #[doc = "Status."] pub fn status(&self)->NonceStatus{let mut g=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());expire(&mut g,self.policy.pending_timeout);NonceStatus{component:"NonceManager",version:VERSION,chain:self.chain.clone(),healthy:!g.shutting_down,shutting_down:g.shutting_down,current:g.next,pending:g.pending.len(),is_synced:g.last_rpc.map(|t|t.elapsed()<self.policy.rpc_stale_after).unwrap_or(false),stats:g.stats.clone(),uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
 #[doc = "Flush."] pub fn flush(&self)->Result<(),NonceError>{let mut g=self.state.lock().map_err(poison)?;if let Some(r)=&g.flush{return r.clone()}g.shutting_down=true;while g.busy{g=self.cv.wait(g).map_err(poison)?;}let next=g.next;drop(g);let r=self.store.save_atomic(&self.chain,next).and_then(|_|self.journal.append(&JournalEvent::Flushed{chain:self.chain.clone(),nonce:next,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout));self.state.lock().map_err(poison)?.flush=Some(r.clone());r}}fn expire(s:&mut State,timeout:Duration){let before=s.pending.len();s.pending.retain(|_,(_,t)|t.elapsed()<=timeout);s.stats.expired=s.stats.expired.saturating_add((before-s.pending.len())as u64)}fn valid(v:&str,max:usize)->Result<String,NonceError>{let v=v.trim();if v.is_empty()||v.len()>max||v.bytes().any(|b|b.is_ascii_control()){Err(NonceError("invalid identifier".into()))}else{Ok(v.into())}}fn poison<T>(_:std::sync::PoisonError<T>)->NonceError{NonceError("nonce-manager lock poisoned".into())}fn ms(d:Duration)->u64{u64::try_from(d.as_millis()).unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex};
    use std::sync::atomic::{AtomicU64, Ordering};
    struct Src;
    impl PendingNonceSource for Src {
        fn pending_nonce(&self, _: &str, _: Duration) -> Result<u128, NonceError> { Ok(0) }
    }
    struct MutableSrc(AtomicU64);
    impl PendingNonceSource for MutableSrc {
        fn pending_nonce(&self, _: &str, _: Duration) -> Result<u128, NonceError> {
            Ok(u128::from(self.0.load(Ordering::SeqCst)))
        }
    }
    struct Store(Mutex<u128>);
    impl NonceStore for Store {
        fn load(&self, _: &str) -> Result<Option<u128>, NonceError> { Ok(Some(*self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))) }
        fn save_atomic(&self, _: &str, next: u128) -> Result<(), NonceError> {
            *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
            Ok(())
        }
    }
    struct Jrn;
    impl Journal for Jrn {
        fn append(&self, _: &JournalEvent, _: Duration) -> Result<(), NonceError> { Ok(()) }
    }
    struct BlockingStore {
        value: Mutex<u128>,
        gate: Mutex<(bool, bool)>,
        cv: Condvar,
    }
    impl BlockingStore {
        fn block_next_save(&self) {
            *self.gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = (true, false);
        }
        fn wait_until_blocked(&self) {
            let mut gate = self.gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !gate.1 {
                gate = self.cv.wait(gate).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        fn release(&self) {
            self.gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).1 = false;
            self.cv.notify_all();
        }
    }
    impl NonceStore for BlockingStore {
        fn load(&self, _: &str) -> Result<Option<u128>, NonceError> {
            Ok(Some(*self.value.lock().unwrap_or_else(|poisoned| poisoned.into_inner())))
        }
        fn save_atomic(&self, _: &str, next: u128) -> Result<(), NonceError> {
            let mut gate = self.gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if gate.0 {
                gate.0 = false;
                gate.1 = true;
                self.cv.notify_all();
                while gate.1 {
                    gate = self.cv.wait(gate).unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
            drop(gate);
            *self.value.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
            Ok(())
        }
    }
    #[test]
    fn sequential_callers_do_not_receive_the_same_nonce() {
        let manager = Arc::new(NonceManager::new("eth", Arc::new(Src), Arc::new(Store(Mutex::new(0))),
            Arc::new(Jrn), NoncePolicy::default()).unwrap());
        let mut issued = Vec::new();
        std::thread::scope(|scope| {
            let mut joins = Vec::new();
            for name in ["a", "b", "c", "d"] {
                let manager = Arc::clone(&manager);
                joins.push(scope.spawn(move || manager.next_nonce(name).unwrap()));
            }
            for join in joins { issued.push(join.join().unwrap()); }
        });
        issued.sort_unstable();
        issued.dedup();
        assert_eq!(issued.len(), 4);
    }

    #[test]
    fn sync_holds_mutations_until_its_durable_save_finishes() {
        let source = Arc::new(MutableSrc(AtomicU64::new(0)));
        let store = Arc::new(BlockingStore {
            value: Mutex::new(0),
            gate: Mutex::new((false, false)),
            cv: Condvar::new(),
        });
        let manager = Arc::new(
            NonceManager::new(
                "eth",
                source.clone(),
                store.clone(),
                Arc::new(Jrn),
                NoncePolicy::default(),
            )
            .unwrap(),
        );
        source.0.store(7, Ordering::SeqCst);
        store.block_next_save();
        let sync_manager = Arc::clone(&manager);
        let sync = std::thread::spawn(move || sync_manager.sync().unwrap());
        store.wait_until_blocked();

        assert!(manager.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).busy);

        store.release();
        assert_eq!(sync.join().unwrap(), 7);
        assert_eq!(manager.next_nonce("next").unwrap(), 7);
        assert_eq!(*store.value.lock().unwrap_or_else(|poisoned| poisoned.into_inner()), 8);
    }
}
