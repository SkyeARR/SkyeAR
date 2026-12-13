//! Pre-emptive chain-aware token-bucket RPC selector.
//!
//! Posture: Selects an endpoint with a token bucket. Status text goes through redact_endpoint. Selecting an endpoint is not a broadcast. skye does not call this selector.
use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};use std::sync::Mutex;
#[doc = "VERSION."] pub const VERSION:&str="4.0-rust";
#[derive(Clone,Copy,Debug,Eq,PartialEq)]#[doc = "Purpose."] pub enum Purpose{#[doc = "General."] General,#[doc = "Ingest."] Ingest,#[doc = "Execution."] Execution,#[doc = "Heavy."] Heavy}#[derive(Clone,Copy,Debug,Eq,PartialEq)]#[doc = "Transport Kind."] pub enum TransportKind{#[doc = "Http."] Http,#[doc = "Web Socket."] WebSocket,#[doc = "Shred Udp."] ShredUdp}
#[derive(Clone,Debug)]#[doc = "Provider."] pub struct Provider{#[doc = "Provider."] pub id:String,#[doc = "Endpoint."] pub endpoint:String,#[doc = "Chains."] pub chains:Vec<String>,#[doc = "Hard limit."] pub hard_limit:u32,#[doc = "Soft cap."] pub soft_cap:u32,#[doc = "Tier."] pub tier:u8,#[doc = "Role."] pub role:String,#[doc = "Kind."] pub kind:TransportKind}
#[derive(Clone,Debug)]struct RuntimeProvider{config:Provider,current:u32,last_reset:Instant,cooldown_until:Option<Instant>}
#[derive(Clone,Debug,Default)]#[doc = "Tier Stats."] pub struct TierStats{#[doc = "Ingest."] pub ingest:[u64;3],#[doc = "Execution."] pub execution:[u64;3],#[doc = "Heavy."] pub heavy:[u64;3],#[doc = "Switches."] pub switches:u64}
#[derive(Clone,Debug)]#[doc = "Provider Status."] pub struct ProviderStatus{#[doc = "Provider Status."] pub id:String,#[doc = "Safe endpoint."] pub safe_endpoint:String,#[doc = "Chains."] pub chains:Vec<String>,#[doc = "Tier."] pub tier:u8,#[doc = "Role."] pub role:String,#[doc = "Hard limit."] pub hard_limit:u32,#[doc = "Soft cap."] pub soft_cap:u32,#[doc = "Current."] pub current:u32,#[doc = "In cooldown."] pub in_cooldown:bool,#[doc = "Cooldown remaining ms."] pub cooldown_remaining_ms:u64}
#[derive(Clone,Debug)]#[doc = "Selector Status."] pub struct SelectorStatus{#[doc = "Component."] pub component:&'static str,#[doc = "Version."] pub version:&'static str,#[doc = "Provider count."] pub provider_count:usize,#[doc = "Providers."] pub providers:Vec<ProviderStatus>,#[doc = "Tier usage."] pub tier_usage:TierStats,#[doc = "Uptime ms."] pub uptime_ms:u64,#[doc = "Wall ms."] pub wall_ms:u64}
struct State{providers:Vec<RuntimeProvider>,tier_stats:TierStats,last_tier:Option<u8>,shutting_down:bool}
#[doc = "Rpc Selector."] pub struct RpcSelector{state:Mutex<State>,cooldown:Duration,started:Instant}
impl RpcSelector{
 #[doc = "New."] pub fn new(providers:Vec<Provider>)->Result<Self,String>{if providers.is_empty(){return Err("provider registry is empty".into())}for p in &providers{if p.id.trim().is_empty()||p.endpoint.trim().is_empty()||p.soft_cap==0||p.soft_cap>p.hard_limit||p.tier==0||p.tier>3{return Err("invalid provider".into())}}Ok(Self{state:Mutex::new(State{providers:providers.into_iter().map(|config|RuntimeProvider{config,current:0,last_reset:Instant::now(),cooldown_until:None}).collect(),tier_stats:TierStats::default(),last_tier:None,shutting_down:false}),cooldown:Duration::from_secs(30),started:Instant::now()})}
 #[doc = "Select."] pub fn select(&self,chain:Option<&str>,purpose:Purpose,kind:Option<TransportKind>)->Option<Provider>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if s.shutting_down{return None}let now=Instant::now();let mut indices=(0..s.providers.len()).filter(|i|chain.map(|c|s.providers[*i].config.chains.iter().any(|v|v==c)).unwrap_or(true)&&kind.map(|k|s.providers[*i].config.kind==k).unwrap_or(true)).collect::<Vec<_>>();indices.sort_by_key(|i|preference(s.providers[*i].config.tier,purpose));for i in indices{let p=&mut s.providers[i];if now.duration_since(p.last_reset)>=Duration::from_secs(1){p.current=0;p.last_reset=now}if p.cooldown_until.map(|t|now<t).unwrap_or(false)||p.current>=p.config.soft_cap{continue}p.current+=1;let out=p.config.clone();track(&mut s,out.tier,purpose);return Some(out)}None}
 #[doc = "Select for ingest."] pub fn select_for_ingest(&self,chain:&str)->Option<Provider>{self.select(Some(chain),Purpose::Ingest,None)}#[doc = "Select for execution."] pub fn select_for_execution(&self,chain:&str)->Option<Provider>{self.select(Some(chain),Purpose::Execution,None)}#[doc = "Select for heavy."] pub fn select_for_heavy(&self,chain:&str)->Option<Provider>{self.select(Some(chain),Purpose::Heavy,None)}#[doc = "Select ws."] pub fn select_ws(&self,chain:&str,purpose:Purpose)->Option<Provider>{self.select(Some(chain),purpose,Some(TransportKind::WebSocket))}
 #[doc = "Mark failure."] pub fn mark_failure(&self,id:&str){let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(p)=s.providers.iter_mut().find(|p|p.config.id==id){p.cooldown_until=Some(Instant::now()+self.cooldown);p.current=p.config.soft_cap;}}
 #[doc = "Report block lag."] pub fn report_block_lag(&self,id:&str,observed:f64,reference:f64,threshold:f64){if observed.is_finite()&&reference.is_finite()&&(reference-observed).abs()>threshold{self.mark_failure(id)}}
 #[doc = "Report shred health."] pub fn report_shred_health(&self,drop_rate:f64,last_slot:u64,expected_slot:u64,lag_ms:u64){let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(p)=s.providers.iter_mut().find(|p|p.config.kind==TransportKind::ShredUdp){if expected_slot.saturating_sub(last_slot)>2||drop_rate>0.1||lag_ms>150{p.cooldown_until=Some(Instant::now()+self.cooldown)}else if drop_rate>0.02{p.current=p.config.soft_cap.saturating_mul(9)/10;}}}
 #[doc = "Fastest rpc."] pub fn fastest_rpc(&self,ids:&[String])->Option<Provider>{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());ids.iter().find_map(|id|s.providers.iter().find(|p|&p.config.id==id&&!p.cooldown_until.map(|t|Instant::now()<t).unwrap_or(false)).map(|p|p.config.clone()))}
 #[doc = "Status."] pub fn status(&self)->SelectorStatus{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());let now=Instant::now();SelectorStatus{component:"RpcSelector",version:VERSION,provider_count:s.providers.len(),providers:s.providers.iter().map(|p|ProviderStatus{id:p.config.id.clone(),safe_endpoint:redact(&p.config.endpoint,p.config.kind),chains:p.config.chains.clone(),tier:p.config.tier,role:p.config.role.clone(),hard_limit:p.config.hard_limit,soft_cap:p.config.soft_cap,current:p.current,in_cooldown:p.cooldown_until.map(|t|now<t).unwrap_or(false),cooldown_remaining_ms:p.cooldown_until.map(|t|ms(t.saturating_duration_since(now))).unwrap_or(0)}).collect(),tier_usage:s.tier_stats.clone(),uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
 #[doc = "Flush."] pub fn flush(&self){self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).shutting_down=true;}}
#[cfg(test)]
mod tests {
 use super::*;

 fn provider(id:&str,chain:&str,kind:TransportKind)->Provider{
  Provider{id:id.into(),endpoint:"https://rpc.invalid".into(),chains:vec![chain.into()],hard_limit:1,soft_cap:1,tier:1,role:"primary".into(),kind}
 }

 #[test]
 fn selection_never_falls_back_across_chain_kind_or_limits(){
  let selector=RpcSelector::new(vec![
   provider("eth","ethereum",TransportKind::Http),
   provider("sol","solana",TransportKind::WebSocket),
  ]).unwrap();
  assert!(selector.select_for_execution("missing").is_none());
  assert!(selector.select_ws("ethereum",Purpose::Execution).is_none());
  assert_eq!(selector.select_for_execution("ethereum").unwrap().id,"eth");
  assert!(selector.select_for_execution("ethereum").is_none());
 }

 #[test]
 fn a_cooling_provider_is_not_selected(){
  let selector=RpcSelector::new(vec![provider("eth","ethereum",TransportKind::Http)]).unwrap();
  selector.mark_failure("eth");
  assert!(selector.select_for_execution("ethereum").is_none());
 }
}
fn preference(tier:u8,p:Purpose)->u8{match p{Purpose::Ingest=>if tier==1{0}else{tier},Purpose::Execution|Purpose::Heavy=>if tier==2{0}else{tier},Purpose::General=>tier}}fn track(s:&mut State,tier:u8,p:Purpose){let i=(tier.clamp(1,3)-1)as usize;match p{Purpose::Ingest=>s.tier_stats.ingest[i]+=1,Purpose::Execution=>s.tier_stats.execution[i]+=1,Purpose::Heavy=>s.tier_stats.heavy[i]+=1,Purpose::General=>{}}if s.last_tier.is_some()&&s.last_tier!=Some(tier){s.tier_stats.switches+=1}s.last_tier=Some(tier)}fn redact(endpoint:&str,kind:TransportKind)->String{if kind==TransportKind::ShredUdp{return "udp://data-stream".into()}crate::redact_endpoint(endpoint)}fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}
