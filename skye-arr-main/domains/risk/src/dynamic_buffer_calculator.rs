//! Chain-agnostic dynamic reserve-buffer calculator.
//!
//! Converts a fixed quote-currency target to native atomic units using an injected
//! price source, with per-asset request coalescing, fresh/stale caching, and fallback.
//!
//! Posture: Computes a reserve buffer in integer units. skye does not call it. The buffer is not cash on a chain and not a send.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "2.1-rust";
#[doc = "PPM SCALE."] pub const PPM_SCALE: u128 = 1_000_000;

#[derive(Clone, Debug)]
#[doc = "Buffer Policy."] pub struct BufferPolicy {
    #[doc = "Cache ttl."] pub cache_ttl: Duration,
    #[doc = "Stale ttl."] pub stale_ttl: Duration,
    #[doc = "Fetch timeout."] pub fetch_timeout: Duration,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Maximum assets."] pub maximum_assets: usize,
}
impl Default for BufferPolicy {
    fn default() -> Self {
        Self { cache_ttl: Duration::from_secs(60), stale_ttl: Duration::from_secs(300),
            fetch_timeout: Duration::from_secs(8), journal_timeout: Duration::from_secs(2),
            maximum_assets: 4_096 }
    }
}
#[derive(Clone, Debug)]
#[doc = "Asset Config."] pub struct AssetConfig {
    #[doc = "Price asset id."] pub price_asset_id: String,
    #[doc = "Target quote atomic."] pub target_quote_atomic: u128,
    #[doc = "Native scale."] pub native_scale: u128,
    #[doc = "Quote scale."] pub quote_scale: u128,
    #[doc = "Floor native atomic."] pub floor_native_atomic: u128,
    #[doc = "Ceiling native atomic."] pub ceiling_native_atomic: u128,
    #[doc = "Fallback price quote atomic."] pub fallback_price_quote_atomic: u128,
}
#[derive(Clone, Debug)]
#[doc = "Buffer Result."] pub struct BufferResult {
    #[doc = "Symbol."] pub symbol: String,
    #[doc = "Buffer native atomic."] pub buffer_native_atomic: u128,
    #[doc = "Buffer quote atomic."] pub buffer_quote_atomic: u128,
    #[doc = "Price quote atomic."] pub price_quote_atomic: u128,
    #[doc = "Cached."] pub cached: bool,
    #[doc = "Stale."] pub stale: bool,
    #[doc = "Fallback."] pub fallback: bool,
}
#[derive(Clone, Debug)]#[doc = "Buffer Error."] pub struct BufferError(pub String);
#[doc = "Contract for price source."] pub trait PriceSource: Send + Sync + 'static {
    #[doc = "Price quote atomic."] fn price_quote_atomic(&self, asset_id: &str, quote_scale: u128,
        timeout: Duration) -> Result<u128, BufferError>;
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), BufferError>;
}
#[derive(Clone, Debug)]#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Asset Registered."] AssetRegistered { #[doc = "Symbol."] symbol: String, #[doc = "Asset id."] asset_id: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Stats."] stats: BufferStats, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[derive(Clone, Debug, Default)]#[doc = "Buffer Stats."] pub struct BufferStats {
    #[doc = "Registered assets."] pub registered_assets: usize, #[doc = "Cache size."] pub cache_size: usize, #[doc = "Fetch hits."] pub fetch_hits: u64,
    #[doc = "Fetch misses."] pub fetch_misses: u64, #[doc = "Fetch errors."] pub fetch_errors: u64, #[doc = "Stale uses."] pub stale_uses: u64,
    #[doc = "Fallbacks used."] pub fallbacks_used: u64, #[doc = "Uptime ms."] pub uptime_ms: u64,
}
#[derive(Clone, Debug)]#[doc = "Buffer Status."] pub struct BufferStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Shutting down."] pub shutting_down: bool, #[doc = "Stats."] pub stats: BufferStats, #[doc = "Wall ms."] pub wall_ms: u64,
}
#[derive(Clone)]struct CacheEntry { price: u128, inserted: Instant }
struct Flight { done: bool, result: Option<Result<(u128,bool,bool),BufferError>> }
struct State {
    assets: HashMap<String,AssetConfig>, cache: HashMap<String,CacheEntry>,
    flights: HashMap<String,Arc<(Mutex<Flight>,Condvar)>>, stats: BufferStats,
    shutting_down: bool, flush: Option<Result<(),BufferError>>,
}
#[doc = "Dynamic Buffer Calculator."] pub struct DynamicBufferCalculator {
    source: Arc<dyn PriceSource>, journal: Arc<dyn Journal>, policy: BufferPolicy,
    state: Mutex<State>, started: Instant,
}
impl DynamicBufferCalculator {
    #[doc = "New."] pub fn new(source: Arc<dyn PriceSource>, journal: Arc<dyn Journal>,
        policy: BufferPolicy) -> Result<Self,BufferError> {
        if policy.cache_ttl.is_zero() || policy.stale_ttl < policy.cache_ttl
            || policy.fetch_timeout.is_zero() || policy.maximum_assets == 0 {
            return Err(BufferError("invalid buffer policy".into()));
        }
        Ok(Self { source, journal, policy, state: Mutex::new(State {
            assets: HashMap::new(), cache: HashMap::new(), flights: HashMap::new(),
            stats: BufferStats::default(), shutting_down: false, flush: None }),
            started: Instant::now() })
    }
    #[doc = "Register asset."] pub fn register_asset(&self, symbol: &str, config: AssetConfig) -> Result<(),BufferError> {
        let symbol = symbol.trim().to_ascii_uppercase();
        if symbol.is_empty() || config.price_asset_id.trim().is_empty()
            || config.target_quote_atomic == 0 || config.native_scale == 0
            || config.quote_scale == 0 || config.fallback_price_quote_atomic == 0
            || config.floor_native_atomic > config.ceiling_native_atomic {
            return Err(BufferError("invalid asset configuration".into()));
        }
        let mut state = self.state.lock().map_err(|_|BufferError("lock poisoned".into()))?;
        if !state.assets.contains_key(&symbol) && state.assets.len() >= self.policy.maximum_assets {
            return Err(BufferError("asset capacity exceeded".into()));
        }
        let asset_id = config.price_asset_id.clone();
        state.assets.insert(symbol.clone(),config);
        state.stats.registered_assets = state.assets.len();
        drop(state);
        let _ = self.journal.append(&JournalEvent::AssetRegistered { symbol,
            asset_id, wall_ms: wall(), mono_ms: ms(self.started.elapsed()) },
            self.policy.journal_timeout);
        Ok(())
    }
    #[doc = "Calculate."] pub fn calculate(&self, symbol: &str) -> Result<BufferResult,BufferError> {
        let symbol = symbol.trim().to_ascii_uppercase();
        let cfg = self.state.lock().map_err(|_|BufferError("lock poisoned".into()))?
            .assets.get(&symbol).cloned().ok_or_else(||BufferError(format!("unknown asset: {symbol}")))?;
        let (price,cached,stale,fallback) = self.get_price(&cfg)?;
        let numerator = cfg.target_quote_atomic.checked_mul(cfg.native_scale)
            .ok_or_else(||BufferError("buffer calculation overflow".into()))?;
        let mut native = numerator / price;
        native = native.clamp(cfg.floor_native_atomic,cfg.ceiling_native_atomic);
        let quote = native.checked_mul(price).map(|v|v/cfg.native_scale)
            .ok_or_else(||BufferError("quote calculation overflow".into()))?;
        Ok(BufferResult { symbol, buffer_native_atomic: native,
            buffer_quote_atomic: quote, price_quote_atomic: price,
            cached, stale, fallback })
    }
    #[doc = "To quote."] pub fn to_quote(&self, symbol: &str, native_atomic: u128) -> Result<u128,BufferError> {
        let symbol = symbol.trim().to_ascii_uppercase();
        let cfg = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).assets.get(&symbol).cloned()
            .ok_or_else(||BufferError(format!("unknown asset: {symbol}")))?;
        let (price,_,_,_) = self.get_price(&cfg)?;
        native_atomic.checked_mul(price).map(|v|v/cfg.native_scale)
            .ok_or_else(||BufferError("conversion overflow".into()))
    }
    #[doc = "All prices."] pub fn all_prices(&self) -> HashMap<String,u128> {
        let assets = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).assets.clone();        assets.into_iter().filter_map(|(symbol,cfg)|self.get_price(&cfg).ok()
            .map(|(price,_,_,_)|(symbol,price))).collect()
    }
    fn get_price(&self,cfg:&AssetConfig)->Result<(u128,bool,bool,bool),BufferError>{
        let (slot,owner,stale_value)={let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if s.shutting_down{return Err(BufferError("calculator shut down".into()))}
            if let Some(c)=s.cache.get(&cfg.price_asset_id).cloned(){
                let age=c.inserted.elapsed();if age<self.policy.cache_ttl{s.stats.fetch_hits+=1;return Ok((c.price,true,false,false))}
            }
            let stale=s.cache.get(&cfg.price_asset_id).cloned();
            if let Some(v)=s.flights.get(&cfg.price_asset_id){(v.clone(),false,stale)}else{
                let v=Arc::new((Mutex::new(Flight{done:false,result:None}),Condvar::new()));
                s.flights.insert(cfg.price_asset_id.clone(),v.clone());s.stats.fetch_misses+=1;(v,true,stale)}};
        if !owner{let(m,c)=&*slot;let mut f=m.lock().unwrap_or_else(|poisoned| poisoned.into_inner());while !f.done{f=c.wait(f).unwrap_or_else(|poisoned| poisoned.into_inner());}return f.result.clone().unwrap().map(|(p,s,b)|(p,true,s,b));}
        let fetched=self.source.price_quote_atomic(&cfg.price_asset_id,cfg.quote_scale,self.policy.fetch_timeout);
        let result=match fetched{Ok(price)if price>0=>{self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).cache.insert(cfg.price_asset_id.clone(),CacheEntry{price,inserted:Instant::now()});Ok((price,false,false))},_
        =>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());s.stats.fetch_errors+=1;if let Some(c)=stale_value{if c.inserted.elapsed()<=self.policy.stale_ttl{s.stats.stale_uses+=1;Ok((c.price,true,false))}else{s.stats.fallbacks_used+=1;Ok((cfg.fallback_price_quote_atomic,false,true))}}else{s.stats.fallbacks_used+=1;Ok((cfg.fallback_price_quote_atomic,false,true))}}};
        {let(m,c)=&*slot;let mut f=m.lock().unwrap_or_else(|poisoned| poisoned.into_inner());f.done=true;f.result=Some(result.clone());c.notify_all();}
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flights.remove(&cfg.price_asset_id);
        result.map(|(price,stale,fallback)|(price,false,stale,fallback))
    }
    #[doc = "Stats."] pub fn stats(&self)->BufferStats{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());s.stats.cache_size=s.cache.len();s.stats.uptime_ms=ms(self.started.elapsed());s.stats.clone()}
    #[doc = "Status."] pub fn status(&self)->BufferStatus{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());s.stats.cache_size=s.cache.len();s.stats.uptime_ms=ms(self.started.elapsed());BufferStatus{component:"DynamicBufferCalculator",version:VERSION,healthy:!s.shutting_down,shutting_down:s.shutting_down,stats:s.stats.clone(),wall_ms:wall()}}
    #[doc = "Flush."] pub fn flush(&self)->Result<(),BufferError>{let mut s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());if let Some(r)=&s.flush{return r.clone()}s.shutting_down=true;let stats=s.stats.clone();drop(s);let r=self.journal.append(&JournalEvent::Flushed{stats,wall_ms:wall(),mono_ms:ms(self.started.elapsed())},self.policy.journal_timeout);self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).flush=Some(r.clone());r}}
fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoPrices;
    impl PriceSource for NoPrices {
        fn price_quote_atomic(&self, _: &str, _: u128, _: Duration) -> Result<u128, BufferError> {
            Err(BufferError("not used".into()))
        }
    }
    struct NoJournal;
    impl Journal for NoJournal {
        fn append(&self, _: &JournalEvent, _: Duration) -> Result<(), BufferError> { Ok(()) }
    }

    #[test]
    fn status_returns_without_relocking_state() {
        let calculator = DynamicBufferCalculator::new(
            Arc::new(NoPrices),
            Arc::new(NoJournal),
            BufferPolicy::default(),
        ).unwrap();
        assert!(calculator.status().healthy);
    }
}
