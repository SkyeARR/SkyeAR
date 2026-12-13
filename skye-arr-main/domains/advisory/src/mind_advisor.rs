//! Provider-agnostic Rust rewrite of `intelligence/mind-advisor.js`.
//!
//! The advisor never names or addresses a model vendor. It consumes the universal
//! `ReasoningRouter` interface and returns a fast baseline plus optional enrichment.
//!
//! Posture: The three assess paths stay on the baseline when the text is untrusted. The composed prompt is not sent. skye does not call this advisor. It does not authorize.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Advisory Intent."] pub enum AdvisoryIntent { #[doc = "Pattern."] Pattern, #[doc = "Continuity."] Continuity, #[doc = "Dynamic Mapping."] DynamicMapping }
#[derive(Clone, Debug)]
#[doc = "Reasoning Reply."] pub struct ReasoningReply { #[doc = "Text."] pub text: String, #[doc = "Model identifier."] pub model_identifier: String, #[doc = "Provider kind."] pub provider_kind: String }
#[doc = "Contract for reasoning router."] pub trait ReasoningRouter: Send + Sync + 'static {
    #[doc = "Reason."] fn reason(&self, intent: AdvisoryIntent, prompt: &str, correlation_id: Option<&str>,
        timeout: Duration) -> Result<ReasoningReply, AdvisorError>;
}
#[doc = "Contract for json decoder."] pub trait JsonDecoder: Send + Sync + 'static {
    #[doc = "Decode object."] fn decode_object(&self, text: &str) -> Result<BTreeMap<String, AdvisoryValue>, AdvisorError>;
}
#[derive(Clone, Debug, PartialEq)]
#[doc = "Advisory Value."] pub enum AdvisoryValue {
    #[doc = "Null."] Null, #[doc = "Bool."] Bool(bool), #[doc = "Number."] Number(f64), #[doc = "Text."] Text(String), #[doc = "List."] List(Vec<AdvisoryValue>),
    #[doc = "Object."] Object(BTreeMap<String, AdvisoryValue>),
}
#[derive(Clone, Debug)]
#[doc = "Advisor Error."] pub struct AdvisorError { #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }

#[derive(Clone, Debug)]
#[doc = "Advisor Config."] pub struct AdvisorConfig {
    #[doc = "Timeout."] pub timeout: Duration,
    #[doc = "Max prompt bytes."] pub max_prompt_bytes: usize,
    #[doc = "Max context items."] pub max_context_items: usize,
    #[doc = "Max text len."] pub max_text_len: usize,
}
impl Default for AdvisorConfig {
    fn default() -> Self { Self { timeout: Duration::from_secs(15), max_prompt_bytes: 64*1024,
        max_context_items: 32, max_text_len: 1_024 } }
}

#[derive(Clone, Debug)]
#[doc = "Pattern Context."] pub struct PatternContext {
    #[doc = "Chain."] pub chain: String, #[doc = "Asset address."] pub asset_address: String, #[doc = "Regime."] pub regime: String,
    #[doc = "Pressure."] pub pressure: u8, #[doc = "Coherence."] pub coherence: Option<f64>, #[doc = "Analog count."] pub analog_count: usize,
    #[doc = "Recent pnl."] pub recent_pnl: Vec<f64>, #[doc = "Correlation id."] pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
#[doc = "Pattern Assessment."] pub struct PatternAssessment {
    #[doc = "Enhanced coherence."] pub enhanced_coherence: f64, #[doc = "Pattern label."] pub pattern_label: Option<String>,
    #[doc = "Novelty flag."] pub novelty_flag: bool, #[doc = "Recommended action."] pub recommended_action: String,
    #[doc = "Reasoning."] pub reasoning: Option<String>, #[doc = "Model enriched."] pub model_enriched: bool,
}
#[derive(Clone, Debug)]
#[doc = "Continuity Context."] pub struct ContinuityContext {
    #[doc = "Offline days."] pub offline_days: f64, #[doc = "Regime at shutdown."] pub regime_at_shutdown: String, #[doc = "Regime now."] pub regime_now: String,
    #[doc = "Current factor."] pub current_factor: f64, #[doc = "Top signals."] pub top_signals: Vec<String>, #[doc = "Correlation id."] pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
#[doc = "Continuity Assessment."] pub struct ContinuityAssessment {
    #[doc = "Recommended decay factor."] pub recommended_decay_factor: f64, #[doc = "Regime drift."] pub regime_drift: String,
    #[doc = "Rehydration priority."] pub rehydration_priority: Vec<String>, #[doc = "Resume safety score."] pub resume_safety_score: u8,
    #[doc = "Reasoning."] pub reasoning: Option<String>, #[doc = "Model enriched."] pub model_enriched: bool,
}
#[derive(Clone, Debug)]
#[doc = "Mapping Context."] pub struct MappingContext {
    #[doc = "Regime context."] pub regime_context: String, #[doc = "Top correlations."] pub top_correlations: Vec<String>,
    #[doc = "Signals."] pub signals: Vec<String>, #[doc = "Correlation id."] pub correlation_id: Option<String>,
}
#[derive(Clone, Debug)]
#[doc = "Mapping Assessment."] pub struct MappingAssessment {
    #[doc = "Novel mappings."] pub novel_mappings: Vec<String>, #[doc = "Suppressed signals."] pub suppressed_signals: Vec<String>,
    #[doc = "Regime advice."] pub regime_advice: Option<String>, #[doc = "Model enriched."] pub model_enriched: bool,
}

enum AdaptiveState<T> { Pending, Resolved(T) }
#[doc = "Adaptive Assessment."] pub struct AdaptiveAssessment<T: Clone> {
    #[doc = "Fast."] pub fast: T,
    state: Mutex<AdaptiveState<T>>,
    cv: Condvar,
}
impl<T: Clone> AdaptiveAssessment<T> {
    fn new(fast: T) -> Self { Self { fast, state: Mutex::new(AdaptiveState::Pending), cv: Condvar::new() } }
    fn resolve(&self, value: T) {
        if let Ok(mut state)=self.state.lock() { if matches!(*state,AdaptiveState::Pending){*state=AdaptiveState::Resolved(value);self.cv.notify_all();} }
    }
    #[doc = "Enriched."] pub fn enriched(&self, timeout: Duration) -> T {
        let Ok(state)=self.state.lock() else{return self.fast.clone()};
        let Ok((state,_))=self.cv.wait_timeout_while(state,timeout,|s|matches!(s,AdaptiveState::Pending)) else{return self.fast.clone()};
        match &*state { AdaptiveState::Resolved(v)=>v.clone(), AdaptiveState::Pending=>self.fast.clone() }
    }
}

#[derive(Clone, Debug, Default)]
#[doc = "Advisor Status."] pub struct AdvisorStatus {
    #[doc = "Total requests."] pub total_requests: u64, #[doc = "Total successes."] pub total_successes: u64, #[doc = "Total failures."] pub total_failures: u64,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
}
struct Stats { requests:u64, successes:u64, failures:u64 }

#[doc = "Mind Advisor."] pub struct MindAdvisor<R: ReasoningRouter, D: JsonDecoder> {
    router: Arc<R>, decoder: Arc<D>, config: AdvisorConfig,
    stats: Mutex<Stats>, started: Instant,
}
impl<R: ReasoningRouter, D: JsonDecoder> MindAdvisor<R,D> {
    #[doc = "New."] pub fn new(router: Arc<R>, decoder: Arc<D>, config: AdvisorConfig) -> Result<Self,AdvisorError>{
        if config.timeout.is_zero()||config.max_prompt_bytes==0||config.max_context_items==0{return Err(AdvisorError{message:"invalid advisor configuration".into(),retryable:false});}
        Ok(Self{router,decoder,config,stats:Mutex::new(Stats{requests:0,successes:0,failures:0}),started:Instant::now()})
    }

    #[doc = "Assess pattern."] pub fn assess_pattern(&self, context: PatternContext, baseline: PatternAssessment) -> Arc<AdaptiveAssessment<PatternAssessment>> {
        let adaptive=Arc::new(AdaptiveAssessment::new(baseline.clone()));
        self.bump_request();
        let prompt=self.pattern_prompt(&context);
        if port_model::untrusted_reason(&prompt).is_some(){self.bump_failure();adaptive.resolve(baseline);return adaptive;}
        let result=self.router.reason(AdvisoryIntent::Pattern,&prompt,context.correlation_id.as_deref(),self.config.timeout)
            .and_then(|reply| self.parse_pattern(&reply.text,&baseline));
        match result { Ok(value)=>{self.bump_success();adaptive.resolve(value)}, Err(_)=>{self.bump_failure();adaptive.resolve(baseline)} }
        adaptive
    }

    #[doc = "Assess continuity."] pub fn assess_continuity(&self, context: ContinuityContext, baseline: ContinuityAssessment) -> Arc<AdaptiveAssessment<ContinuityAssessment>> {
        let adaptive=Arc::new(AdaptiveAssessment::new(baseline.clone())); self.bump_request();
        let prompt=format!("Continuity review. offline_days={:.4}; previous_regime={}; current_regime={}; current_factor={:.6}; signals={:?}. Return one JSON object with recommendedDecayFactor, regimeDrift, rehydrationPriority, resumeSafetyScore, reasoning.",
            context.offline_days,context.regime_at_shutdown,context.regime_now,context.current_factor,&context.top_signals[..context.top_signals.len().min(self.config.max_context_items)]);
        if port_model::untrusted_reason(&prompt).is_some(){self.bump_failure();adaptive.resolve(baseline);return adaptive;}
        let result=self.router.reason(AdvisoryIntent::Continuity,&prompt,context.correlation_id.as_deref(),self.config.timeout)
            .and_then(|reply|self.parse_continuity(&reply.text,&baseline));
        match result {Ok(value)=>{self.bump_success();adaptive.resolve(value)},Err(_)=>{self.bump_failure();adaptive.resolve(baseline)}} adaptive
    }

    #[doc = "Assess dynamic mapping."] pub fn assess_dynamic_mapping(&self, context: MappingContext, baseline: MappingAssessment) -> Arc<AdaptiveAssessment<MappingAssessment>> {
        let adaptive=Arc::new(AdaptiveAssessment::new(baseline.clone()));self.bump_request();
        let prompt=format!("Dynamic mapping review. regime={}; correlations={:?}; signals={:?}. Return one JSON object with novelMappings, suppressedSignals, regimeAdvice.",context.regime_context,
            &context.top_correlations[..context.top_correlations.len().min(self.config.max_context_items)],
            &context.signals[..context.signals.len().min(self.config.max_context_items)]);
        if port_model::untrusted_reason(&prompt).is_some(){self.bump_failure();adaptive.resolve(baseline);return adaptive;}
        let result=self.router.reason(AdvisoryIntent::DynamicMapping,&prompt,context.correlation_id.as_deref(),self.config.timeout)
            .and_then(|reply|self.parse_mapping(&reply.text,&baseline));
        match result {Ok(value)=>{self.bump_success();adaptive.resolve(value)},Err(_)=>{self.bump_failure();adaptive.resolve(baseline)}} adaptive
    }

    #[doc = "Status."] pub fn status(&self)->AdvisorStatus{let s=self.stats.lock().unwrap_or_else(|poisoned| poisoned.into_inner());AdvisorStatus{total_requests:s.requests,total_successes:s.successes,total_failures:s.failures,uptime_ms:u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)}}    fn pattern_prompt(&self,c:&PatternContext)->String{format!("Pattern review. chain={}; asset={}; regime={}; pressure={}; coherence={:?}; analog_count={}; recent_pnl={:?}. Return one JSON object with enhancedCoherence, patternLabel, noveltyFlag, recommendedAction, reasoning.",c.chain,c.asset_address,c.regime,c.pressure,c.coherence,c.analog_count,&c.recent_pnl[..c.recent_pnl.len().min(self.config.max_context_items)])}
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
