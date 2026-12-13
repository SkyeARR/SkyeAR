//! Provider-agnostic Rust rewrite of `intelligence/mind-advisor.js`.
//!
//! The advisor never names or addresses a model vendor. It consumes the universal
//! `ReasoningRouter` interface and returns a fast baseline plus optional enrichment.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdvisoryIntent { Pattern, Continuity, DynamicMapping }
#[derive(Clone, Debug)]
pub struct ReasoningReply { pub text: String, pub model_identifier: String, pub provider_kind: String }
pub trait ReasoningRouter: Send + Sync + 'static {
    fn reason(&self, intent: AdvisoryIntent, prompt: &str, correlation_id: Option<&str>,
        timeout: Duration) -> Result<ReasoningReply, AdvisorError>;
}
pub trait JsonDecoder: Send + Sync + 'static {
    fn decode_object(&self, text: &str) -> Result<BTreeMap<String, AdvisoryValue>, AdvisorError>;
}
#[derive(Clone, Debug, PartialEq)]
pub enum AdvisoryValue {
    Null, Bool(bool), Number(f64), Text(String), List(Vec<AdvisoryValue>),
    Object(BTreeMap<String, AdvisoryValue>),
}
#[derive(Clone, Debug)]
pub struct AdvisorError { pub message: String, pub retryable: bool }

#[derive(Clone, Debug)]
pub struct AdvisorConfig {
    pub timeout: Duration,
    pub max_prompt_bytes: usize,
    pub max_context_items: usize,
    pub max_text_len: usize,
}
impl Default for AdvisorConfig {
    fn default() -> Self { Self { timeout: Duration::from_secs(15), max_prompt_bytes: 64*1024,
        max_context_items: 32, max_text_len: 1_024 } }
}

#[derive(Clone, Debug)]
pub struct PatternContext {
    pub chain: String, pub asset_address: String, pub regime: String,
    pub pressure: u8, pub coherence: Option<f64>, pub analog_count: usize,
    pub recent_pnl: Vec<f64>, pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct PatternAssessment {
    pub enhanced_coherence: f64, pub pattern_label: Option<String>,
    pub novelty_flag: bool, pub recommended_action: String,
    pub reasoning: Option<String>, pub model_enriched: bool,
}
#[derive(Clone, Debug)]
pub struct ContinuityContext {
    pub offline_days: f64, pub regime_at_shutdown: String, pub regime_now: String,
    pub current_factor: f64, pub top_signals: Vec<String>, pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ContinuityAssessment {
    pub recommended_decay_factor: f64, pub regime_drift: String,
    pub rehydration_priority: Vec<String>, pub resume_safety_score: u8,
    pub reasoning: Option<String>, pub model_enriched: bool,
}
#[derive(Clone, Debug)]
pub struct MappingContext {
    pub regime_context: String, pub top_correlations: Vec<String>,
    pub signals: Vec<String>, pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct MappingAssessment {
    pub novel_mappings: Vec<String>, pub suppressed_signals: Vec<String>,
    pub regime_advice: Option<String>, pub model_enriched: bool,
}

enum AdaptiveState<T> { Pending, Resolved(T) }
pub struct AdaptiveAssessment<T: Clone> {
    pub fast: T,
    state: Mutex<AdaptiveState<T>>,
    cv: Condvar,
}
impl<T: Clone> AdaptiveAssessment<T> {
    fn new(fast: T) -> Self { Self { fast, state: Mutex::new(AdaptiveState::Pending), cv: Condvar::new() } }
    fn resolve(&self, value: T) {
        if let Ok(mut state)=self.state.lock() { if matches!(*state,AdaptiveState::Pending){*state=AdaptiveState::Resolved(value);self.cv.notify_all();} }
    }
    pub fn enriched(&self, timeout: Duration) -> T {
        let Ok(state)=self.state.lock() else{return self.fast.clone()};
        let Ok((state,_))=self.cv.wait_timeout_while(state,timeout,|s|matches!(s,AdaptiveState::Pending)) else{return self.fast.clone()};
        match &*state { AdaptiveState::Resolved(v)=>v.clone(), AdaptiveState::Pending=>self.fast.clone() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AdvisorStatus {
    pub total_requests: u64, pub total_successes: u64, pub total_failures: u64,
    pub uptime_ms: u64,
}
struct Stats { requests:u64, successes:u64, failures:u64 }

pub struct MindAdvisor<R: ReasoningRouter, D: JsonDecoder> {
    router: Arc<R>, decoder: Arc<D>, config: AdvisorConfig,
    stats: Mutex<Stats>, started: Instant,
}
impl<R: ReasoningRouter, D: JsonDecoder> MindAdvisor<R,D> {
    pub fn new(router: Arc<R>, decoder: Arc<D>, config: AdvisorConfig) -> Result<Self,AdvisorError>{
        if config.timeout.is_zero()||config.max_prompt_bytes==0||config.max_context_items==0{return Err(AdvisorError{message:"invalid advisor configuration".into(),retryable:false});}
        Ok(Self{router,decoder,config,stats:Mutex::new(Stats{requests:0,successes:0,failures:0}),started:Instant::now()})
    }

    pub fn assess_pattern(&self, context: PatternContext, baseline: PatternAssessment) -> Arc<AdaptiveAssessment<PatternAssessment>> {
        let adaptive=Arc::new(AdaptiveAssessment::new(baseline.clone()));
        self.bump_request();
        let prompt=self.pattern_prompt(&context);
        let result=self.router.reason(AdvisoryIntent::Pattern,&prompt,context.correlation_id.as_deref(),self.config.timeout)
            .and_then(|reply| self.parse_pattern(&reply.text,&baseline));
        match result { Ok(value)=>{self.bump_success();adaptive.resolve(value)}, Err(_)=>{self.bump_failure();adaptive.resolve(baseline)} }
        adaptive
    }

    pub fn assess_continuity(&self, context: ContinuityContext, baseline: ContinuityAssessment) -> Arc<AdaptiveAssessment<ContinuityAssessment>> {
        let adaptive=Arc::new(AdaptiveAssessment::new(baseline.clone())); self.bump_request();
        let prompt=format!("Continuity review. offline_days={:.4}; previous_regime={}; current_regime={}; current_factor={:.6}; signals={:?}. Return one JSON object with recommendedDecayFactor, regimeDrift, rehydrationPriority, resumeSafetyScore, reasoning.",
            context.offline_days,context.regime_at_shutdown,context.regime_now,context.current_factor,&context.top_signals[..context.top_signals.len().min(self.config.max_context_items)]);
        let result=self.router.reason(AdvisoryIntent::Continuity,&prompt,context.correlation_id.as_deref(),self.config.timeout)
            .and_then(|reply|self.parse_continuity(&reply.text,&baseline));
        match result {Ok(value)=>{self.bump_success();adaptive.resolve(value)},Err(_)=>{self.bump_failure();adaptive.resolve(baseline)}} adaptive
    }

    pub fn assess_dynamic_mapping(&self, context: MappingContext, baseline: MappingAssessment) -> Arc<AdaptiveAssessment<MappingAssessment>> {
        let adaptive=Arc::new(AdaptiveAssessment::new(baseline.clone()));self.bump_request();
        let prompt=format!("Dynamic mapping review. regime={}; correlations={:?}; signals={:?}. Return one JSON object with novelMappings, suppressedSignals, regimeAdvice.",context.regime_context,
            &context.top_correlations[..context.top_correlations.len().min(self.config.max_context_items)],
            &context.signals[..context.signals.len().min(self.config.max_context_items)]);
        let result=self.router.reason(AdvisoryIntent::DynamicMapping,&prompt,context.correlation_id.as_deref(),self.config.timeout)
            .and_then(|reply|self.parse_mapping(&reply.text,&baseline));
        match result {Ok(value)=>{self.bump_success();adaptive.resolve(value)},Err(_)=>{self.bump_failure();adaptive.resolve(baseline)}} adaptive
    }

    pub fn status(&self)->AdvisorStatus{let s=self.stats.lock().unwrap_or_else(|poisoned| poisoned.into_inner());AdvisorStatus{total_requests:s.requests,total_successes:s.successes,total_failures:s.failures,uptime_ms:u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)}}
    fn pattern_prompt(&self,c:&PatternContext)->String{format!("Pattern review. chain={}; asset={}; regime={}; pressure={}; coherence={:?}; analog_count={}; recent_pnl={:?}. Return one JSON object with enhancedCoherence, patternLabel, noveltyFlag, recommendedAction, reasoning.",c.chain,c.asset_address,c.regime,c.pressure,c.coherence,c.analog_count,&c.recent_pnl[..c.recent_pnl.len().min(self.config.max_context_items)])}
    fn parse_pattern(&self,text:&str,b:&PatternAssessment)->Result<PatternAssessment,AdvisorError>{let m=self.decoder.decode_object(text)?;Ok(PatternAssessment{enhanced_coherence:number(&m,"enhancedCoherence").unwrap_or(b.enhanced_coherence).clamp(0.0,1.0),pattern_label:text_value(&m,"patternLabel").or_else(||b.pattern_label.clone()),novelty_flag:boolean(&m,"noveltyFlag").unwrap_or(false),recommended_action:text_value(&m,"recommendedAction").unwrap_or_else(||b.recommended_action.clone()),reasoning:text_value(&m,"reasoning"),model_enriched:true})}
    fn parse_continuity(&self,text:&str,b:&ContinuityAssessment)->Result<ContinuityAssessment,AdvisorError>{let m=self.decoder.decode_object(text)?;Ok(ContinuityAssessment{recommended_decay_factor:number(&m,"recommendedDecayFactor").unwrap_or(b.recommended_decay_factor).clamp(0.0,1.0),regime_drift:text_value(&m,"regimeDrift").unwrap_or_else(||b.regime_drift.clone()),rehydration_priority:text_list(&m,"rehydrationPriority",self.config.max_context_items),resume_safety_score:number(&m,"resumeSafetyScore").unwrap_or(b.resume_safety_score as f64).clamp(0.0,100.0) as u8,reasoning:text_value(&m,"reasoning"),model_enriched:true})}
    fn parse_mapping(&self,text:&str,b:&MappingAssessment)->Result<MappingAssessment,AdvisorError>{let m=self.decoder.decode_object(text)?;Ok(MappingAssessment{novel_mappings:text_list(&m,"novelMappings",self.config.max_context_items),suppressed_signals:text_list(&m,"suppressedSignals",self.config.max_context_items),regime_advice:text_value(&m,"regimeAdvice").or_else(||b.regime_advice.clone()),model_enriched:true})}
    fn bump_request(&self){if let Ok(mut s)=self.stats.lock(){s.requests=s.requests.saturating_add(1)}}
    fn bump_success(&self){if let Ok(mut s)=self.stats.lock(){s.successes=s.successes.saturating_add(1)}}
    fn bump_failure(&self){if let Ok(mut s)=self.stats.lock(){s.failures=s.failures.saturating_add(1)}}
}
fn number(m:&BTreeMap<String,AdvisoryValue>,k:&str)->Option<f64>{match m.get(k){Some(AdvisoryValue::Number(v))if v.is_finite()=>Some(*v),_=>None}}
fn boolean(m:&BTreeMap<String,AdvisoryValue>,k:&str)->Option<bool>{match m.get(k){Some(AdvisoryValue::Bool(v))=>Some(*v),_=>None}}
fn text_value(m:&BTreeMap<String,AdvisoryValue>,k:&str)->Option<String>{match m.get(k){Some(AdvisoryValue::Text(v))=>Some(v.clone()),_=>None}}
fn text_list(m:&BTreeMap<String,AdvisoryValue>,k:&str,max:usize)->Vec<String>{match m.get(k){Some(AdvisoryValue::List(v))=>v.iter().filter_map(|x|if let AdvisoryValue::Text(s)=x{Some(s.clone())}else{None}).take(max).collect(),_=>Vec::new()}}
