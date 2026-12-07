#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Intent {
    Assess,
    Reflect,
    Pattern,
    Adaptive,
    Custom(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput,
    Provider,
    Timeout,
    Cancelled,
    CircuitOpen,
    Capacity,
    Persistence,
    ShuttingDown,
    Poisoned,
}

#[derive(Clone, Debug)]
pub struct MindError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
}

impl MindError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 {
            message.truncate(boundary(&message, 512));
        }
        Self {
            kind,
            message,
            retryable,
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message, false)
    }
}

impl fmt::Display for MindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl Error for MindError {}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug)]
pub struct InferenceRequest {
    pub intent: Intent,
    pub model_identifier: String,
    pub prompt: String,
    pub temperature_milli: u16,
    pub max_output_tokens: u32,
    pub correlation_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ProviderResponse {
    pub text: String,
    pub provider_request_id: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

pub trait InferenceProvider: Send + Sync + 'static {
    fn provider_kind(&self) -> &'static str;
    fn ready(&self, timeout: Duration) -> Result<(), MindError>;
    fn generate(
        &self,
        request: &InferenceRequest,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<ProviderResponse, MindError>;
}

fn boundary(value: &str, max: usize) -> usize {
    let mut n = max.min(value.len());
    while !value.is_char_boundary(n) {
        n -= 1;
    }
    n
}
