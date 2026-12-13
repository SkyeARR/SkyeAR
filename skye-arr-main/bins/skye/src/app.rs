//! App v2.3-rust: chain-adapter ports layer from app.docx.
//!
//! `memory::boot` calls `create_all_adapters`. The memory factories refuse
//! `send_transaction` and `execute`. The dummy types in the unit tests do not
//! refuse; they are not the boot path. `allow(dead_code)` is unused methods.
//!
//! Posture: memory::boot calls create_all_adapters. The unit-test dummies do not refuse send; the memory factories do. This file does not dial a network.
#![allow(dead_code, unreachable_pub)]
use std::collections::{BTreeMap,HashMap};use std::sync::{Arc,Mutex};use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
pub(crate) const VERSION:&str="2.3-rust";pub(crate) const DEFAULT_CHAIN:&str="solana";
#[derive(Clone,Debug)]pub(crate) struct AppError{pub message:String,pub context:BTreeMap<String,String>}#[derive(Clone,Debug)]pub(crate) enum Value{Null,Bool(bool),Integer(i128),Text(String),Array(Vec<Value>),Object(BTreeMap<String,Value>)}
pub(crate) trait RpcProvider:Send+Sync+'static{fn get_balance(&self,address:&str)->Result<u128,AppError>;fn get_block_height(&self)->Result<u64,AppError>;fn send_transaction(&self,bytes:&[u8])->Result<String,AppError>;fn confirm_transaction(&self,id:&str)->Result<bool,AppError>;}pub(crate) trait ChainAdapter:Send+Sync+'static{fn health(&self)->Result<Value,AppError>;fn capabilities(&self)->Result<Value,AppError>;fn execute(&self,order:Value)->Result<Value,AppError>;fn native_symbol(&self)->Option<String>{None}fn native_decimals(&self)->Option<u8>{None}}pub(crate) trait AdapterFactory:Send+Sync+'static{fn create(&self,chain:&str)->Result<AdapterSet,AppError>;}pub(crate) trait Journal:Send+Sync+'static{fn append(&self,event:&JournalEvent,timeout:Duration)->Result<(),AppError>;}
pub(crate) struct AdapterSet{pub rpc:Arc<dyn RpcProvider>,pub chain:Arc<dyn ChainAdapter>}
#[derive(Clone,Debug)]pub(crate) enum JournalEvent{Initialized{supported_chains:Vec<String>,wall_ms:u64,mono_ms:u64},AdaptersLoaded{chain:String,wall_ms:u64,mono_ms:u64},Flushed{wall_ms:u64,mono_ms:u64}}
#[derive(Clone,Debug)]pub(crate) struct ChainProfile{pub chain:String,pub symbol:String,pub decimals:u8}#[derive(Clone,Debug)]pub(crate) struct AppStatus{pub component:&'static str,pub version:&'static str,pub supported_chains:Vec<String>,pub loaded_chains:Vec<String>,pub healthy:bool,pub uptime_ms:u64,pub wall_ms:u64,pub mono_ms:u64}
struct State{factories:HashMap<String,Arc<dyn AdapterFactory>>,loaded:HashMap<String,Arc<AdapterSet>>,shutting_down:bool,flush:Option<Result<(),AppError>>}
pub(crate) struct App{journal:Arc<dyn Journal>,state:Mutex<State>,started:Instant,timeout:Duration}
impl App{pub(crate) fn new(journal:Arc<dyn Journal>,factories:HashMap<String,Arc<dyn AdapterFactory>>)->Result<Self,AppError>{for c in ["solana","bitcoin","ethereum"]{if !factories.contains_key(c){return Err(error("required chain factories missing"))}}let app=Self{journal,state:Mutex::new(State{factories,loaded:HashMap::new(),shutting_down:false,flush:None}),started:Instant::now(),timeout:Duration::from_secs(2)};let chains=app.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).factories.keys().cloned().collect();app.journal.append(&JournalEvent::Initialized{supported_chains:chains,wall_ms:wall(),mono_ms:ms(app.started.elapsed())},app.timeout)?;Ok(app)}pub(crate) fn create_adapters(&self,chain:Option<&str>)->Result<Arc<AdapterSet>,AppError>{let chain=chain.unwrap_or(DEFAULT_CHAIN).to_ascii_lowercase();let factory={let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if s.shutting_down{return Err(error("app shutting down"))}s.factories.get(&chain).cloned().ok_or_else(||error("unsupported chain"))?};let set=Arc::new(factory.create(&chain)?);self.journal.append(&JournalEvent::AdaptersLoaded{chain:chain.clone(),wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.timeout)?;self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).loaded.insert(chain,set.clone());Ok(set)}/// Loads every chain. Any failure aborts the whole load; partial results are
/// never returned.
pub fn create_all_adapters(&self)->Result<HashMap<String,Arc<AdapterSet>>,AppError>{let chains=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).factories.keys().cloned().collect::<Vec<_>>();let mut out=HashMap::with_capacity(chains.len());for c in chains{let set=self.create_adapters(Some(&c))?;out.insert(c,set);}Ok(out)}pub(crate) fn get_chain_profile(&self,chain:Option<&str>)->ChainProfile{let c=chain.unwrap_or(DEFAULT_CHAIN).to_ascii_lowercase();ChainProfile{chain:c.clone(),symbol:self.get_native_symbol(Some(&c)),decimals:self.get_native_decimals(Some(&c))}}pub(crate) fn get_native_symbol(&self,chain:Option<&str>)->String{let c=chain.unwrap_or(DEFAULT_CHAIN).to_ascii_lowercase();if let Some(v)=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).loaded.get(&c).and_then(|a|a.chain.native_symbol()){return v}match c.as_str(){"solana"=>"SOL","ethereum"=>"ETH","bitcoin"=>"BTC",_=>"NativeUnit"}.into()}pub(crate) fn get_native_decimals(&self,chain:Option<&str>)->u8{let c=chain.unwrap_or(DEFAULT_CHAIN).to_ascii_lowercase();if let Some(v)=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).loaded.get(&c).and_then(|a|a.chain.native_decimals()){return v}match c.as_str(){"solana"=>9,"bitcoin"=>8,_=>18}}pub(crate) fn get_skye_status(&self)->AppStatus{let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());AppStatus{component:"App",version:VERSION,supported_chains:s.factories.keys().cloned().collect(),loaded_chains:s.loaded.keys().cloned().collect(),healthy:!s.shutting_down,uptime_ms:ms(self.started.elapsed()),wall_ms:wall(),mono_ms:ms(self.started.elapsed())}}pub(crate) fn flush(&self)->Result<(),AppError>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;s.loaded.clear();drop(s);let r=self.journal.append(&JournalEvent::Flushed{wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.timeout);self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush=Some(r.clone());r}}fn error(m:&str)->AppError{AppError{message:m.into(),context:BTreeMap::new()}}fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyRpc;
    impl RpcProvider for DummyRpc {
        fn get_balance(&self, _address: &str) -> Result<u128,AppError> { Ok(0) }
        fn get_block_height(&self) -> Result<u64,AppError> { Ok(0) }
        fn send_transaction(&self, _bytes: &[u8]) -> Result<String,AppError> { Ok(String::new()) }
        fn confirm_transaction(&self, _id: &str) -> Result<bool,AppError> { Ok(true) }
    }
    struct DummyChain;
    impl ChainAdapter for DummyChain {
        fn health(&self) -> Result<Value,AppError> { Ok(Value::Null) }
        fn capabilities(&self) -> Result<Value,AppError> { Ok(Value::Null) }
        fn execute(&self, _order: Value) -> Result<Value,AppError> { Ok(Value::Null) }
    }
    struct Factory { fail: bool }
    impl AdapterFactory for Factory {
        fn create(&self, _chain: &str) -> Result<AdapterSet,AppError> {
            if self.fail { return Err(error("factory failed")); }
            Ok(AdapterSet { rpc: Arc::new(DummyRpc), chain: Arc::new(DummyChain) })
        }
    }
    struct OkJournal;
    impl Journal for OkJournal {
        fn append(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(),AppError> { Ok(()) }
    }
    struct FailingJournal;
    impl Journal for FailingJournal {
        fn append(&self, _event: &JournalEvent, _timeout: Duration)
            -> Result<(),AppError> { Err(error("journal down")) }
    }

    fn factories(fail_chain: Option<&str>) -> HashMap<String,Arc<dyn AdapterFactory>> {
        ["solana", "bitcoin", "ethereum"].into_iter().map(|c| {
            (c.to_string(), Arc::new(Factory { fail: Some(c) == fail_chain })
                as Arc<dyn AdapterFactory>)
        }).collect()
    }

    #[test]
    fn create_all_adapters_aborts_on_any_factory_error() {
        let app = match App::new(Arc::new(OkJournal), factories(Some("ethereum"))) {
            Ok(app) => app,
            Err(_) => unreachable!("test app must construct"),
        };
        assert!(app.create_all_adapters().is_err());
    }

    #[test]
    fn create_all_adapters_loads_every_chain() {
        let app = match App::new(Arc::new(OkJournal), factories(None)) {
            Ok(app) => app,
            Err(_) => unreachable!("test app must construct"),
        };
        match app.create_all_adapters() {
            Ok(all) => assert_eq!(all.len(), 3),
            Err(_) => unreachable!("all factories succeed"),
        }
    }

    #[test]
    fn construction_fails_when_boot_journal_is_down() {
        assert!(App::new(Arc::new(FailingJournal), factories(None)).is_err());
    }
}
