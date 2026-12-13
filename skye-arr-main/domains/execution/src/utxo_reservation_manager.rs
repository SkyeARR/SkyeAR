//! UTXO selection and atomic reservation authority.
//!
//! Posture: Selects and reserves UTXOs in memory. skye does not call it. A reservation is not a broadcast. The chain adapter is a different crate.
use std::collections::{HashMap,HashSet};use std::sync::Mutex;use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
#[doc = "VERSION."] pub const VERSION:&str="2.0-rust";
#[derive(Clone,Debug)]#[doc = "Policy."] pub struct Policy{#[doc = "Dust threshold."] pub dust_threshold:u64,#[doc = "Minimum change."] pub minimum_change:u64,#[doc = "Reservation ttl."] pub reservation_ttl:Duration,#[doc = "Vbytes base."] pub vbytes_base:u64,#[doc = "Vbytes per input."] pub vbytes_per_input:u64,#[doc = "Vbytes per output."] pub vbytes_per_output:u64}impl Default for Policy{fn default()->Self{Self{dust_threshold:546,minimum_change:1_000,reservation_ttl:Duration::from_secs(300),vbytes_base:11,vbytes_per_input:68,vbytes_per_output:31}}}
#[derive(Clone,Debug)]#[doc = "Utxo."] pub struct Utxo{#[doc = "Txid."] pub txid:String,#[doc = "Vout."] pub vout:u32,#[doc = "Value."] pub value:u64,#[doc = "Confirmations."] pub confirmations:u32}impl Utxo{fn key(&self)->String{format!("{}:{}",self.txid,self.vout)}}
#[derive(Clone,Debug)]#[doc = "Reservation."] pub struct Reservation{#[doc = "Id."] pub id:String,#[doc = "Keys."] pub keys:Vec<String>,#[doc = "Expires wall ms."] pub expires_wall_ms:u64,#[doc = "Reason."] pub reason:String}
#[derive(Clone,Debug)]#[doc = "Selection."] pub struct Selection{#[doc = "Inputs."] pub inputs:Vec<Utxo>,#[doc = "Total input."] pub total_input:u64,#[doc = "Estimated fee."] pub estimated_fee:u64,#[doc = "Change."] pub change:u64,#[doc = "Reservation id."] pub reservation_id:String,#[doc = "Output count."] pub output_count:u32,#[doc = "Selection."] pub selection_micros:u64}
#[derive(Clone,Debug)]#[doc = "Stored State."] pub struct StoredState{#[doc = "Utxos."] pub utxos:Vec<Utxo>,#[doc = "Reservations."] pub reservations:Vec<Reservation>}#[doc = "State Store."] pub trait StateStore:Send+Sync+'static{#[doc = "Load."] fn load(&self)->Result<Option<StoredState>,String>;#[doc = "Save atomic."] fn save_atomic(&self,state:&StoredState)->Result<(),String>;}
#[derive(Clone,Debug,Default)]#[doc = "Stats."] pub struct Stats{#[doc = "Total reserved."] pub total_reserved:u64,#[doc = "Total released."] pub total_released:u64,#[doc = "Total expired."] pub total_expired:u64,#[doc = "Total selections."] pub total_selections:u64}
#[derive(Clone,Debug)]#[doc = "Summary."] pub struct Summary{#[doc = "Total."] pub total:usize,#[doc = "Reserved."] pub reserved:usize,#[doc = "Available."] pub available:usize,#[doc = "Total value."] pub total_value:u128,#[doc = "Stats."] pub stats:Stats,#[doc = "Uptime ms."] pub uptime_ms:u64,#[doc = "Wall ms."] pub wall_ms:u64}
struct State{utxos:HashMap<String,Utxo>,reservations:HashMap<String,Reservation>,stats:Stats,next_id:u64,shutting_down:bool,flush:Option<Result<(),String>>}
#[doc = "Utxo Reservation Manager."] pub struct UtxoReservationManager{store:std::sync::Arc<dyn StateStore>,policy:Policy,state:Mutex<State>,started:Instant}
impl UtxoReservationManager{
 #[doc = "New."] pub fn new(store:std::sync::Arc<dyn StateStore>,policy:Policy)->Result<Self,String>{let loaded=store.load()?.unwrap_or(StoredState{utxos:vec![],reservations:vec![]});let now=wall();let reservations:HashMap<String,Reservation>=loaded.reservations.into_iter().filter(|r|r.expires_wall_ms>now).map(|r|(r.id.clone(),r)).collect();let next_id=reservations.values().filter_map(|r|r.id.strip_prefix("res-").and_then(|n|n.parse::<u64>().ok())).max().map(|n|n.saturating_add(1)).unwrap_or(1);Ok(Self{store,policy,state:Mutex::new(State{utxos:loaded.utxos.into_iter().map(|u|(u.key(),u)).collect(),reservations,stats:Stats::default(),next_id,shutting_down:false,flush:None}),started:Instant::now()})}
 #[doc = "Sync utxos."] pub fn sync_utxos(&self,utxos:Vec<Utxo>)->Result<(),String>{let mut s=self.state.lock().map_err(|_|"lock poisoned")?;if s.shutting_down{return Err("manager shut down".into())}let previous=s.utxos.clone();s.utxos=utxos.into_iter().map(|u|(u.key(),u)).collect();let snapshot=stored(&s);if let Err(err)=self.store.save_atomic(&snapshot){s.utxos=previous;return Err(err)}Ok(())}
 #[doc = "Estimate fee."] pub fn estimate_fee(&self,inputs:u64,outputs:u64,rate:u64)->Result<u64,String>{self.policy.vbytes_base.checked_add(inputs.checked_mul(self.policy.vbytes_per_input).ok_or("fee overflow")?).and_then(|v|v.checked_add(outputs.checked_mul(self.policy.vbytes_per_output)?)).and_then(|v|v.checked_mul(rate)).ok_or_else(||"fee overflow".into())}
 #[doc = "Select inputs."] pub fn select_inputs(&self,target:u64,rate:u64,reason:&str)->Result<Selection,String>{if target==0||rate==0{return Err("target and fee rate must be positive".into())}let started=Instant::now();let mut s=self.state.lock().map_err(|_|"lock poisoned")?;expire(&mut s);let reserved:HashSet<_>=s.reservations.values().flat_map(|r|r.keys.iter().cloned()).collect();let mut available:Vec<_>=s.utxos.iter().filter(|(k,u)|!reserved.contains(*k)&&u.value>self.policy.dust_threshold&&u.confirmations>=1).map(|(k,u)|(k.clone(),u.clone())).collect();available.sort_by(|a,b|b.1.value.cmp(&a.1.value));let mut chosen=Vec::new();let mut total=0u64;for(k,u)in available.iter().cloned(){chosen.push((k,u.clone()));total=total.checked_add(u.value).ok_or("input total overflow")?;let provisional=total.saturating_sub(target);let outputs=if provisional>self.policy.minimum_change{2}else{1};let fee=self.estimate_fee(chosen.len()as u64,outputs,rate)?;if total>=target.saturating_add(fee){let change=total-target-fee;let id=format!("res-{}",s.next_id);s.next_id=s.next_id.saturating_add(1);let reservation=Reservation{id:id.clone(),keys:chosen.iter().map(|v|v.0.clone()).collect(),expires_wall_ms:wall().saturating_add(ms(self.policy.reservation_ttl)),reason:reason.into()};s.reservations.insert(id.clone(),reservation);s.stats.total_reserved+=1;s.stats.total_selections+=1;let snapshot=stored(&s);let result=Selection{inputs:chosen.into_iter().map(|v|v.1).collect(),total_input:total,estimated_fee:fee,change, reservation_id:id,output_count:if change>self.policy.minimum_change{2}else{1},selection_micros:us(started.elapsed())};if let Err(err)=self.store.save_atomic(&snapshot){s.reservations.remove(&result.reservation_id);s.stats.total_reserved=s.stats.total_reserved.saturating_sub(1);s.stats.total_selections=s.stats.total_selections.saturating_sub(1);return Err(err)}return Ok(result)}}let have=available.iter().map(|v|v.1.value as u128).sum::<u128>();Err(format!("insufficient funds: need {target}, have {have}"))}
 #[doc = "Release."] pub fn release(&self,id:&str)->Result<bool,String>{let mut s=self.state.lock().map_err(|_|"lock poisoned")?;let Some(reservation)=s.reservations.remove(id) else {return Ok(false)};s.stats.total_released+=1;let snapshot=stored(&s);if let Err(err)=self.store.save_atomic(&snapshot){s.stats.total_released=s.stats.total_released.saturating_sub(1);s.reservations.insert(id.to_string(),reservation);return Err(err)}Ok(true)}
 #[doc = "Summary."] pub fn summary(&self)->Summary{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());expire(&mut s);let reserved:HashSet<_>=s.reservations.values().flat_map(|r|r.keys.iter().cloned()).collect();Summary{total:s.utxos.len(),reserved:s.reservations.len(),available:s.utxos.keys().filter(|k|!reserved.contains(*k)).count(),total_value:s.utxos.values().map(|u|u.value as u128).sum(),stats:s.stats.clone(),uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
 #[doc = "Flush."] pub fn flush(&self)->Result<(),String>{let mut s=self.state.lock().map_err(|_|"lock poisoned")?;if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;let snapshot=stored(&s);let r=self.store.save_atomic(&snapshot);s.flush=Some(r.clone());r}}fn expire(s:&mut State){let n=s.reservations.len();let now=wall();s.reservations.retain(|_,r|r.expires_wall_ms>now);s.stats.total_expired+=(n-s.reservations.len())as u64}fn stored(s:&State)->StoredState{StoredState{utxos:s.utxos.values().cloned().collect(),reservations:s.reservations.values().cloned().collect()}}fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn us(d:Duration)->u64{d.as_micros().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod tests {
    use super::*;
    struct Mem(Mutex<Option<StoredState>>);
    impl StateStore for Mem {
        fn load(&self) -> Result<Option<StoredState>, String> { Ok(self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()) }
        fn save_atomic(&self, state: &StoredState) -> Result<(), String> {
            *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(state.clone());
            Ok(())
        }
    }
    #[test]
    fn restored_reservation_ids_are_not_reused_and_the_save_keeps_the_lock() {
        let stored = StoredState {
            utxos: vec![Utxo { txid: "aa".into(), vout: 0, value: 100_000, confirmations: 3 }],
            reservations: vec![Reservation { id: "res-7".into(), keys: vec!["bb:1".into()],
                expires_wall_ms: wall().saturating_add(60_000), reason: "old".into() }],
        };
        let manager = UtxoReservationManager::new(std::sync::Arc::new(Mem(Mutex::new(Some(stored)))),
            Policy::default()).unwrap();
        let selection = manager.select_inputs(1_000, 2, "spend").unwrap();
        assert_eq!(selection.reservation_id, "res-8");
        assert!(manager.release("res-7").unwrap());
        assert!(manager.release("res-8").unwrap());
    }
}
