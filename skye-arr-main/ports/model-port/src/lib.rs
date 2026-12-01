//! Provider-agnostic model inference port.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_resilience::{Cancellation, Deadline};
use core_time::BoxFuture;
use core_types::{CorrelationId, OperationId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Capability requested from a model provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ModelCapability {
    /// Text or structured generation.
    Generate,
    /// Vector embeddings.
    Embeddings,
    /// Reasoning/classification.
    Classify,
}

/// Logical model identifier (provider-agnostic).
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelIdentifier(pub String);

/// Prompt/message input for model inference.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelInput {
    /// Optional system instruction.
    pub system: Option<String>,
    /// Primary user/task prompt.
    pub prompt: String,
}

/// Resource limits for generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GenerationLimits {
    /// Maximum output tokens.
    pub max_output_tokens: u32,
}

/// Structured output value returned alongside or instead of plain text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StructuredValue(pub serde_json::Value);

/// Token usage reported by a provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Input token count.
    pub input_tokens: u64,
    /// Output token count.
    pub output_tokens: u64,
}

/// Capabilities advertised by a [`ModelProvider`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    /// Supported capabilities.
    pub supported: Vec<ModelCapability>,
}

/// Provider-agnostic inference request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InferenceRequest {
    /// Operation identifier for tracing and idempotency.
    pub operation_id: OperationId,
    /// Optional correlation identifier.
    pub correlation_id: Option<CorrelationId>,
    /// Requested capability.
    pub capability: ModelCapability,
    /// Target logical model.
    pub model: ModelIdentifier,
    /// Prompt input.
    pub input: ModelInput,
    /// Generation limits.
    pub limits: GenerationLimits,
}

/// Provider-agnostic inference response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InferenceResponse {
    /// Generated text output.
    pub text: String,
    /// Optional structured output.
    pub structured: Option<StructuredValue>,
    /// Optional token usage statistics.
    pub usage: Option<Usage>,
    /// Optional provider-assigned receipt identifier.
    pub provider_receipt: Option<String>,
}

/// Errors returned by [`ModelProvider`].
#[derive(Debug, Error)]
pub enum ModelError {
    /// Request failed validation before dispatch.
    #[error("invalid inference request: {reason}")]
    InvalidRequest {
        /// Validation failure reason.
        reason: String,
    },
    /// Requested capability is not supported by this provider.
    #[error("unsupported capability: {0:?}")]
    UnsupportedCapability(ModelCapability),
    /// Operation was cancelled.
    #[error("inference cancelled")]
    Cancelled,
    /// Operation exceeded its deadline.
    #[error("inference timed out")]
    Timeout,
    /// Upstream provider is unavailable or returned a transient error.
    #[error("model provider unavailable: {message}")]
    Unavailable {
        /// Failure summary.
        message: String,
    },
}

impl ClassifiedError for ModelError {
    fn class(&self) -> FailureClass {
        match self {
            Self::InvalidRequest { .. } | Self::UnsupportedCapability(_) => {
                FailureClass::InvalidInput
            }
            Self::Cancelled => FailureClass::Cancelled,
            Self::Timeout => FailureClass::Timeout,
            Self::Unavailable { .. } => FailureClass::DependencyUnavailable,
        }
    }

    fn retryable(&self) -> bool {
        self.class().is_default_retryable()
    }
}

/// Abstract model inference port.
pub trait ModelProvider: Send + Sync + 'static {
    /// Returns the capabilities supported by this provider.
    fn capabilities(&self) -> ProviderCapabilities;

    /// Executes an inference request within `deadline` and `cancellation`.
    fn infer<'a>(
        &'a self,
        request: InferenceRequest,
        deadline: Deadline,
        cancellation: Cancellation,
    ) -> BoxFuture<'a, Result<InferenceResponse, ModelError>>;
}
