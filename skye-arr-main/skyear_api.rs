//! skyear_api: runtime-neutral REST dispatch core.
//!
//! Preserves the name and public API identity while moving HTTP transport, UUIDs,
//! authentication secrets, module calls, backtesting, agent missions, exploration,
//! evolution proposals, clocks, and logging behind explicit ports.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NAME: &str = "skyear_api";
pub const VERSION: &str = "1.0-rust";

#[derive(Clone, Debug)]
pub struct ApiPolicy {
    pub cors_origin: String,
    pub api_key: Option<String>,
    pub request_body_limit: usize,
    pub request_body_timeout: Duration,
    pub post_requests_per_second: u32,
    pub action_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for ApiPolicy {
    fn default() -> Self {
        Self { cors_origin: "*".into(), api_key: None,
            request_body_limit: 64_000,
            request_body_timeout: Duration::from_secs(5),
            post_requests_per_second: 5,
            action_timeout: Duration::from_secs(45),
            shutdown_timeout: Duration::from_secs(3),
            max_identifier_len: 256 }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Method { Get, Post, Options }
#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub authorization: Option<String>,
    pub correlation_id: String,
    pub body: BTreeMap<String, Value>,
}
#[derive(Clone, Debug)]
pub enum Value {
    Null, Bool(bool), Integer(i128), Text(String),
    Array(Vec<Value>), Object(BTreeMap<String,Value>),
}
#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub headers: BTreeMap<String,String>,
    pub body: BTreeMap<String,Value>,
}
#[derive(Clone, Debug)]pub struct ApiError { pub status: u16, pub message: String }

pub trait ApiModule: Send + Sync + 'static {
    fn key(&self) -> &str;
    fn status(&self) -> Result<BTreeMap<String,Value>,ApiError>;
    fn health_check(&self) -> Result<bool,ApiError>;
    fn invoke(&self, operation: &str, body: &BTreeMap<String,Value>,
        timeout: Duration) -> Result<BTreeMap<String,Value>,ApiError>;
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent) -> Result<(),ApiError>;
}
#[derive(Clone, Debug)]pub enum JournalEvent {
    RequestCompleted { method: Method, path: String, status: u16,
        elapsed_micros: u64, wall_ms: u64, mono_ms: u64, correlation_id: String },
    InternalError { path: String, detail: String, correlation_id: String,
        wall_ms: u64, mono_ms: u64 },
    Started { wall_ms: u64, mono_ms: u64 },
    Stopped { wall_ms: u64, mono_ms: u64 },
}

#[derive(Clone, Copy, Debug)]
struct Bucket { tokens_milli: u64, last_refill: Instant }
struct State {
    modules: HashMap<String,Arc<dyn ApiModule>>,
    buckets: HashMap<String,Bucket>,
    running: bool,
    shutting_down: bool,
    total_requests: u64,
    errors: u64,
}
#[derive(Clone, Debug)]pub struct ApiStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub running: bool,
    pub shutting_down: bool,
    pub registered_modules: Vec<String>,
    pub total_requests: u64,
    pub errors: u64,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

pub struct skyear_api {
    journal: Arc<dyn Journal>,
    policy: ApiPolicy,
    state: Mutex<State>,
    started: Instant,
}
impl skyear_api {
    pub fn new(journal: Arc<dyn Journal>, policy: ApiPolicy) -> Result<Self,ApiError> {
        if policy.request_body_limit == 0 || policy.request_body_timeout.is_zero()
            || policy.post_requests_per_second == 0 || policy.action_timeout.is_zero() {
            return Err(ApiError { status: 500, message: "invalid API policy".into() });
        }
        Ok(Self { journal, policy, state: Mutex::new(State {
            modules: HashMap::new(), buckets: HashMap::new(), running: false,
            shutting_down: false, total_requests: 0, errors: 0 }),
            started: Instant::now() })
    }

    pub fn register_module(&self, name: &str, module: Arc<dyn ApiModule>) -> bool {
        let name = name.trim();
        if name.is_empty() || name.len() > self.policy.max_identifier_len
            || name.bytes().any(|b|b.is_ascii_control()) { return false; }
        self.state.lock().map(|mut s| { s.modules.insert(name.into(),module); true })
            .unwrap_or(false)
    }

    pub fn start_api(&self) -> Result<(),ApiError> {
        let mut state = self.state.lock().map_err(|_|internal("API lock poisoned"))?;
        if state.shutting_down { return Err(internal("API is shutting down")); }
        state.running = true; drop(state);
        self.journal.append(&JournalEvent::Started {
            wall_ms: wall(), mono_ms: ms(self.started.elapsed()) })
    }

    pub fn handle(&self, request: &Request) -> Response {
        let started = Instant::now();
        let path = request.path.split('?').next().unwrap_or(&request.path).to_owned();
        let result = self.dispatch(request,&path);
        let response = match result {
            Ok((status,body)) => self.response(status,body,&request.correlation_id),
            Err(error) => {
                if error.status >= 500 {
                    if let Ok(mut state)=self.state.lock(){state.errors=state.errors.saturating_add(1);}
                    let _=self.journal.append(&JournalEvent::InternalError { path:path.clone(),
                        detail:error.message.clone(), correlation_id:request.correlation_id.clone(),
                        wall_ms:wall(), mono_ms:ms(self.started.elapsed()) });
                }
                self.error_response(error.status,
                    if error.status>=500{"internal server error"}else{&error.message},
                    &request.correlation_id)
            }
        };
        if let Ok(mut state)=self.state.lock(){state.total_requests=state.total_requests.saturating_add(1);}
        let _=self.journal.append(&JournalEvent::RequestCompleted {
            method:request.method, path, status:response.status,
            elapsed_micros:us(started.elapsed()), wall_ms:wall(),
            mono_ms:ms(self.started.elapsed()), correlation_id:request.correlation_id.clone() });
        response
    }

    fn dispatch(&self, request:&Request, path:&str)
        -> Result<(u16,BTreeMap<String,Value>),ApiError> {
        { let state=self.state.lock().map_err(|_|internal("API lock poisoned"))?;
          if !state.running || state.shutting_down { return Err(ApiError{status:503,message:"API unavailable".into()}); } }
        if request.method==Method::Options { return Ok((204,BTreeMap::new())); }
        if request.method==Method::Post {
            if !self.authorized(request) { return Err(ApiError{status:401,message:"unauthorized".into()}); }
            if !self.take_token(path) { return Err(ApiError{status:429,message:"too many requests".into()}); }
        }
        match (request.method,path) {
            (Method::Get,"/status") => Ok((200,self.aggregate_status())),
            (Method::Get,"/health") => Ok((200,self.deep_health())),
            (Method::Get,"/regime") => self.call("regime","getContext",&request.body),
            (Method::Get,"/intelligence") => self.call("intelligence","getSkyeStatus",&request.body),
            (Method::Get,"/consciousness") => self.call("consciousness","getSkyeStatus",&request.body),
            (Method::Get,"/oracle/status") => self.call("priceOracle","getSkyeStatus",&request.body),
            (Method::Get,"/gate/stats") => self.call("gate","getStats",&request.body),
            (Method::Get,"/risk/status") => self.risk_status(),
            (Method::Get,"/transmission") => self.call("transmission","getSkyeStatus",&request.body),
            (Method::Get,"/ssf/state") => self.call("ssf","getState",&request.body),
            (Method::Get,"/ssf/confidence") => self.call("ssf","getFilteredConfidence",&request.body),
            (Method::Get,"/positions") => self.call("positionMonitor","getAll",&request.body),
            (Method::Get,"/adversary") => self.call("adversary","getStats",&request.body),
            (Method::Get,"/metrics/snapshot") => self.call("metricsEngine","getSnapshot",&request.body),
            (Method::Post,"/assess") => { require(&request.body,&["type","chain"])?;self.call("consciousness","assess",&request.body) },
            (Method::Post,"/oracle/price") => { require(&request.body,&["symbol"])?;self.call("priceOracle","getFairValue",&request.body) },
            (Method::Post,"/oracle/lock") => { require(&request.body,&["symbol"])?;self.call("priceOracle","triggerManualLock",&request.body) },
            (Method::Post,"/oracle/unlock") => self.call("priceOracle","approveDegradation",&request.body),
            (Method::Post,"/gate/halt") => self.call("gate","halt",&request.body),
            (Method::Post,"/gate/resume") => self.call("gate","resume",&request.body),
            (Method::Post,"/ssf/step") => self.call("ssf","step",&request.body),
            (Method::Post,"/api/backtest/run") => self.call("backtestHarness","run",&request.body),
            (Method::Post,"/api/agent/mission") => self.call("agent","executeMission",&request.body),
            (Method::Post,"/api/agent/explore") => self.call("exploration","executeReadOnly",&request.body),
            (Method::Post,"/api/evolution/propose") => self.call("evolution","propose",&request.body),
            _ => Err(ApiError{status:404,message:"not found".into()}),
        }
    }

    fn call(&self,module:&str,operation:&str,body:&BTreeMap<String,Value>)
        -> Result<(u16,BTreeMap<String,Value>),ApiError> {
        let target=self.state.lock().map_err(|_|internal("API lock poisoned"))?
            .modules.get(module).cloned().ok_or_else(||ApiError{status:503,message:format!("{module} not available")})?;
        Ok((200,target.invoke(operation,body,self.policy.action_timeout)?))
    }
    fn aggregate_status(&self)->BTreeMap<String,Value>{
        let modules=self.state.lock().unwrap().modules.clone();let mut statuses=BTreeMap::new();let mut healthy=true;
        for(key,module)in modules{if let Ok(status)=module.status(){if matches!(status.get("healthy"),Some(Value::Bool(false))){healthy=false;}statuses.insert(key,Value::Object(status));}}
        BTreeMap::from([("status".into(),Value::Text(if healthy{"ok"}else{"degraded"}.into())),("ts".into(),Value::Integer(i128::from(wall()))),("modules".into(),Value::Object(statuses))])
    }
    fn deep_health(&self)->BTreeMap<String,Value>{let modules=self.state.lock().unwrap().modules.clone();let mut checks=BTreeMap::new();let mut all=true;for(key,module)in modules{let ok=module.health_check().unwrap_or(false);all&=ok;checks.insert(key,Value::Bool(ok));}BTreeMap::from([("status".into(),Value::Text(if all{"ok"}else{"degraded"}.into())),("uptimeMs".into(),Value::Integer(i128::from(ms(self.started.elapsed())))),("clock".into(),Value::Integer(i128::from(wall()))),("checks".into(),Value::Object(checks))])}
    fn risk_status(&self)->Result<(u16,BTreeMap<String,Value>),ApiError>{let mut out=BTreeMap::new();for(key,module_name)in [("engine","riskEngine"),("conductor","riskConductor")]{let value=self.state.lock().unwrap().modules.get(module_name).cloned().and_then(|m|m.status().ok()).map(Value::Object).unwrap_or(Value::Object(BTreeMap::new()));out.insert(key.into(),value);}Ok((200,out))}
    fn authorized(&self,request:&Request)->bool{match &self.policy.api_key{None=>true,Some(key)=>request.authorization.as_deref()==Some(&format!("Bearer {key}"))}}
    fn take_token(&self,endpoint:&str)->bool{let mut s=self.state.lock().unwrap();let cap=u64::from(self.policy.post_requests_per_second)*1000;let now=Instant::now();let e=s.buckets.entry(endpoint.into()).or_insert(Bucket{tokens_milli:cap,last_refill:now});let elapsed=now.duration_since(e.last_refill).as_millis()as u64;e.tokens_milli=e.tokens_milli.saturating_add(elapsed*u64::from(self.policy.post_requests_per_second)).min(cap);e.last_refill=now;if e.tokens_milli<1000{return false}e.tokens_milli-=1000;true}
    fn response(&self,status:u16,body:BTreeMap<String,Value>,id:&str)->Response{let mut headers=self.headers(id);headers.insert("Content-Type".into(),"application/json".into());Response{status,headers,body}}
    fn error_response(&self,status:u16,message:&str,id:&str)->Response{self.response(status,BTreeMap::from([("error".into(),Value::Text(message.into())),("correlationId".into(),Value::Text(id.into()))]),id)}
    fn headers(&self,id:&str)->BTreeMap<String,String>{BTreeMap::from([("Access-Control-Allow-Origin".into(),self.policy.cors_origin.clone()),("Access-Control-Allow-Methods".into(),"GET, POST, OPTIONS".into()),("Access-Control-Allow-Headers".into(),"Content-Type, Authorization, X-Correlation-Id".into()),("X-Content-Type-Options".into(),"nosniff".into()),("X-Correlation-Id".into(),id.into()),("Vary".into(),"Origin".into())])}
    pub fn get_skye_status(&self)->ApiStatus{let s=self.state.lock().unwrap();ApiStatus{component:NAME,version:VERSION,running:s.running,shutting_down:s.shutting_down,registered_modules:s.modules.keys().cloned().collect(),total_requests:s.total_requests,errors:s.errors,uptime_ms:ms(self.started.elapsed()),wall_ms:wall()}}
    pub fn stop_api(&self)->Result<(),ApiError>{let mut s=self.state.lock().map_err(|_|internal("API lock poisoned"))?;if s.shutting_down{return Ok(())}s.shutting_down=true;s.running=false;s.buckets.clear();drop(s);self.journal.append(&JournalEvent::Stopped{wall_ms:wall(),mono_ms:ms(self.started.elapsed())})}
}
fn require(body:&BTreeMap<String,Value>,fields:&[&str])->Result<(),ApiError>{let missing=fields.iter().filter(|f|!body.contains_key(**f)||matches!(body.get(**f),Some(Value::Null))).cloned().collect::<Vec<_>>();if missing.is_empty(){Ok(())}else{Err(ApiError{status:422,message:format!("missing fields: {}",missing.join(", "))})}}
fn internal(message:&str)->ApiError{ApiError{status:500,message:message.into()}}fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn us(d:Duration)->u64{d.as_micros().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}
