//! Hardened Rust rewrite of `core/skye-base.js` v1.1.
//!
//! Provides a chain-agnostic module foundation with immutable identity, validated
//! configuration, typed dependency injection, wiring/health status, dual-clock
//! observability, concurrent-safe one-shot terminal flushing, and a single-assignment
//! adaptive assessment primitive.
//!
//! Hardening corrections:
//! - Fixes the source's malformed required-port lookup (`has®`).
//! - Configuration updates are validated, permit only declared keys, and are blocked
//!   once shutdown starts.
//! - Port names and required/optional declarations are validated and deduplicated.
//! - Required ports cannot be removed accidentally without an explicit removal call.
//! - Flush is terminal. The source reset `shuttingDown` to false and cleared the
//!   cached promise, allowing post-flush reuse and repeated cleanup.
//! - Concurrent flush callers wait for and receive the same stored result.
//! - Adaptive assessment is thread-safe, single-assignment, and exposes bounded wait.
//!
//! Runtime characteristics: config and wiring snapshots are O(C + P), where C is the
//! bounded config size and P is the bounded port count. Port lookup is expected O(1).
//! Memory is O(C + P).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: &str = "1.1-rust";

#[derive(Clone, Debug, PartialEq)]
pub enum ConfigValue {
    Bool(bool),
    Integer(i64),
    Unsigned(u64),
    Float(f64),
    Text(String),
}
impl ConfigValue {
    fn validate(&self, max_text_len: usize) -> Result<(), BaseError> {
        match self {
            Self::Float(value) if !value.is_finite() => {
                Err(BaseError::invalid("configuration float must be finite"))
            }
            Self::Text(value) if value.len() > max_text_len
                || value.bytes().any(|byte| byte.is_ascii_control()) =>
            {
                Err(BaseError::invalid("configuration text is invalid"))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BaseLimits {
    pub max_ports: usize,
    pub max_config_keys: usize,
    pub max_identifier_len: usize,
    pub max_config_text_len: usize,
}
impl Default for BaseLimits {
    fn default() -> Self {
        Self { max_ports: 256, max_config_keys: 512,
            max_identifier_len: 128, max_config_text_len: 4_096 }
    }
}
impl BaseLimits {
    fn validate(mut self) -> Self {
        self.max_ports = self.max_ports.clamp(1, 100_000);
        self.max_config_keys = self.max_config_keys.clamp(1, 100_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 1_024);
        self.max_config_text_len = self.max_config_text_len.clamp(1, 1024 * 1024);
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput,
    UnknownConfigKey,
    MissingRequiredPort,
    Capacity,
    Timeout,
    ShuttingDown,
    Terminated,
    Poisoned,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaseError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
}
impl BaseError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}
impl fmt::Display for BaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for BaseError {}

pub trait Port: Send + Sync + 'static {}
impl<T: Send + Sync + 'static> Port for T {}

pub trait ConfigSource: Send + Sync + 'static {
    fn get(&self, key: &str) -> Result<Option<ConfigValue>, BaseError>;
}

#[derive(Clone, Debug)]
pub struct WiringStatus {
    pub required: BTreeMap<String, bool>,
    pub optional: BTreeMap<String, bool>,
    pub all_required: bool,
}
#[derive(Clone, Debug)]
pub struct SkyeStatus {
    pub component: String,
    pub version: String,
    pub healthy: bool,
    pub shutting_down: bool,
    pub flushing: bool,
    pub terminated: bool,
    pub wiring: WiringStatus,
    pub uptime_ms: u64,
    pub wall_clock_ms: u64,
    pub monotonic_ns: u64,
    pub extras: BTreeMap<String, ConfigValue>,
}

struct Lifecycle {
    flushing: bool,
    shutting_down: bool,
    terminated: bool,
    flush_result: Option<Result<(), BaseError>>,
}

pub struct SkyeBase<S: ConfigSource> {
    component: String,
    version: String,
    source: Arc<S>,
    limits: BaseLimits,
    allowed_config_keys: BTreeSet<String>,
    config: RwLock<BTreeMap<String, ConfigValue>>,
    ports: RwLock<HashMap<String, Arc<dyn Port>>>,
    required: BTreeSet<String>,
    optional: BTreeSet<String>,
    lifecycle: Mutex<Lifecycle>,
    lifecycle_cv: Condvar,
    started: Instant,
}

impl<S: ConfigSource> SkyeBase<S> {
    pub fn new(
        component: impl Into<String>,
        version: impl Into<String>,
        source: Arc<S>,
        defaults: BTreeMap<String, ConfigValue>,
        overrides: BTreeMap<String, ConfigValue>,
        required: impl IntoIterator<Item = String>,
        optional: impl IntoIterator<Item = String>,
        initial_ports: HashMap<String, Arc<dyn Port>>,
        limits: BaseLimits,
    ) -> Result<Self, BaseError> {
        let limits = limits.validate();
        let component = validated_identifier(&component.into(), limits.max_identifier_len)?;
        let version = validated_identifier(&version.into(), limits.max_identifier_len)?;
        if defaults.len() > limits.max_config_keys {
            return Err(BaseError::new(ErrorKind::Capacity, "too many configuration keys", false));
        }
        let mut required_set = BTreeSet::new();
        for name in required {
            required_set.insert(validated_identifier(&name, limits.max_identifier_len)?);
        }
        let mut optional_set = BTreeSet::new();
        for name in optional {
            let name = validated_identifier(&name, limits.max_identifier_len)?;
            if required_set.contains(&name) {
                return Err(BaseError::invalid("a port cannot be both required and optional"));
            }
            optional_set.insert(name);
        }
        if required_set.len().saturating_add(optional_set.len()) > limits.max_ports {
            return Err(BaseError::new(ErrorKind::Capacity, "too many declared ports", false));
        }
        for key in overrides.keys() {
            if !defaults.contains_key(key) {
                return Err(BaseError::new(ErrorKind::UnknownConfigKey,
                    format!("unknown configuration key `{key}`"), false));
            }
        }
        let mut config = BTreeMap::new();
        for (key, default_value) in &defaults {
            validated_identifier(key, limits.max_identifier_len)?;
            let value = overrides.get(key).cloned()
                .or(source.get(key)?)
                .unwrap_or_else(|| default_value.clone());
            value.validate(limits.max_config_text_len)?;
            config.insert(key.clone(), value);
        }
        if initial_ports.len() > limits.max_ports {
            return Err(BaseError::new(ErrorKind::Capacity, "too many initial ports", false));
        }
        for name in initial_ports.keys() {
            validated_identifier(name, limits.max_identifier_len)?;
        }
        Ok(Self {
            component,
            version,
            source,
            limits,
            allowed_config_keys: defaults.keys().cloned().collect(),
            config: RwLock::new(config),
            ports: RwLock::new(initial_ports),
            required: required_set,
            optional: optional_set,
            lifecycle: Mutex::new(Lifecycle { flushing: false,
                shutting_down: false, terminated: false, flush_result: None }),
            lifecycle_cv: Condvar::new(),
            started: Instant::now(),
        })
    }

    pub fn configure(&self, overrides: BTreeMap<String, ConfigValue>) -> Result<(), BaseError> {
        self.ensure_mutable()?;
        for (key, value) in &overrides {
            if !self.allowed_config_keys.contains(key) {
                return Err(BaseError::new(ErrorKind::UnknownConfigKey,
                    format!("unknown configuration key `{key}`"), false));
            }
            value.validate(self.limits.max_config_text_len)?;
        }
        let mut config = self.config.write().map_err(poison)?;
        for (key, value) in overrides { config.insert(key, value); }
        Ok(())
    }

    pub fn refresh_from_source(&self) -> Result<(), BaseError> {
        self.ensure_mutable()?;
        let mut updates = BTreeMap::new();
        for key in &self.allowed_config_keys {
            if let Some(value) = self.source.get(key)? {
                value.validate(self.limits.max_config_text_len)?;
                updates.insert(key.clone(), value);
            }
        }
        self.configure(updates)
    }

    pub fn config_snapshot(&self) -> BTreeMap<String, ConfigValue> {
        self.config.read().map(|value| value.clone()).unwrap_or_default()
    }

    pub fn inject(&self, name: &str, dependency: Arc<dyn Port>) -> Result<(), BaseError> {
        self.ensure_mutable()?;
        let name = validated_identifier(name, self.limits.max_identifier_len)?;
        let mut ports = self.ports.write().map_err(poison)?;
        if !ports.contains_key(&name) && ports.len() >= self.limits.max_ports {
            return Err(BaseError::new(ErrorKind::Capacity, "port capacity reached", false));
        }
        ports.insert(name, dependency);
        Ok(())
    }

    pub fn remove_port(&self, name: &str, allow_required: bool) -> Result<bool, BaseError> {
        self.ensure_mutable()?;
        let name = validated_identifier(name, self.limits.max_identifier_len)?;
        if self.required.contains(&name) && !allow_required {
            return Err(BaseError::new(ErrorKind::MissingRequiredPort,
                "explicit permission is required to remove a required port", false));
        }
        Ok(self.ports.write().map_err(poison)?.remove(&name).is_some())
    }

    pub fn port(&self, name: &str) -> Option<Arc<dyn Port>> {
        self.ports.read().ok()?.get(name).cloned()
    }

    pub fn is_wired(&self, name: &str) -> bool {
        self.ports.read().map(|ports| ports.contains_key(name)).unwrap_or(false)
    }

    pub fn wiring_status(&self) -> WiringStatus {
        let ports = match self.ports.read() { Ok(value) => value, Err(error) => error.into_inner() };
        let required: BTreeMap<_, _> = self.required.iter()
            .map(|name| (name.clone(), ports.contains_key(name))).collect();
        let optional: BTreeMap<_, _> = self.optional.iter()
            .map(|name| (name.clone(), ports.contains_key(name))).collect();
        let all_required = required.values().all(|value| *value);
        WiringStatus { required, optional, all_required }
    }

    pub fn status(&self, extras: BTreeMap<String, ConfigValue>) -> Result<SkyeStatus, BaseError> {
        if extras.len() > self.limits.max_config_keys {
            return Err(BaseError::new(ErrorKind::Capacity, "too many status extras", false));
        }
        for (key, value) in &extras {
            validated_identifier(key, self.limits.max_identifier_len)?;
            value.validate(self.limits.max_config_text_len)?;
        }
        let wiring = self.wiring_status();
        let lifecycle = self.lifecycle.lock().map_err(poison)?;
        Ok(SkyeStatus {
            component: self.component.clone(),
            version: self.version.clone(),
            healthy: !lifecycle.shutting_down && !lifecycle.flushing
                && !lifecycle.terminated && wiring.all_required,
            shutting_down: lifecycle.shutting_down,
            flushing: lifecycle.flushing,
            terminated: lifecycle.terminated,
            wiring,
            uptime_ms: millis(self.started.elapsed()),
            wall_clock_ms: unix_ms(),
            monotonic_ns: nanos(self.started.elapsed()),
            extras,
        })
    }

    pub fn flush_once<F>(&self, cleanup: F) -> Result<(), BaseError>
    where
        F: FnOnce() -> Result<(), BaseError>,
    {
        {
            let mut lifecycle = self.lifecycle.lock().map_err(poison)?;
            if let Some(result) = &lifecycle.flush_result { return result.clone(); }
            while lifecycle.flushing {
                lifecycle = self.lifecycle_cv.wait(lifecycle).map_err(poison)?;
                if let Some(result) = &lifecycle.flush_result { return result.clone(); }
            }
            lifecycle.shutting_down = true;
            lifecycle.flushing = true;
        }
        let result = cleanup();
        let mut lifecycle = self.lifecycle.lock().map_err(poison)?;
        lifecycle.flushing = false;
        lifecycle.terminated = result.is_ok();
        lifecycle.shutting_down = true;
        lifecycle.flush_result = Some(result.clone());
        self.lifecycle_cv.notify_all();
        result
    }

    pub fn component(&self) -> &str { &self.component }
    pub fn version(&self) -> &str { &self.version }
    pub fn uptime_ms(&self) -> u64 { millis(self.started.elapsed()) }
    pub fn is_flushing(&self) -> bool {
        self.lifecycle.lock().map(|value| value.flushing).unwrap_or(false)
    }
    pub fn is_shutting_down(&self) -> bool {
        self.lifecycle.lock().map(|value| value.shutting_down).unwrap_or(true)
    }

    fn ensure_mutable(&self) -> Result<(), BaseError> {
        let lifecycle = self.lifecycle.lock().map_err(poison)?;
        if lifecycle.terminated {
            Err(BaseError::new(ErrorKind::Terminated, "module is terminated", false))
        } else if lifecycle.shutting_down {
            Err(BaseError::new(ErrorKind::ShuttingDown, "module is shutting down", false))
        } else { Ok(()) }
    }
}

#[derive(Clone, Debug)]
pub struct AdaptiveResult<T, E> {
    pub stable: T,
    pub enrichment: Option<E>,
    pub enriched: bool,
}
enum AdaptiveState<E> {
    Pending,
    Resolved(Option<E>),
    Rejected(BaseError),
}
pub struct AdaptiveAssessment<T, E> {
    stable: Arc<T>,
    state: Mutex<AdaptiveState<E>>,
    cv: Condvar,
}
impl<T, E> AdaptiveAssessment<T, E>
where
    T: Clone,
    E: Clone,
{
    pub fn new(stable: T) -> Self {
        Self { stable: Arc::new(stable), state: Mutex::new(AdaptiveState::Pending),
            cv: Condvar::new() }
    }

    pub fn stable(&self) -> T { (*self.stable).clone() }

    pub fn resolve_adaptive(&self, enrichment: E) -> bool {
        self.settle(AdaptiveState::Resolved(Some(enrichment)))
    }

    pub fn settle_with_stable(&self) -> bool {
        self.settle(AdaptiveState::Resolved(None))
    }

    pub fn reject_adaptive(&self, error: BaseError) -> bool {
        self.settle(AdaptiveState::Rejected(error))
    }

    pub fn is_resolved(&self) -> bool {
        !matches!(self.state.lock().map(|value| &*value), Ok(AdaptiveState::Pending))
    }

    pub fn wait(&self, timeout: Duration) -> Result<AdaptiveResult<T, E>, BaseError> {
        if timeout.is_zero() { return Err(BaseError::invalid("adaptive timeout must be positive")); }
        let state = self.state.lock().map_err(poison)?;
        let (state, timed) = self.cv.wait_timeout_while(state, timeout,
            |value| matches!(value, AdaptiveState::Pending)).map_err(poison)?;
        if timed.timed_out() && matches!(*state, AdaptiveState::Pending) {
            return Err(BaseError::new(ErrorKind::Timeout,
                "adaptive assessment timed out", true));
        }
        match &*state {
            AdaptiveState::Resolved(enrichment) => Ok(AdaptiveResult {
                stable: self.stable(), enrichment: enrichment.clone(),
                enriched: enrichment.is_some(),
            }),
            AdaptiveState::Rejected(error) => Err(error.clone()),
            AdaptiveState::Pending => Err(BaseError::new(ErrorKind::Timeout,
                "adaptive assessment remains pending", true)),
        }
    }

    fn settle(&self, next: AdaptiveState<E>) -> bool {
        let Ok(mut state) = self.state.lock() else { return false };
        if !matches!(*state, AdaptiveState::Pending) { return false; }
        *state = next;
        self.cv.notify_all();
        true
    }
}

pub fn resolve_config<S: ConfigSource>(
    source: &S,
    key: &str,
    default_value: ConfigValue,
    overrides: &BTreeMap<String, ConfigValue>,
    max_identifier_len: usize,
    max_text_len: usize,
) -> Result<ConfigValue, BaseError> {
    validated_identifier(key, max_identifier_len)?;
    let value = overrides.get(key).cloned()
        .or(source.get(key)?)
        .unwrap_or(default_value);
    value.validate(max_text_len)?;
    Ok(value)
}

fn validated_identifier(value: &str, max: usize) -> Result<String, BaseError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(BaseError::invalid("identifier is empty, oversized, or contains controls"))
    } else { Ok(value.to_owned()) }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len());
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    end
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> BaseError {
    BaseError::new(ErrorKind::Poisoned, "SkyeBase lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn nanos(duration: Duration) -> u64 { u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
