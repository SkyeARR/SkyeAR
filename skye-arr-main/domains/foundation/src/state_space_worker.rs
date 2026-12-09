//! Runtime-neutral linear state-space estimator worker.
//!
//! Performs Kalman prediction and Joseph-form covariance updates behind typed input
//! and output structures. Thread signaling, shared-memory layout, and telemetry
//! transport belong to adapters. Numerical uncertainty fails closed.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "2.0-rust";

#[derive(Clone, Debug)]
pub struct WorkerPolicy {
    pub innovation_history_capacity: usize,
    pub covariance_history_capacity: usize,
    pub confidence_history_capacity: usize,
    pub convergence_trace_threshold: f64,
    pub decomposition_epsilon: f64,
    pub maximum_dimension: usize,
}
impl Default for WorkerPolicy {
    fn default() -> Self {
        Self { innovation_history_capacity: 256,
            covariance_history_capacity: 256,
            confidence_history_capacity: 256,
            convergence_trace_threshold: 0.5,
            decomposition_epsilon: 1.0e-12,
            maximum_dimension: 128 }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerStatus { Idle, Computing, Done, Failed, ShuttingDown }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateReadiness { Ready, Error }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind { InvalidInput, Dimension, Singular, NonFinite, ShuttingDown, Poisoned }
#[derive(Clone, Debug)]
pub struct WorkerError { pub kind: ErrorKind, pub message: String }
impl WorkerError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: bounded(message.into(), 512) }
    }
}
impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for WorkerError {}

#[derive(Clone, Debug)]
pub struct Matrix { rows: usize, cols: usize, data: Vec<f64> }
impl Matrix {
    pub fn new(rows: usize, cols: usize, data: Vec<f64>) -> Result<Self, WorkerError> {
        if rows == 0 || cols == 0 || data.len() != rows.saturating_mul(cols)
            || data.iter().any(|value| !value.is_finite()) {
            return Err(WorkerError::new(ErrorKind::InvalidInput, "invalid matrix"));
        }
        Ok(Self { rows, cols, data })
    }
    pub fn identity(size: usize) -> Self {
        let mut value = Self { rows: size, cols: size, data: vec![0.0; size * size] };
        for index in 0..size { value[(index, index)] = 1.0; }
        value
    }
    pub fn rows(&self) -> usize { self.rows }
    pub fn cols(&self) -> usize { self.cols }
    fn transpose(&self) -> Self {
        let mut out = vec![0.0; self.data.len()];
        for row in 0..self.rows { for col in 0..self.cols {
            out[col * self.rows + row] = self[(row, col)];
        }}
        Self { rows: self.cols, cols: self.rows, data: out }
    }
    fn multiply(&self, rhs: &Self) -> Result<Self, WorkerError> {
        if self.cols != rhs.rows { return Err(WorkerError::new(ErrorKind::Dimension, "matrix multiply mismatch")); }
        let mut out = vec![0.0; self.rows * rhs.cols];
        for row in 0..self.rows { for col in 0..rhs.cols { let mut sum = 0.0;
            for k in 0..self.cols { sum += self[(row, k)] * rhs[(k, col)]; }
            if !sum.is_finite() { return Err(WorkerError::new(ErrorKind::NonFinite, "matrix multiply produced non-finite value")); }
            out[row * rhs.cols + col] = sum;
        }}
        Ok(Self { rows: self.rows, cols: rhs.cols, data: out })
    }
    fn add(&self, rhs: &Self) -> Result<Self, WorkerError> { self.combine(rhs, 1.0) }
    fn subtract(&self, rhs: &Self) -> Result<Self, WorkerError> { self.combine(rhs, -1.0) }
    fn combine(&self, rhs: &Self, sign: f64) -> Result<Self, WorkerError> {
        if self.rows != rhs.rows || self.cols != rhs.cols { return Err(WorkerError::new(ErrorKind::Dimension, "matrix shape mismatch")); }
        let data: Vec<f64> = self.data.iter().zip(&rhs.data).map(|(a,b)| a + sign*b).collect();
        if data.iter().any(|value| !value.is_finite()) { return Err(WorkerError::new(ErrorKind::NonFinite, "matrix operation produced non-finite value")); }
        Ok(Self { rows: self.rows, cols: self.cols, data })
    }
    fn trace(&self) -> Result<f64, WorkerError> {
        if self.rows != self.cols { return Err(WorkerError::new(ErrorKind::Dimension, "trace requires square matrix")); }
        Ok((0..self.rows).map(|index| self[(index,index)]).sum())
    }
}
impl std::ops::Index<(usize,usize)> for Matrix { type Output=f64; fn index(&self, i:(usize,usize))->&Self::Output{&self.data[i.0*self.cols+i.1]} }
impl std::ops::IndexMut<(usize,usize)> for Matrix { fn index_mut(&mut self,i:(usize,usize))->&mut Self::Output{&mut self.data[i.0*self.cols+i.1]} }

#[derive(Clone, Debug)]
pub struct Model { pub a: Matrix, pub b: Matrix, pub c: Matrix, pub d: Matrix, pub q: Matrix, pub r: Matrix }
#[derive(Clone, Debug)]
pub struct FilterState { pub estimate: Vec<f64>, pub covariance: Matrix }
#[derive(Clone, Debug)]
pub struct TickInput { pub tick_id: u64, pub control: Vec<f64>, pub observation: Vec<f64>, pub wall_ms: u64 }
#[derive(Clone, Debug)]
pub struct TickOutput {
    pub tick_id: u64, pub prior_estimate: Vec<f64>, pub prior_covariance: Matrix,
    pub posterior: FilterState, pub innovation_norm: f64, pub covariance_trace: f64,
    pub filtered_confidence: f64, pub converged: bool, pub readiness: StateReadiness,
    pub status: WorkerStatus, pub latency_micros: u64, pub wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct WorkerTelemetry { pub innovation: VecDeque<(u64,f64)>, pub covariance_trace: VecDeque<(u64,f64)>, pub confidence: VecDeque<(u64,f64)> }
#[derive(Clone, Debug)]
pub struct WorkerSnapshot { pub state: FilterState, pub status: WorkerStatus, pub readiness: StateReadiness, pub last_tick_wall_ms: Option<u64>, pub telemetry: WorkerTelemetry }

struct Inner { state: FilterState, status: WorkerStatus, readiness: StateReadiness, last_tick_wall_ms: Option<u64>, telemetry: WorkerTelemetry, shutting_down: bool }
pub struct StateSpaceWorker { model: Model, policy: WorkerPolicy, inner: Mutex<Inner>, started: Instant }
impl StateSpaceWorker {
    pub fn new(model: Model, initial: FilterState, policy: WorkerPolicy) -> Result<Self, WorkerError> {
        validate_model(&model, &initial, &policy)?;
        Ok(Self { model, policy, inner: Mutex::new(Inner { state: initial,
            status: WorkerStatus::Idle, readiness: StateReadiness::Ready,
            last_tick_wall_ms: None, telemetry: WorkerTelemetry { innovation: VecDeque::new(), covariance_trace: VecDeque::new(), confidence: VecDeque::new() }, shutting_down: false }), started: Instant::now() })
    }
    pub fn process_tick(&self, input: &TickInput) -> Result<TickOutput, WorkerError> {
        let started = Instant::now();
        let mut inner = self.inner.lock().map_err(poison)?;
        if inner.shutting_down { return Err(WorkerError::new(ErrorKind::ShuttingDown, "worker is shut down")); }
        inner.status = WorkerStatus::Computing;
        let result = self.compute(&inner.state, input, started);
        match result {
            Ok(output) => { inner.state = output.posterior.clone(); inner.status = WorkerStatus::Done; inner.readiness = StateReadiness::Ready; inner.last_tick_wall_ms = Some(output.wall_ms);
                push(&mut inner.telemetry.innovation,(input.tick_id,output.innovation_norm),self.policy.innovation_history_capacity);
                push(&mut inner.telemetry.covariance_trace,(input.tick_id,output.covariance_trace),self.policy.covariance_history_capacity);
                push(&mut inner.telemetry.confidence,(input.tick_id,output.filtered_confidence),self.policy.confidence_history_capacity); Ok(output) }
            Err(error) => { inner.status = WorkerStatus::Failed; inner.readiness = StateReadiness::Error; Err(error) }
        }
    }
    fn compute(&self, state: &FilterState, input: &TickInput, started: Instant) -> Result<TickOutput, WorkerError> {
        if input.control.len()!=self.model.b.cols || input.observation.len()!=self.model.c.rows || input.control.iter().chain(&input.observation).any(|v|!v.is_finite()) { return Err(WorkerError::new(ErrorKind::InvalidInput,"invalid tick vectors")); }
        let x=column(&state.estimate)?; let u=column(&input.control)?; let y=column(&input.observation)?;
        let x_pred=self.model.a.multiply(&x)?.add(&self.model.b.multiply(&u)?)?;
        let p_pred=self.model.a.multiply(&state.covariance)?.multiply(&self.model.a.transpose())?.add(&self.model.q)?;
        let innovation=y.subtract(&self.model.c.multiply(&x_pred)?)?.subtract(&self.model.d.multiply(&u)?)?;
        let s=self.model.c.multiply(&p_pred)?.multiply(&self.model.c.transpose())?.add(&self.model.r)?;
        let s_inv=invert(&s,self.policy.decomposition_epsilon)?;
        let gain=p_pred.multiply(&self.model.c.transpose())?.multiply(&s_inv)?;
        let posterior_x=x_pred.add(&gain.multiply(&innovation)?)?;
        let identity=Matrix::identity(p_pred.rows);
        let ikc=identity.subtract(&gain.multiply(&self.model.c)?)?;
        let posterior_p=ikc.multiply(&p_pred)?.multiply(&ikc.transpose())?.add(&gain.multiply(&self.model.r)?.multiply(&gain.transpose())?)?;
        let trace=posterior_p.trace()?; if !trace.is_finite()||trace<0.0{return Err(WorkerError::new(ErrorKind::NonFinite,"invalid covariance trace"));}
        let estimate=posterior_x.data.clone(); let confidence=confidence(&estimate); let innovation_norm=innovation.data.iter().map(|v|v*v).sum::<f64>().sqrt();
        Ok(TickOutput{tick_id:input.tick_id,prior_estimate:x_pred.data,prior_covariance:p_pred,posterior:FilterState{estimate,covariance:posterior_p},innovation_norm,covariance_trace:trace,filtered_confidence:confidence,converged:trace<self.policy.convergence_trace_threshold,readiness:StateReadiness::Ready,status:WorkerStatus::Done,latency_micros:micros(started.elapsed()),wall_ms:wall_ms()})
    }
    pub fn reset(&self)->Result<(),WorkerError>{let mut inner=self.inner.lock().map_err(poison)?;if inner.shutting_down{return Err(WorkerError::new(ErrorKind::ShuttingDown,"worker is shut down"));}inner.state.estimate.fill(0.0);inner.state.covariance=Matrix::identity(inner.state.estimate.len());inner.telemetry.innovation.clear();inner.telemetry.covariance_trace.clear();inner.telemetry.confidence.clear();inner.status=WorkerStatus::Idle;inner.readiness=StateReadiness::Ready;inner.last_tick_wall_ms=Some(wall_ms());Ok(())}
    pub fn snapshot(&self)->WorkerSnapshot{let inner=self.inner.lock().unwrap_or_else(|e|e.into_inner());WorkerSnapshot{state:inner.state.clone(),status:inner.status,readiness:inner.readiness,last_tick_wall_ms:inner.last_tick_wall_ms,telemetry:inner.telemetry.clone()}}
    pub fn flush(&self)->Result<(),WorkerError>{let mut inner=self.inner.lock().map_err(poison)?;inner.shutting_down=true;inner.status=WorkerStatus::ShuttingDown;Ok(())}
    pub fn uptime_ms(&self)->u64{millis(self.started.elapsed())}
}

fn validate_model(m:&Model,s:&FilterState,p:&WorkerPolicy)->Result<(),WorkerError>{let n=s.estimate.len();if n==0||n>p.maximum_dimension||s.covariance.rows!=n||s.covariance.cols!=n||m.a.rows!=n||m.a.cols!=n||m.b.rows!=n||m.c.cols!=n||m.q.rows!=n||m.q.cols!=n||m.d.rows!=m.c.rows||m.d.cols!=m.b.cols||m.r.rows!=m.c.rows||m.r.cols!=m.c.rows{return Err(WorkerError::new(ErrorKind::Dimension,"inconsistent model dimensions"));}Ok(())}
fn column(v:&[f64])->Result<Matrix,WorkerError>{Matrix::new(v.len(),1,v.to_vec())}
fn invert(a:&Matrix,eps:f64)->Result<Matrix,WorkerError>{if a.rows!=a.cols{return Err(WorkerError::new(ErrorKind::Dimension,"inverse requires square matrix"));}let n=a.rows;let mut aug=vec![vec![0.0;2*n];n];for r in 0..n{for c in 0..n{aug[r][c]=a[(r,c)];}aug[r][n+r]=1.0;}for c in 0..n{let mut pivot=c;for r in c+1..n{if aug[r][c].abs()>aug[pivot][c].abs(){pivot=r;}}if aug[pivot][c].abs()<=eps{return Err(WorkerError::new(ErrorKind::Singular,"innovation covariance is singular"));}aug.swap(c,pivot);let divisor=aug[c][c];for j in 0..2*n{aug[c][j]/=divisor;}for r in 0..n{if r==c{continue;}let factor=aug[r][c];for j in 0..2*n{aug[r][j]-=factor*aug[c][j];}}}let mut data=vec![0.0;n*n];for r in 0..n{for c in 0..n{data[r*n+c]=aug[r][n+c];}}Matrix::new(n,n,data)}
fn confidence(x:&[f64])->f64{let a=x.get(1).copied().unwrap_or(0.0);let b=x.get(4).copied().unwrap_or(0.0);let c=x.get(3).copied().unwrap_or(0.0);(0.4*(a+0.5).max(0.0)+0.3*b.max(0.0)+0.3*c.max(0.0)).clamp(0.0,1.0)}
fn push<T>(q:&mut VecDeque<T>,v:T,cap:usize){q.push_back(v);while q.len()>cap{q.pop_front();}}
fn bounded(mut value:String,max:usize)->String{if value.len()<=max{return value;}let mut end=max;while !value.is_char_boundary(end){end=end.saturating_sub(1);}value.truncate(end);value}
fn poison<T>(_:std::sync::PoisonError<T>)->WorkerError{WorkerError::new(ErrorKind::Poisoned,"state-space worker lock poisoned")}
fn millis(d:Duration)->u64{u64::try_from(d.as_millis()).unwrap_or(u64::MAX)}fn micros(d:Duration)->u64{u64::try_from(d.as_micros()).unwrap_or(u64::MAX)}fn wall_ms()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)}
