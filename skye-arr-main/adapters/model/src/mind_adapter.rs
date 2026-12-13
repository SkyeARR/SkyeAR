//! Universal compatibility adapter for legacy mind call sites.
//!
//! All provider-specific endpoint checks, model names, response fields, and exports
//! have been removed. The adapter depends only on `UniversalMindRouter` and reports
//! neutral `model-enriched` results.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub enum MindRole { Assess, Pattern, Reflect }
#[derive(Clone, Debug)]
pub struct ModelReply { pub text: String, pub model_identifier: String, pub provider_kind: String }
#[derive(Clone, Debug)]
pub struct AdapterError { pub message: String, pub retryable: bool }
pub trait UniversalMindRouter: Send + Sync + 'static {
    fn ready(&self, timeout: Duration) -> Result<(), AdapterError>;
    fn invoke(&self, role: MindRole, prompt: &str, correlation_id: Option<&str>,
        timeout: Duration) -> Result<ModelReply, AdapterError>;
}
pub trait EvidenceJournal: Send + Sync + 'static {
    fn inference(&self, role: MindRole, model_identifier: &str, provider_kind: &str,
        duration: Duration, success: bool) -> Result<(), AdapterError>;
}
pub trait StructuredDecoder: Send + Sync + 'static {
    fn number(&self, text: &str, key: &str) -> Option<f64>;
    fn string(&self, text: &str, key: &str) -> Option<String>;
    fn strings(&self, text: &str, key: &str, max: usize) -> Vec<String>;
}

#[derive(Clone, Debug)]
pub struct AdapterConfig { pub timeout: Duration, pub max_items: usize }
impl Default for AdapterConfig { fn default()->Self{Self{timeout:Duration::from_secs(15),max_items:32}} }
#[derive(Clone, Debug)]
pub struct Assessment { pub adjusted_score:f64,pub risk_flags:Vec<String>,pub narrative:String,pub source:&'static str }
#[derive(Clone, Debug)]
pub struct PatternInference { pub coherence:f64,pub mapped_analogs:Vec<String>,pub reasoning:String,pub source:&'static str }
#[derive(Clone, Debug)]
pub struct Reflection { pub reflection:String,pub recommendation:String,pub source:&'static str }
#[derive(Clone, Debug,Default)]
pub struct AdapterStatus {pub healthy:bool,pub assess:u64,pub pattern:u64,pub reflect:u64,pub errors:u64,pub average_ms:f64,pub uptime_ms:u64}
struct Stats{assess:u64,pattern:u64,reflect:u64,errors:u64,total_ms:u128,calls:u64,healthy:bool}

pub struct MindAdapter<R:UniversalMindRouter,D:StructuredDecoder>{router:Arc<R>,decoder:Arc<D>,journal:Option<Arc<dyn EvidenceJournal>>,config:AdapterConfig,stats:Mutex<Stats>,started:Instant}
impl<R:UniversalMindRouter,D:StructuredDecoder> MindAdapter<R,D>{
    pub fn new(router:Arc<R>,decoder:Arc<D>,journal:Option<Arc<dyn EvidenceJournal>>,config:AdapterConfig)->Result<Self,AdapterError>{
        if config.timeout.is_zero()||config.max_items==0{return Err(AdapterError{message:"invalid adapter configuration".into(),retryable:false});}
        let healthy=router.ready(config.timeout).is_ok();
        Ok(Self{router,decoder,journal,config,stats:Mutex::new(Stats{assess:0,pattern:0,reflect:0,errors:0,total_ms:0,calls:0,healthy}),started:Instant::now()})
    }
    pub fn assess(&self,prompt:&str,heuristic_score:f64,correlation:Option<&str>)->Assessment{
        let fast=Assessment{adjusted_score:heuristic_score.clamp(0.0,100.0),risk_flags:Vec::new(),narrative:String::new(),source:"heuristic"};
        let t=Instant::now();let result=self.router.invoke(MindRole::Assess,prompt,correlation,self.config.timeout);
        self.record(MindRole::Assess,t.elapsed(),&result);
        match result{Ok(r)=>Assessment{adjusted_score:self.decoder.number(&r.text,"adjustedScore").unwrap_or(fast.adjusted_score).clamp(0.0,100.0),risk_flags:self.decoder.strings(&r.text,"riskFlags",self.config.max_items),narrative:self.decoder.string(&r.text,"narrative").unwrap_or_default(),source:"model-enriched"},Err(_)=>fast}
    }
    pub fn infer_pattern(&self,prompt:&str,analogs:Vec<String>,fast_coherence:f64,correlation:Option<&str>)->PatternInference{
        let fast=PatternInference{coherence:fast_coherence.clamp(0.0,1.0),mapped_analogs:analogs,reasoning:String::new(),source:"heuristic"};
        let t=Instant::now();let result=self.router.invoke(MindRole::Pattern,prompt,correlation,self.config.timeout);self.record(MindRole::Pattern,t.elapsed(),&result);
        match result{Ok(r)=>PatternInference{coherence:self.decoder.number(&r.text,"coherence").unwrap_or(fast.coherence).clamp(0.0,1.0),mapped_analogs:self.decoder.string(&r.text,"bestAnalogKey").map(|v|vec![v]).unwrap_or_else(||fast.mapped_analogs.clone()),reasoning:self.decoder.string(&r.text,"reasoning").unwrap_or_default(),source:"model-enriched"},Err(_)=>fast}
    }
    pub fn reflect(&self,prompt:&str,correlation:Option<&str>)->Reflection{
        let fast=Reflection{reflection:String::new(),recommendation:"PROCEED_WITH_CAUTION".into(),source:"heuristic"};
        let t=Instant::now();let result=self.router.invoke(MindRole::Reflect,prompt,correlation,self.config.timeout);self.record(MindRole::Reflect,t.elapsed(),&result);
        match result{Ok(r)=>Reflection{reflection:self.decoder.string(&r.text,"reflection").unwrap_or_default(),recommendation:self.decoder.string(&r.text,"recommendation").unwrap_or_else(||fast.recommendation.clone()),source:"model-enriched"},Err(_)=>fast}
    }
    pub fn status(&self)->AdapterStatus{let s=self.stats.lock().unwrap_or_else(|poisoned| poisoned.into_inner());AdapterStatus{healthy:s.healthy,assess:s.assess,pattern:s.pattern,reflect:s.reflect,errors:s.errors,average_ms:if s.calls>0{s.total_ms as f64/s.calls as f64}else{0.0},uptime_ms:u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)}}
    fn record(&self,role:MindRole,duration:Duration,result:&Result<ModelReply,AdapterError>){if let Ok(mut s)=self.stats.lock(){match role{MindRole::Assess=>s.assess+=1,MindRole::Pattern=>s.pattern+=1,MindRole::Reflect=>s.reflect+=1};s.calls+=1;s.total_ms=s.total_ms.saturating_add(duration.as_millis());if result.is_err(){s.errors+=1;s.healthy=false}else{s.healthy=true}}if let(Some(j),Ok(r))=(&self.journal,result){let _=j.inference(role,&r.model_identifier,&r.provider_kind,duration,true);}}
}
