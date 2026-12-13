//! Hardened Rust rewrite of `PriceOracle.js` v11.0 from `poracle.docx`.
//!
//! Intended behavior
//! -----------------
//! Aggregates bounded price feeds, chooses a principal market, resolves bid/ask
//! based on position side, classifies valuation hierarchy L1-L3, applies a
//! fail-closed lock when valuation quality degrades, serves fresh/stale cached
//! prices, retries transient source failures, uses persistent/static fallbacks,
//! emits rate-limited journal events, and shuts down idempotently.
//!
//! Runtime characteristics
//! -----------------------
//! For S registered sources, principal-market selection and fair-value assembly
//! are O(S). Source requests run concurrently, so wall time is bounded by the
//! slowest source's timeout/retry policy rather than the sum of all latencies.
//! Cache and registry operations are expected O(1). Summary generation is O(N)
//! for N tracked symbols. Memory is O(N + S + C), with all caches bounded.
//!
//! Hardening corrections
//! ---------------------
//! The source treated a transition to a numerically smaller level as degradation,
//! although L1=1, L2=2, L3=3. This rewrite correctly treats `new > previous` as
//! degradation and blocks the triggering request immediately. It also validates
//! symbols/feed values, bounds concurrency and caches, prevents retry storms,
//! uses integer fixed-point prices, separates monotonic lock time from wall time,
//! avoids returning zero for operational failures, and makes shutdown terminal.
//!
//! Posture: get_price admits the principal before a cache fill. A locked symbol does not read the cache. A call with no principal market does not receive a static or persistent fallback. That fallback is not a price. skye does not call this oracle. A price is not a signature.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "11.0-rust";
#[doc = "PRICE SCALE."] pub const PRICE_SCALE: u64 = 1_000_000_000;
#[doc = "OBSERVABLE RATIO SCALE."] pub const OBSERVABLE_RATIO_SCALE: u32 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Oracle Config."] pub struct OracleConfig {
    #[doc = "Cache ttl."] pub cache_ttl: Duration,
    #[doc = "Cache stale."] pub cache_stale: Duration,
    #[doc = "Source timeout."] pub source_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Journal cooldown."] pub journal_cooldown: Duration,
    #[doc = "Max retries."] pub max_retries: u8,
    #[doc = "Retry base."] pub retry_base: Duration,
    #[doc = "Min active volume microusd."] pub min_active_volume_microusd: u128,
    #[doc = "Min spread bps."] pub min_spread_bps: u16,
    #[doc = "Degradation lock ttl."] pub degradation_lock_ttl: Duration,
    #[doc = "Max symbols."] pub max_symbols: usize,
    #[doc = "Max sources."] pub max_sources: usize,
    #[doc = "Max inflight."] pub max_inflight: usize,
    #[doc = "Max symbol len."] pub max_symbol_len: usize,
}
impl Default for OracleConfig {
    fn default() -> Self {
        Self {
            cache_ttl: Duration::from_secs(12), cache_stale: Duration::from_secs(45),
            source_timeout: Duration::from_secs(3), journal_timeout: Duration::from_secs(2),
            journal_cooldown: Duration::from_secs(8), max_retries: 2,
            retry_base: Duration::from_millis(250),
            min_active_volume_microusd: 500_000_000_000, min_spread_bps: 1,
            degradation_lock_ttl: Duration::from_secs(4 * 60 * 60),
            max_symbols: 10_000, max_sources: 64, max_inflight: 128, max_symbol_len: 32,
        }
    }
}
impl OracleConfig {
    fn validate(mut self) -> Result<Self, OracleError> {
        if self.cache_ttl.is_zero() || self.cache_stale < self.cache_ttl {
            return Err(OracleError::config("cache_stale must be >= positive cache_ttl"));
        }
        if self.source_timeout.is_zero() || self.degradation_lock_ttl.is_zero() {
            return Err(OracleError::config("timeouts must be positive"));
        }
        self.max_retries = self.max_retries.min(8);
        self.max_symbols = self.max_symbols.clamp(1, 100_000);
        self.max_sources = self.max_sources.clamp(1, 1_024);
        self.max_inflight = self.max_inflight.clamp(1, 4_096);
        self.max_symbol_len = self.max_symbol_len.clamp(1, 128);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[doc = "Hierarchy Level."] pub enum HierarchyLevel { #[doc = "L1."] L1 = 1, #[doc = "L2."] L2 = 2, #[doc = "L3."] L3 = 3 }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Position Side."] pub enum PositionSide { #[doc = "Long."] Long, #[doc = "Short."] Short, #[doc = "Neutral."] Neutral }
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind {
    #[doc = "Invalid Symbol."] InvalidSymbol, #[doc = "Invalid Feed."] InvalidFeed, #[doc = "Unregistered Symbol."] UnregisteredSymbol, #[doc = "Unavailable."] Unavailable, #[doc = "Timeout."] Timeout,
    #[doc = "Circuit Open."] CircuitOpen, #[doc = "Hierarchy Degradation Lock."] HierarchyDegradationLock, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Capacity."] Capacity, #[doc = "Persistence."] Persistence, #[doc = "Internal."] Internal,
}

#[derive(Clone, Debug)]
#[doc = "Oracle Error."] pub struct OracleError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl OracleError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(char_boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn config(msg: impl Into<String>) -> Self { Self::new(ErrorKind::Internal, msg, false) }
}
impl fmt::Display for OracleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for OracleError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Default)]
#[doc = "Price."] pub struct Price(u128);
impl Price {
    #[doc = "From scaled."] pub fn from_scaled(value: u128) -> Result<Self, OracleError> {
        if value == 0 { return Err(OracleError::new(ErrorKind::InvalidFeed, "price must be positive", false)); }
        Ok(Self(value))
    }
    #[doc = "Scaled."] pub fn scaled(self) -> u128 { self.0 }
}

#[derive(Clone, Debug)]
#[doc = "Feed Quote."] pub struct FeedQuote {
    #[doc = "Source id."] pub source_id: String,
    #[doc = "Price."] pub price: Price,
    #[doc = "Bid."] pub bid: Option<Price>,
    #[doc = "Ask."] pub ask: Option<Price>,
    #[doc = "Volume 24h microusd."] pub volume_24h_microusd: Option<u128>,
    #[doc = "Stale."] pub stale: bool,
    #[doc = "El derived."] pub model_derived: bool,
    #[doc = "Bridge cost."] pub bridge_cost: Option<Price>,
}
impl FeedQuote {
    fn validate(&self) -> Result<(), OracleError> {
        validate_id(&self.source_id, 128)?;
        if let (Some(bid), Some(ask)) = (self.bid, self.ask) {
            if bid.0 > ask.0 { return Err(OracleError::new(ErrorKind::InvalidFeed, "bid exceeds ask", false)); }
        }
        Ok(())
    }
}

#[doc = "Contract for price source."] pub trait PriceSource: Send + Sync + 'static {
    #[doc = "Id."] fn id(&self) -> &str;
    #[doc = "Fetch."] fn fetch(&self, symbol: &str) -> Result<FeedQuote, OracleError>;
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: JournalEvent) -> Result<(), OracleError>;
}
#[doc = "Contract for fallback store."] pub trait FallbackStore: Send + Sync + 'static {
    #[doc = "Load."] fn load(&self, max_entries: usize) -> Result<HashMap<String, Price>, OracleError>;
    #[doc = "Save atomic."] fn save_atomic(&self, values: &HashMap<String, Price>) -> Result<(), OracleError>;
}

#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Price Fetch."] PriceFetch { #[doc = "Symbol."] symbol: String, #[doc = "Price Fetch."] price: Price, #[doc = "Source id."] source_id: String, #[doc = "Level."] level: HierarchyLevel, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Degradation."] Degradation { #[doc = "Symbol."] symbol: String, #[doc = "Previous."] previous: HierarchyLevel, #[doc = "Next."] next: HierarchyLevel, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Flush."] Flush { #[doc = "Symbols."] symbols: usize, #[doc = "Wall ms."] wall_ms: u64 },
}

#[derive(Clone, Debug)]
#[doc = "Fair Value Result."] pub struct FairValueResult {
    #[doc = "Fair value."] pub fair_value: Price,
    #[doc = "Bid."] pub bid: Price,
    #[doc = "Ask."] pub ask: Price,
    #[doc = "Hierarchy level."] pub hierarchy_level: HierarchyLevel,
    #[doc = "Principal market id."] pub principal_market_id: String,
    #[doc = "Observable ratio."] pub observable_ratio: u32,
    #[doc = "Approximate."] pub approximate: bool,
    #[doc = "Symbol."] pub symbol: String,
    #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

#[derive(Clone, Debug)]
#[doc = "Symbol Config."] pub struct SymbolConfig { #[doc = "Source id."] pub source_id: Option<String>, #[doc = "Static fallback."] pub static_fallback: Option<Price> }
#[derive(Clone, Debug)]
#[doc = "Hierarchy Snapshot."] pub struct HierarchySnapshot {
    #[doc = "Symbol."] pub symbol: String, #[doc = "Level."] pub level: HierarchyLevel, #[doc = "Principal market id."] pub principal_market_id: Option<String>,
    #[doc = "Last degradation wall ms."] pub last_degradation_wall_ms: Option<u64>, #[doc = "Degradation approved."] pub degradation_approved: bool, #[doc = "Fail closed."] pub fail_closed: bool,
}
#[derive(Clone, Debug, Default)]
#[doc = "Metrics."] pub struct Metrics {
    #[doc = "Cache hits."] pub cache_hits: u64, #[doc = "Cache stale."] pub cache_stale: u64, #[doc = "Cache misses."] pub cache_misses: u64,
    #[doc = "Fetch success."] pub fetch_success: u64, #[doc = "Fetch failure."] pub fetch_failure: u64, #[doc = "Fallback used."] pub fallback_used: u64,
    #[doc = "Persistent fallback used."] pub persistent_fallback_used: u64, #[doc = "Level1 quotes."] pub level1_quotes: u64, #[doc = "Level2 quotes."] pub level2_quotes: u64,
    #[doc = "Level3 quotes."] pub level3_quotes: u64, #[doc = "Degradations."] pub degradations: u64, #[doc = "Fail closed blocks."] pub fail_closed_blocks: u64,
}
#[derive(Clone, Debug)]
#[doc = "Oracle Status."] pub struct OracleStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Symbols tracked."] pub symbols_tracked: usize, #[doc = "Sources registered."] pub sources_registered: usize, #[doc = "Metrics."] pub metrics: Metrics,
    #[doc = "Uptime ms."] pub uptime_ms: u64, #[doc = "Wall clock ms."] pub wall_clock_ms: u64,
}

struct HierarchyState {
    level: HierarchyLevel,
    principal_market_id: Option<String>,
    last_degradation_wall_ms: Option<u64>,
    approved: bool,
    fail_closed_until: Option<Instant>,
}
impl HierarchyState {
    fn new() -> Self { Self { level: HierarchyLevel::L1, principal_market_id: None,
        last_degradation_wall_ms: None, approved: false, fail_closed_until: None } }
    fn locked(&self, now: Instant) -> bool {
        !self.approved && self.fail_closed_until.map(|until| now < until).unwrap_or(false)
    }
}
struct CacheEntry { price: Price, written: Instant }
struct Cache { map: HashMap<String, CacheEntry>, order: VecDeque<String> }
impl Cache {
    fn new() -> Self { Self { map: HashMap::new(), order: VecDeque::new() } }
    fn set(&mut self, key: String, price: Price, cap: usize) {
        if !self.map.contains_key(&key) { self.order.push_back(key.clone()); }
        self.map.insert(key, CacheEntry { price, written: Instant::now() });
        while self.map.len() > cap { if let Some(old) = self.order.pop_front() { self.map.remove(&old); } }
    }
}
struct Circuit { failures: u8, open_until: Option<Instant> }
struct Flight { result: Mutex<Option<Result<Price, OracleError>>>, ready: Condvar }

#[doc = "Price Oracle."] pub struct PriceOracle<J: Journal, P: FallbackStore> {
    config: OracleConfig,
    journal: Arc<J>, store: Arc<P>, started: Instant,
    registry: RwLock<HashMap<String, SymbolConfig>>,
    fallbacks: RwLock<HashMap<String, Price>>,
    sources: RwLock<Vec<Arc<dyn PriceSource>>>,
    hierarchy: RwLock<HashMap<String, HierarchyState>>,
    cache: Mutex<Cache>, circuits: Mutex<HashMap<String, Circuit>>,
    flights: Mutex<HashMap<String, Arc<Flight>>>,
    last_journal: Mutex<HashMap<String, Instant>>,
    metrics: Mutex<Metrics>, shutting_down: Mutex<bool>, flushed: Mutex<bool>,
}

impl<J: Journal, P: FallbackStore> PriceOracle<J, P> {
    #[doc = "New."] pub fn new(journal: Arc<J>, store: Arc<P>, config: OracleConfig) -> Result<Self, OracleError> {
        let config = config.validate()?;
        let mut fallbacks = store.load(config.max_symbols)?;
        fallbacks.retain(|symbol, _| normalize_symbol(symbol, config.max_symbol_len).is_ok());
        if fallbacks.len() > config.max_symbols { fallbacks.clear(); return Err(OracleError::new(ErrorKind::Capacity, "fallback store exceeds capacity", false)); }
        Ok(Self { config, journal, store, started: Instant::now(), registry: RwLock::new(HashMap::new()),
            fallbacks: RwLock::new(fallbacks), sources: RwLock::new(Vec::new()), hierarchy: RwLock::new(HashMap::new()),
            cache: Mutex::new(Cache::new()), circuits: Mutex::new(HashMap::new()), flights: Mutex::new(HashMap::new()),
            last_journal: Mutex::new(HashMap::new()), metrics: Mutex::new(Metrics::default()),
            shutting_down: Mutex::new(false), flushed: Mutex::new(false) })
    }

    #[doc = "Register source."] pub fn register_source(&self, source: Arc<dyn PriceSource>) -> Result<(), OracleError> {
        self.ensure_running()?;
        validate_id(source.id(), 128)?;
        let mut sources = self.sources.write().map_err(lock_error)?;
        if sources.len() >= self.config.max_sources { return Err(OracleError::new(ErrorKind::Capacity, "source limit reached", false)); }
        if sources.iter().any(|s| s.id() == source.id()) { return Err(OracleError::new(ErrorKind::InvalidFeed, "duplicate source id", false)); }
        self.circuits.lock().map_err(lock_error)?.insert(source.id().to_owned(), Circuit { failures: 0, open_until: None });
        sources.push(source); Ok(())
    }

    #[doc = "Register symbol."] pub fn register_symbol(&self, symbol: &str, config: SymbolConfig) -> Result<(), OracleError> {
        self.ensure_running()?;
        let symbol = normalize_symbol(symbol, self.config.max_symbol_len)?;
        if let Some(ref id) = config.source_id { validate_id(id, 128)?; }
        let mut registry = self.registry.write().map_err(lock_error)?;
        if !registry.contains_key(&symbol) && registry.len() >= self.config.max_symbols {
            return Err(OracleError::new(ErrorKind::Capacity, "symbol limit reached", false));
        }
        registry.insert(symbol.clone(), config);
        self.hierarchy.write().map_err(lock_error)?.entry(symbol).or_insert_with(HierarchyState::new);
        Ok(())
    }

    #[doc = "Approve degradation."] pub fn approve_degradation(&self, symbol: &str) -> Result<bool, OracleError> {
        let symbol = normalize_symbol(symbol, self.config.max_symbol_len)?;
        let mut hierarchy = self.hierarchy.write().map_err(lock_error)?;
        let Some(state) = hierarchy.get_mut(&symbol) else { return Ok(false) };
        state.approved = true; state.fail_closed_until = None; Ok(true)
    }

    #[doc = "Hierarchy state."] pub fn hierarchy_state(&self, symbol: &str) -> Result<Option<HierarchySnapshot>, OracleError> {
        let symbol = normalize_symbol(symbol, self.config.max_symbol_len)?;
        let hierarchy = self.hierarchy.read().map_err(lock_error)?;
        Ok(hierarchy.get(&symbol).map(|s| HierarchySnapshot { symbol, level: s.level,
            principal_market_id: s.principal_market_id.clone(), last_degradation_wall_ms: s.last_degradation_wall_ms,
            degradation_approved: s.approved, fail_closed: s.locked(Instant::now()) }))
    }

    #[doc = "Get fair value."] pub fn get_fair_value(&self, symbol: &str, side: PositionSide) -> Result<FairValueResult, OracleError> {
        self.ensure_running()?;
        let symbol = normalize_symbol(symbol, self.config.max_symbol_len)?;
        self.require_registered(&symbol)?;
        {
            let hierarchy = self.hierarchy.read().map_err(lock_error)?;
            if hierarchy.get(&symbol).map(|s| s.locked(Instant::now())).unwrap_or(false) {
                bump(&self.metrics, |m| m.fail_closed_blocks += 1);
                return Err(OracleError::new(ErrorKind::HierarchyDegradationLock, "valuation hierarchy is locked", false));
            }
        }
        let feeds = self.fetch_all(&symbol);
        let principal = principal_market(&feeds).ok_or_else(|| OracleError::new(ErrorKind::Unavailable, "no valid price feed", true))?;
        let next = classify(principal, self.config.min_active_volume_microusd);
        let previous = self.hierarchy.read().map_err(lock_error)?.get(&symbol).map(|s| s.level).unwrap_or(HierarchyLevel::L1);
        if next > previous {
            let now = Instant::now();
            let wall = unix_ms();
            let mut hierarchy = self.hierarchy.write().map_err(lock_error)?;
            let state = hierarchy.entry(symbol.clone()).or_insert_with(HierarchyState::new);
            state.level = next; state.principal_market_id = Some(principal.source_id.clone());
            state.last_degradation_wall_ms = Some(wall); state.approved = false;
            state.fail_closed_until = Some(now + self.config.degradation_lock_ttl);
            bump(&self.metrics, |m| { m.degradations += 1; m.fail_closed_blocks += 1; });
            self.journal_best_effort(JournalEvent::Degradation { symbol: symbol.clone(), previous, next, wall_ms: wall });
            return Err(OracleError::new(ErrorKind::HierarchyDegradationLock, "hierarchy degradation requires approval", false));
        }
        let (resolved, bid, ask) = resolve_spread(principal, side, self.config.min_spread_bps)?;
        let observable_ratio = observable_ratio(&feeds);
        {
            let mut hierarchy = self.hierarchy.write().map_err(lock_error)?;
            let state = hierarchy.entry(symbol.clone()).or_insert_with(HierarchyState::new);
            state.level = next; state.principal_market_id = Some(principal.source_id.clone());
        }
        bump(&self.metrics, |m| match next { HierarchyLevel::L1 => m.level1_quotes += 1,
            HierarchyLevel::L2 => m.level2_quotes += 1, HierarchyLevel::L3 => m.level3_quotes += 1 });
        self.cache.lock().map_err(lock_error)?.set(symbol.clone(), resolved, self.config.max_symbols);
        Ok(FairValueResult { fair_value: resolved, bid, ask, hierarchy_level: next,
            principal_market_id: principal.source_id.clone(), observable_ratio,
            approximate: next == HierarchyLevel::L3, symbol, wall_clock_ms: unix_ms() })
    }

    #[doc = "Get price."] pub fn get_price(&self, symbol: &str) -> Result<Price, OracleError> {
        self.ensure_running()?;
        let symbol = normalize_symbol(symbol, self.config.max_symbol_len)?;
        self.require_registered(&symbol)?;
        {
            let hierarchy = self.hierarchy.read().map_err(lock_error)?;
            if hierarchy.get(&symbol).map(|state| state.locked(Instant::now())).unwrap_or(false) {
                bump(&self.metrics, |m| m.fail_closed_blocks += 1);
                return Err(OracleError::new(ErrorKind::HierarchyDegradationLock, "valuation hierarchy is locked", false));
            }
        }
        if let Some((price, age)) = self.cache.lock().map_err(lock_error)?.map.get(&symbol).map(|e| (e.price, e.written.elapsed())) {
            if age <= self.config.cache_ttl { bump(&self.metrics, |m| m.cache_hits += 1); return Ok(price); }
            if age <= self.config.cache_stale { bump(&self.metrics, |m| m.cache_stale += 1); return Ok(price); }
        }
        bump(&self.metrics, |m| m.cache_misses += 1);
        self.fetch_singleflight(&symbol)
    }

    #[doc = "Status."] pub fn status(&self) -> OracleStatus {
        OracleStatus { component: "PriceOracle", version: SCHEMA_VERSION,
            healthy: !self.shutting_down.lock().map(|x| *x).unwrap_or(true),
            symbols_tracked: self.registry.read().map(|x| x.len()).unwrap_or(0),
            sources_registered: self.sources.read().map(|x| x.len()).unwrap_or(0),
            metrics: self.metrics.lock().map(|x| x.clone()).unwrap_or_default(),
            uptime_ms: millis(self.started.elapsed()), wall_clock_ms: unix_ms() }
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), OracleError> {
        let mut flushed = self.flushed.lock().map_err(lock_error)?;
        if *flushed { return Ok(()); }
        *self.shutting_down.lock().map_err(lock_error)? = true;
        let values = self.fallbacks.read().map_err(lock_error)?.clone();
        self.store.save_atomic(&values)?;
        self.cache.lock().map_err(lock_error)?.map.clear();
        self.journal_best_effort(JournalEvent::Flush { symbols: values.len(), wall_ms: unix_ms() });
        *flushed = true;
        Ok(())
    }

    fn fetch_singleflight(&self, symbol: &str) -> Result<Price, OracleError> {
        let (flight, leader) = {
            let mut flights = self.flights.lock().map_err(lock_error)?;
            if let Some(existing) = flights.get(symbol) { (Arc::clone(existing), false) }
            else {
                if flights.len() >= self.config.max_inflight { return Err(OracleError::new(ErrorKind::Capacity, "too many in-flight requests", true)); }
                let f = Arc::new(Flight { result: Mutex::new(None), ready: Condvar::new() });
                flights.insert(symbol.to_owned(), Arc::clone(&f)); (f, true)
            }
        };
        if leader {
            let result = self.fetch_and_cache(symbol);
            *flight.result.lock().map_err(lock_error)? = Some(result.clone());
            flight.ready.notify_all();
            self.flights.lock().map_err(lock_error)?.remove(symbol);
            result
        } else {
            let guard = flight.result.lock().map_err(lock_error)?;
            let (guard, wait) = flight.ready.wait_timeout_while(guard, self.config.source_timeout * (u32::from(self.config.max_retries) + 1), |r| r.is_none()).map_err(lock_error)?;
            if wait.timed_out() { return Err(OracleError::new(ErrorKind::Timeout, "single-flight wait timed out", true)); }
            guard.clone().unwrap_or_else(|| Err(OracleError::new(ErrorKind::Internal, "missing flight result", true)))
        }
    }

    fn admit_principal(&self, symbol: &str, principal: &FeedQuote) -> Result<(), OracleError> {
        let next = classify(principal, self.config.min_active_volume_microusd);
        let previous = self.hierarchy.read().map_err(lock_error)?.get(symbol).map(|s| s.level).unwrap_or(HierarchyLevel::L1);
        if next > previous {
            let now = Instant::now();
            let wall = unix_ms();
            {
                let mut hierarchy = self.hierarchy.write().map_err(lock_error)?;
                let state = hierarchy.entry(symbol.to_owned()).or_insert_with(HierarchyState::new);
                state.level = next;
                state.principal_market_id = Some(principal.source_id.clone());
                state.last_degradation_wall_ms = Some(wall);
                state.approved = false;
                state.fail_closed_until = Some(now + self.config.degradation_lock_ttl);
            }
            bump(&self.metrics, |m| { m.degradations += 1; m.fail_closed_blocks += 1; });
            self.journal_best_effort(JournalEvent::Degradation {
                symbol: symbol.to_owned(), previous, next, wall_ms: wall,
            });
            return Err(OracleError::new(ErrorKind::HierarchyDegradationLock, "hierarchy degradation requires approval", false));
        }
        let mut hierarchy = self.hierarchy.write().map_err(lock_error)?;
        let state = hierarchy.entry(symbol.to_owned()).or_insert_with(HierarchyState::new);
        state.level = next;
        state.principal_market_id = Some(principal.source_id.clone());
        Ok(())
    }

    fn fetch_and_cache(&self, symbol: &str) -> Result<Price, OracleError> {
        let feeds = self.fetch_all(symbol);
        if let Some(p) = principal_market(&feeds) {
            self.admit_principal(symbol, p)?;
            self.cache.lock().map_err(lock_error)?.set(symbol.to_owned(), p.price, self.config.max_symbols);
            self.rate_limited_fetch_journal(symbol, p);
            return Ok(p.price);
        }
        Err(OracleError::new(ErrorKind::Unavailable, "no principal market; a fallback is not a price", false))
    }

    fn fetch_all(&self, symbol: &str) -> Vec<FeedQuote> {
        let source_filter = self.registry.read().ok().and_then(|r| r.get(symbol).and_then(|v| v.source_id.clone()));
        let sources: Vec<_> = self.sources.read().map(|v| v.iter().filter(|s| source_filter.as_ref().map(|id| id == s.id()).unwrap_or(true)).cloned().collect()).unwrap_or_default();
        let (tx, rx) = mpsc::channel();
        for source in sources.iter().take(self.config.max_sources) {
            let source = Arc::clone(source); let tx = tx.clone(); let symbol = symbol.to_owned();
            let open = self.circuits.lock().ok().and_then(|c| c.get(source.id()).and_then(|x| x.open_until)).map(|t| Instant::now() < t).unwrap_or(false);
            if open { continue; }
            thread::spawn(move || { let _ = tx.send((source.id().to_owned(), source.fetch(&symbol))); });
        }
        drop(tx);
        let mut out = Vec::new();
        for _ in 0..sources.len() {
            let Ok((id, result)) = rx.recv_timeout(self.config.source_timeout) else { bump(&self.metrics, |m| m.fetch_failure += 1); continue };
            match result.and_then(|q| { q.validate()?; Ok(q) }) {
                Ok(q) => { self.record_circuit(&id, true); bump(&self.metrics, |m| m.fetch_success += 1); out.push(q); }
                Err(_) => {
                    self.record_circuit(&id, false); bump(&self.metrics, |m| m.fetch_failure += 1);
                    for attempt in 0..self.config.max_retries {
                        thread::sleep(self.config.retry_base * u32::from(attempt + 1));
                        let source = sources.iter().find(|s| s.id() == id);
                        if let Some(source) = source {
                            if let Ok(q) = source.fetch(symbol).and_then(|q| { q.validate()?; Ok(q) }) {
                                self.record_circuit(&id, true); bump(&self.metrics, |m| m.fetch_success += 1); out.push(q); break;
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn record_circuit(&self, id: &str, success: bool) {
        if let Ok(mut circuits) = self.circuits.lock() {
            let c = circuits.entry(id.to_owned()).or_insert(Circuit { failures: 0, open_until: None });
            if success { c.failures = 0; c.open_until = None; }
            else { c.failures = c.failures.saturating_add(1); if c.failures >= 3 { c.open_until = Some(Instant::now() + Duration::from_secs(30)); } }
        }
    }
    fn rate_limited_fetch_journal(&self, symbol: &str, quote: &FeedQuote) {
        let should = self.last_journal.lock().map(|mut last| {
            let now = Instant::now();
            if last.get(symbol).map(|t| now.duration_since(*t) < self.config.journal_cooldown).unwrap_or(false) { false }
            else { last.insert(symbol.to_owned(), now); true }
        }).unwrap_or(false);
        if should {
            let level = self.hierarchy.read().ok().and_then(|h| h.get(symbol).map(|s| s.level)).unwrap_or(HierarchyLevel::L3);
            self.journal_best_effort(JournalEvent::PriceFetch { symbol: symbol.to_owned(), price: quote.price,
                source_id: quote.source_id.clone(), level, wall_ms: unix_ms() });
        }
    }
    fn journal_best_effort(&self, event: JournalEvent) {
        let journal = Arc::clone(&self.journal); let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || { let _ = tx.send(journal.log(event)); });
        let _ = rx.recv_timeout(self.config.journal_timeout);
    }
    fn require_registered(&self, symbol: &str) -> Result<(), OracleError> {
        if self.registry.read().map_err(lock_error)?.contains_key(symbol) { Ok(()) }
        else { Err(OracleError::new(ErrorKind::UnregisteredSymbol, format!("unregistered symbol: {symbol}"), false)) }
    }
    fn ensure_running(&self) -> Result<(), OracleError> {
        if *self.shutting_down.lock().map_err(lock_error)? { Err(OracleError::new(ErrorKind::ShuttingDown, "oracle is shutting down", false)) } else { Ok(()) }
    }
}

fn principal_market(feeds: &[FeedQuote]) -> Option<&FeedQuote> {
    let valid: Vec<_> = feeds.iter().filter(|f| f.price.0 > 0).collect();
    valid.iter().copied().filter(|f| f.volume_24h_microusd.unwrap_or(0) > 0)
        .max_by_key(|f| f.volume_24h_microusd.unwrap_or(0))
        .or_else(|| valid.into_iter().max_by_key(|f| f.price.0.saturating_sub(f.bridge_cost.map(|x| x.0).unwrap_or(0))))
}
fn classify(feed: &FeedQuote, min_volume: u128) -> HierarchyLevel {
    if feed.volume_24h_microusd.unwrap_or(0) >= min_volume && !feed.stale && feed.bid.is_some() && feed.ask.is_some() { HierarchyLevel::L1 }
    else if feed.model_derived || (feed.volume_24h_microusd.unwrap_or(0) == 0 && feed.bid.is_none() && feed.ask.is_none()) { HierarchyLevel::L3 }
    else { HierarchyLevel::L2 }
}
fn resolve_spread(feed: &FeedQuote, side: PositionSide, min_spread_bps: u16) -> Result<(Price, Price, Price), OracleError> {
    let mut bid = feed.bid.unwrap_or(feed.price); let mut ask = feed.ask.unwrap_or(feed.price);
    if bid.0 > ask.0 { return Err(OracleError::new(ErrorKind::InvalidFeed, "bid exceeds ask", false)); }
    let spread_bps = ask.0.saturating_sub(bid.0).saturating_mul(10_000) / feed.price.0;
    if spread_bps < u128::from(min_spread_bps) { bid = feed.price; ask = feed.price; }
    let value = match side { PositionSide::Long => bid, PositionSide::Short => ask, PositionSide::Neutral => feed.price };
    Ok((value, bid, ask))
}
fn observable_ratio(feeds: &[FeedQuote]) -> u32 {
    if feeds.is_empty() { return 0; }
    let observed = feeds.iter().filter(|f| !f.model_derived).count() as u128;
    ((observed * u128::from(OBSERVABLE_RATIO_SCALE) + feeds.len() as u128 / 2) / feeds.len() as u128) as u32
}
fn normalize_symbol(value: &str, max_len: usize) -> Result<String, OracleError> {
    let symbol = value.trim().to_ascii_uppercase();
    if symbol.is_empty() || symbol.len() > max_len || !symbol.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.')) {
        return Err(OracleError::new(ErrorKind::InvalidSymbol, "symbol contains invalid characters or length", false));
    }
    Ok(symbol)
}
fn validate_id(value: &str, max_len: usize) -> Result<(), OracleError> {
    if value.trim().is_empty() || value.len() > max_len || value.bytes().any(|b| b.is_ascii_control()) {
        Err(OracleError::new(ErrorKind::InvalidFeed, "invalid identifier", false))
    } else { Ok(()) }
}
fn bump(metrics: &Mutex<Metrics>, f: impl FnOnce(&mut Metrics)) { if let Ok(mut m) = metrics.lock() { f(&mut m); } }
fn lock_error<T>(_e: std::sync::PoisonError<T>) -> OracleError { OracleError::new(ErrorKind::Internal, "synchronization lock poisoned", false) }
fn millis(d: Duration) -> u64 { u64::try_from(d.as_millis()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
fn char_boundary(value: &str, max: usize) -> usize { let mut n = max.min(value.len()); while !value.is_char_boundary(n) { n -= 1; } n }

#[cfg(test)]
mod tests {
    use super::*;

    struct Quiet;
    impl Journal for Quiet {
        fn log(&self, _event: JournalEvent) -> Result<(), OracleError> { Ok(()) }
    }
    struct EmptyStore;
    impl FallbackStore for EmptyStore {
        fn load(&self, _max_entries: usize) -> Result<HashMap<String, Price>, OracleError> { Ok(HashMap::new()) }
        fn save_atomic(&self, _values: &HashMap<String, Price>) -> Result<(), OracleError> { Ok(()) }
    }
    struct WeakSource;
    impl PriceSource for WeakSource {
        fn id(&self) -> &str { "weak" }
        fn fetch(&self, _symbol: &str) -> Result<FeedQuote, OracleError> {
            Ok(FeedQuote {
                source_id: "weak".into(),
                price: Price::from_scaled(1_000_000).expect("price"),
                bid: None,
                ask: None,
                volume_24h_microusd: Some(0),
                stale: false,
                model_derived: true,
                bridge_cost: None,
            })
        }
    }

    #[test]
    fn get_price_does_not_return_a_degraded_principal() {
        let mut config = OracleConfig::default();
        config.max_retries = 0;
        config.source_timeout = Duration::from_millis(200);
        config.journal_timeout = Duration::from_millis(200);
        config.retry_base = Duration::from_millis(1);
        let oracle = PriceOracle::new(Arc::new(Quiet), Arc::new(EmptyStore), config).expect("oracle");
        oracle.register_symbol("SOL", SymbolConfig {
            source_id: None,
            static_fallback: Price::from_scaled(2_000_000).ok(),
        }).expect("symbol");
        oracle.register_source(Arc::new(WeakSource)).expect("source");
        let price = oracle.get_price("SOL");
        assert!(matches!(price, Err(error) if error.kind == ErrorKind::HierarchyDegradationLock));
    }

    #[test]
    fn a_static_fallback_is_not_a_price_without_a_principal() {
        let mut config = OracleConfig::default();
        config.max_retries = 0;
        config.source_timeout = Duration::from_millis(50);
        let oracle = PriceOracle::new(Arc::new(Quiet), Arc::new(EmptyStore), config).expect("oracle");
        oracle.register_symbol("SOL", SymbolConfig {
            source_id: None,
            static_fallback: Price::from_scaled(2_000_000).ok(),
        }).expect("symbol");
        let price = oracle.get_price("SOL");
        assert!(matches!(price, Err(error) if error.kind == ErrorKind::Unavailable));
    }
}
