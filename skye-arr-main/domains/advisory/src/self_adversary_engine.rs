//! Deterministic, chain-neutral self-adversary engine.
//!
//! Simulates seeded attack scenarios for each proposed trade, gates on survival,
//! journals learned defenses before applying them, and keeps bounded history/rules.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = "3.0-rust";
pub const PPM_SCALE: u32 = 1_000_000;

#[derive(Clone, Debug)]
pub struct AdversaryPolicy {
    pub simulations_per_trade: usize,
    pub minimum_survival_ppm: u32,
    pub maximum_attack_history: usize,
    pub maximum_persisted_rules: usize,
    pub learning_cooldown: Duration,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
}
impl Default for AdversaryPolicy {
    fn default() -> Self {
        Self { simulations_per_trade: 8, minimum_survival_ppm: 550_000,
            maximum_attack_history: 500, maximum_persisted_rules: 30,
            learning_cooldown: Duration::from_secs(12),
            journal_timeout: Duration::from_secs(2), max_identifier_len: 256 }
    }
}
impl AdversaryPolicy {
    fn validate(mut self) -> Result<Self, AdversaryError> {
        if self.simulations_per_trade == 0 || self.minimum_survival_ppm > PPM_SCALE
            || self.maximum_attack_history == 0 || self.maximum_persisted_rules == 0
            || self.learning_cooldown.is_zero() || self.journal_timeout.is_zero() {
            return Err(AdversaryError::invalid("invalid self-adversary policy"));
        }
        self.simulations_per_trade = self.simulations_per_trade.clamp(1, 10_000);
        self.maximum_attack_history = self.maximum_attack_history.clamp(1, 1_000_000);
        self.maximum_persisted_rules = self.maximum_persisted_rules.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum AttackType { Sandwich, FrontRun, BackRun, LiquidityWithdraw, PriceSpoof }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind { InvalidInput, Persistence, Arithmetic, ShuttingDown, Poisoned }
#[derive(Clone, Debug)]
pub struct AdversaryError { pub kind: ErrorKind, pub message: String }
impl AdversaryError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: bounded(message.into(), 512) }
    }
    fn invalid(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message) }
}
impl fmt::Display for AdversaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for AdversaryError {}

#[derive(Clone, Debug)]
pub struct ProposedTrade {
    pub asset_identifier: String,
    pub action: String,
    pub size_multiplier_ppm: u32,
    pub age_seconds: u64,
    pub market_cap_atomic: Option<u128>,
    pub slippage_bps: u16,
    pub delay_ms: u64,
    pub seed_material: u64,
}
#[derive(Clone, Debug)]
pub struct AttackResult {
    pub attack_type: AttackType,
    pub success: bool,
    pub severity_ppm: u32,
    pub seed: u64,
    pub duration_micros: u64,
    pub wall_ms: u64,
}
#[derive(Clone, Debug)]
pub enum Mitigation {
    ReduceSize { factor_ppm: u32 },
    AddDelay { milliseconds: u64 },
    IncreaseSlippageBuffer { basis_points: u16 },
    RequireHigherMarketCap,
    RequireMultiSourcePrice,
}
#[derive(Clone, Debug)]
pub struct DefensiveRule {
    pub attack_type: AttackType,
    pub asset_prefix: String,
    pub mitigation: Mitigation,
    pub confidence_ppm: u32,
    pub first_seen_wall_ms: u64,
}
#[derive(Clone, Debug)]
pub struct Defense {
    pub attack_type: AttackType,
    pub severity_ppm: u32,
    pub adjustment: Mitigation,
}
#[derive(Clone, Debug)]
pub struct AnalysisResult {
    pub should_proceed: bool,
    pub survival_rate_ppm: u32,
    pub defenses: Vec<Defense>,
    pub attack_count: usize,
    pub successful_attacks: usize,
    pub narrative: String,
    pub analysis_micros: u64,
}
#[derive(Clone, Debug)]
pub struct AdjustedTrade {
    pub size_multiplier_ppm: u32,
    pub slippage_bps: u16,
    pub delay_ms: u64,
}

pub trait RuleStore: Send + Sync + 'static {
    fn load(&self, limit: usize, timeout: Duration)
        -> Result<Vec<(String, DefensiveRule)>, AdversaryError>;
    fn save_atomic(&self, rules: &[(String, DefensiveRule)], timeout: Duration)
        -> Result<(), AdversaryError>;
}
#[derive(Clone, Debug)]
pub enum JournalEvent {
    Initialized { rehydrated_rules: usize, init_micros: u64, wall_ms: u64, mono_ms: u64 },
    AnalysisCompleted { asset_identifier: String, result: AnalysisResult,
        wall_ms: u64, mono_ms: u64 },
    RulesLearned { rules: Vec<(String, DefensiveRule)>, total_rules: usize,
        wall_ms: u64, mono_ms: u64 },
    Flushed { stats: AdversaryStats, wall_ms: u64, mono_ms: u64 },
}
pub trait Journal: Send + Sync + 'static {
    fn append(&self, event: &JournalEvent, timeout: Duration)
        -> Result<(), AdversaryError>;
}
#[derive(Clone, Debug, Default)]
pub struct AdversaryStats {
    pub total_attacks: u64,
    pub successful_attacks: u64,
    pub attack_success_rate_ppm: u32,
    pub learned_rules: usize,
    pub history_size: usize,
}
#[derive(Clone, Debug)]
pub struct AdversaryStatus {
    pub component: &'static str,
    pub version: &'static str,
    pub initialized: bool,
    pub healthy: bool,
    pub shutting_down: bool,
    pub analyzing: bool,
    pub stats: AdversaryStats,
    pub uptime_ms: u64,
    pub wall_ms: u64,
}

struct State {
    history: VecDeque<AttackResult>,
    rules: HashMap<String, DefensiveRule>,
    total_attacks: u64,
    successful_attacks: u64,
    seed_counter: u64,
    last_learning: Option<Instant>,
    initialized: bool,
    analyzing: bool,
    shutting_down: bool,
    flush_in_progress: bool,
    flush_result: Option<Result<(), AdversaryError>>,
}

pub struct SelfAdversaryEngine {
    store: Arc<dyn RuleStore>,
    journal: Arc<dyn Journal>,
    policy: AdversaryPolicy,
    state: Mutex<State>,
    state_cv: Condvar,
    flush_cv: Condvar,
    started: Instant,
}
impl SelfAdversaryEngine {
    pub fn new(store: Arc<dyn RuleStore>, journal: Arc<dyn Journal>,
        policy: AdversaryPolicy) -> Result<Self, AdversaryError> {
        let policy = policy.validate()?;
        let started = Instant::now();
        let loaded = store.load(policy.maximum_persisted_rules, policy.journal_timeout)
            .unwrap_or_default();
        let engine = Self { store, journal, policy: policy.clone(),
            state: Mutex::new(State { history: VecDeque::with_capacity(policy.maximum_attack_history),
                rules: loaded.into_iter().collect(), total_attacks: 0,
                successful_attacks: 0, seed_counter: 0, last_learning: None,
                initialized: true, analyzing: false, shutting_down: false,
                flush_in_progress: false, flush_result: None }),
            state_cv: Condvar::new(), flush_cv: Condvar::new(), started };
        let count = engine.state.lock().map_err(poison)?.rules.len();
        engine.journal.append(&JournalEvent::Initialized { rehydrated_rules: count,
            init_micros: micros(started.elapsed()), wall_ms: unix_ms(),
            mono_ms: millis(started.elapsed()) }, engine.policy.journal_timeout)?;
        Ok(engine)
    }

    pub fn analyze_trade(&self, trade: &ProposedTrade) -> AnalysisResult {
        let started = Instant::now();
        if validate_trade(trade, &self.policy).is_err() {
            return fail_closed("invalid trade input", started.elapsed());
        }
        {
            let mut state = match self.state.lock() { Ok(value) => value, Err(_) => {
                return fail_closed("adversary state unavailable", started.elapsed()) } };
            if state.shutting_down || state.analyzing {
                return fail_closed("adversary unavailable", started.elapsed());
            }
            state.analyzing = true;
        }
        let _guard = AnalysisGuard { state: &self.state, cv: &self.state_cv };
        match self.analyze_inner(trade, started) {
            Ok(value) => value,
            Err(error) => fail_closed(&error.to_string(), started.elapsed()),
        }
    }

    fn analyze_inner(&self, trade: &ProposedTrade, started: Instant)
        -> Result<AnalysisResult, AdversaryError> {
        let attack_types = [AttackType::Sandwich, AttackType::FrontRun,
            AttackType::BackRun, AttackType::LiquidityWithdraw, AttackType::PriceSpoof];
        let mut attacks = Vec::with_capacity(self.policy.simulations_per_trade);
        let mut state = self.state.lock().map_err(poison)?;
        for index in 0..self.policy.simulations_per_trade {
            state.seed_counter = state.seed_counter.saturating_add(1);
            let seed = deterministic_seed(trade.seed_material, state.seed_counter,
                index as u64, &trade.asset_identifier);
            let result = simulate_attack(trade, attack_types[index % attack_types.len()], seed);
            if result.success { state.successful_attacks = state.successful_attacks.saturating_add(1); }
            state.total_attacks = state.total_attacks.saturating_add(1);
            state.history.push_back(result.clone());
            while state.history.len() > self.policy.maximum_attack_history { state.history.pop_front(); }
            attacks.push(result);
        }
        let successful: Vec<_> = attacks.iter().filter(|value| value.success).cloned().collect();
        let survival = ((attacks.len() - successful.len()) as u128)
            .saturating_mul(PPM_SCALE as u128) / attacks.len() as u128;
        let survival = u32::try_from(survival).unwrap_or(PPM_SCALE);
        let defenses = generate_defenses(&successful);
        let should_learn = state.last_learning.map(|time| time.elapsed() >= self.policy.learning_cooldown)
            .unwrap_or(true) && !successful.is_empty();
        drop(state);
        if should_learn { self.learn(&successful)?; }
        let result = AnalysisResult { should_proceed: survival >= self.policy.minimum_survival_ppm,
            survival_rate_ppm: survival, defenses, attack_count: attacks.len(),
            successful_attacks: successful.len(),
            narrative: if survival >= self.policy.minimum_survival_ppm {
                format!("trade survived {survival} PPM of adversarial scenarios")
            } else {
                format!("trade failed {}/{} adversarial scenarios", successful.len(), attacks.len())
            }, analysis_micros: micros(started.elapsed()) };
        self.journal.append(&JournalEvent::AnalysisCompleted {
            asset_identifier: trade.asset_identifier.clone(), result: result.clone(),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
            self.policy.journal_timeout)?;
        Ok(result)
    }

    fn learn(&self, successful: &[AttackResult]) -> Result<(), AdversaryError> {
        let mut state = self.state.lock().map_err(poison)?;
        let mut staged = Vec::new();
        for attack in successful {
            let prefix = format!("seed{:08x}", attack.seed as u32);
            let key = format!("{:?}_{prefix}", attack.attack_type);
            if !state.rules.contains_key(&key) {
                staged.push((key, DefensiveRule { attack_type: attack.attack_type,
                    asset_prefix: prefix, mitigation: mitigation(attack.attack_type),
                    confidence_ppm: 650_000, first_seen_wall_ms: unix_ms() }));
            }
        }
        if staged.is_empty() { state.last_learning = Some(Instant::now()); return Ok(()); }
        let mut projected = state.rules.clone();
        for (key, rule) in &staged { projected.insert(key.clone(), rule.clone()); }
        let mut snapshot: Vec<_> = projected.into_iter().collect();
        snapshot.sort_by(|left,right| right.1.confidence_ppm.cmp(&left.1.confidence_ppm));
        snapshot.truncate(self.policy.maximum_persisted_rules);
        drop(state);
        // Zero-loss learning: journal and persist before applying rules in memory.
        self.journal.append(&JournalEvent::RulesLearned { rules: snapshot.clone(),
            total_rules: snapshot.len(), wall_ms: unix_ms(),
            mono_ms: millis(self.started.elapsed()) }, self.policy.journal_timeout)?;
        self.store.save_atomic(&snapshot, self.policy.journal_timeout)?;
        let mut state = self.state.lock().map_err(poison)?;
        for (key, rule) in snapshot { state.rules.insert(key, rule); }
        state.last_learning = Some(Instant::now());
        Ok(())
    }

    pub fn defensive_adjustment(&self, trade: &ProposedTrade) -> AdjustedTrade {
        let mut adjusted = AdjustedTrade { size_multiplier_ppm: trade.size_multiplier_ppm,
            slippage_bps: trade.slippage_bps, delay_ms: trade.delay_ms };
        if let Ok(state) = self.state.lock() {
            for rule in state.rules.values() {
                match rule.mitigation {
                    Mitigation::ReduceSize { factor_ppm } => {
                        adjusted.size_multiplier_ppm = ((u128::from(adjusted.size_multiplier_ppm)
                            * u128::from(factor_ppm)) / u128::from(PPM_SCALE)) as u32;
                    }
                    Mitigation::AddDelay { milliseconds } => {
                        adjusted.delay_ms = adjusted.delay_ms.saturating_add(milliseconds);
                    }
                    Mitigation::IncreaseSlippageBuffer { basis_points } => {
                        adjusted.slippage_bps = adjusted.slippage_bps.saturating_add(basis_points);
                    }
                    _ => {}
                }
            }
        }
        adjusted
    }
    pub fn stats(&self) -> AdversaryStats {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        let rate = if state.total_attacks == 0 { 0 } else {
            ((u128::from(state.successful_attacks) * u128::from(PPM_SCALE))
                / u128::from(state.total_attacks)) as u32 };
        AdversaryStats { total_attacks: state.total_attacks,
            successful_attacks: state.successful_attacks,
            attack_success_rate_ppm: rate, learned_rules: state.rules.len(),
            history_size: state.history.len() }
    }
    pub fn rules(&self) -> BTreeMap<String, DefensiveRule> {
        self.state.lock().map(|state| state.rules.iter()
            .map(|(key,value)|(key.clone(),value.clone())).collect()).unwrap_or_default()
    }
    pub fn status(&self) -> AdversaryStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        AdversaryStatus { component: "SelfAdversaryEngine", version: VERSION,
            initialized: state.initialized,
            healthy: state.initialized && !state.shutting_down,
            shutting_down: state.shutting_down, analyzing: state.analyzing,
            stats: self.stats(), uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    pub fn flush(&self) -> Result<(), AdversaryError> {
        let mut state = self.state.lock().map_err(poison)?;
        if let Some(result) = &state.flush_result { return result.clone(); }
        while state.flush_in_progress {
            state = self.flush_cv.wait(state).map_err(poison)?;
            if let Some(result) = &state.flush_result { return result.clone(); }
        }
        state.shutting_down = true; state.flush_in_progress = true;
        while state.analyzing { state = self.state_cv.wait(state).map_err(poison)?; }
        let mut rules: Vec<_> = state.rules.iter().map(|(k,v)|(k.clone(),v.clone())).collect();
        rules.sort_by(|left,right| right.1.confidence_ppm.cmp(&left.1.confidence_ppm));
        rules.truncate(self.policy.maximum_persisted_rules);
        let stats = self.stats(); drop(state);
        let result = self.store.save_atomic(&rules, self.policy.journal_timeout).and_then(|_| {
            self.journal.append(&JournalEvent::Flushed { stats,
                wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) },
                self.policy.journal_timeout)
        });
        let mut state = self.state.lock().map_err(poison)?;
        state.flush_in_progress = false; state.flush_result = Some(result.clone());
        self.flush_cv.notify_all(); result
    }
}

struct AnalysisGuard<'a> { state: &'a Mutex<State>, cv: &'a Condvar }
impl Drop for AnalysisGuard<'_> {
    fn drop(&mut self) { if let Ok(mut state)=self.state.lock(){state.analyzing=false;self.cv.notify_all();} }
}
fn deterministic_seed(material:u64,counter:u64,index:u64,asset:&str)->u64{
    let mut hash=material^counter.rotate_left(17)^index.rotate_left(33);for byte in asset.bytes(){hash=hash.wrapping_mul(1_099_511_628_211).wrapping_add(u64::from(byte));}hash.max(1)
}
fn simulate_attack(trade:&ProposedTrade,attack_type:AttackType,seed:u64)->AttackResult{
    let started=Instant::now();let mut rng=Lcg::new(seed);let draw=rng.next_ppm();let (success,severity)=match attack_type{
        AttackType::Sandwich=>(trade.size_multiplier_ppm>1_200_000&&draw>450_000,if trade.size_multiplier_ppm>1_200_000&&draw>450_000{850_000}else{350_000}),
        AttackType::FrontRun=>(trade.age_seconds<30&&draw>400_000,if trade.age_seconds<30&&draw>400_000{700_000}else{250_000}),
        AttackType::BackRun=>(draw>600_000,if draw>600_000{500_000}else{200_000}),
        AttackType::LiquidityWithdraw=>{let low=trade.market_cap_atomic.map(|v|v<120_000).unwrap_or(false);(low&&draw>550_000,if low&&draw>550_000{900_000}else{400_000})},
        AttackType::PriceSpoof=>(draw>650_000,if draw>650_000{600_000}else{220_000}),};
    AttackResult{attack_type,success,severity_ppm:severity,seed,duration_micros:micros(started.elapsed()),wall_ms:unix_ms()}
}
fn mitigation(kind:AttackType)->Mitigation{match kind{AttackType::Sandwich=>Mitigation::ReduceSize{factor_ppm:650_000},AttackType::FrontRun=>Mitigation::AddDelay{milliseconds:400},AttackType::BackRun=>Mitigation::IncreaseSlippageBuffer{basis_points:60},AttackType::LiquidityWithdraw=>Mitigation::RequireHigherMarketCap,AttackType::PriceSpoof=>Mitigation::RequireMultiSourcePrice}}
fn generate_defenses(attacks:&[AttackResult])->Vec<Defense>{let mut seen=HashSet::new();let mut out=Vec::new();for attack in attacks{if seen.insert(attack.attack_type){out.push(Defense{attack_type:attack.attack_type,severity_ppm:attack.severity_ppm,adjustment:mitigation(attack.attack_type)});}}out.sort_by(|a,b|b.severity_ppm.cmp(&a.severity_ppm));out}
fn validate_trade(trade:&ProposedTrade,policy:&AdversaryPolicy)->Result<(),AdversaryError>{validated(&trade.asset_identifier,policy.max_identifier_len)?;validated(&trade.action,policy.max_identifier_len)?;if trade.size_multiplier_ppm==0{return Err(AdversaryError::invalid("size multiplier must be positive"));}Ok(())}
fn fail_closed(detail:&str,elapsed:Duration)->AnalysisResult{AnalysisResult{should_proceed:false,survival_rate_ppm:0,defenses:Vec::new(),attack_count:0,successful_attacks:0,narrative:format!("adversary analysis error: {detail}"),analysis_micros:micros(elapsed)}}
struct Lcg{state:u64}impl Lcg{fn new(seed:u64)->Self{Self{state:seed%233_280}}fn next_ppm(&mut self)->u32{self.state=(self.state*9_301+49_297)%233_280;((self.state*u64::from(PPM_SCALE))/233_280)as u32}}
fn validated(value:&str,max:usize)->Result<String,AdversaryError>{let value=value.trim();if value.is_empty()||value.len()>max||value.bytes().any(|b|b.is_ascii_control()){Err(AdversaryError::invalid("identifier is empty, oversized, or contains controls"))}else{Ok(value.into())}}
fn bounded(mut value:String,max:usize)->String{if value.len()<=max{return value;}let mut end=max;while !value.is_char_boundary(end){end=end.saturating_sub(1);}value.truncate(end);value}
fn poison<T>(_:std::sync::PoisonError<T>)->AdversaryError{AdversaryError::new(ErrorKind::Poisoned,"self-adversary lock poisoned")}
fn millis(d:Duration)->u64{u64::try_from(d.as_millis()).unwrap_or(u64::MAX)}fn micros(d:Duration)->u64{u64::try_from(d.as_micros()).unwrap_or(u64::MAX)}fn unix_ms()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0)}
