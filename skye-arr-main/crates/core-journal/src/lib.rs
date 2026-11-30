//! Event journaling port, envelopes, and explicit transaction-ordering contracts.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_integrity::Digest32;
use core_resilience::{Cancellation, Deadline};
use core_time::BoxFuture;
use core_types::{ComponentId, CorrelationId, EventId, OperationId, OperationKind, WallTimeMs};
use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

/// Versioned schema identifier for journaled payloads.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SchemaId(String);

impl SchemaId {
    /// Creates a `SchemaId` after verifying it is non-empty.
    pub fn parse(value: impl Into<String>) -> Result<Self, JournalError> {
        let raw = value.into();
        if raw.is_empty() || raw.chars().any(char::is_control) {
            return Err(JournalError::InvalidSchema);
        }
        Ok(Self(raw))
    }

    /// Returns the schema identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SchemaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Canonical envelope wrapping every journaled event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope<E> {
    /// Payload schema identifier.
    pub schema: SchemaId,
    /// Unique identifier for this event.
    pub event_id: EventId,
    /// Operation identifier that produced this event.
    pub operation_id: OperationId,
    /// Optional correlation identifier across subsystem boundaries.
    pub correlation_id: Option<CorrelationId>,
    /// Component that emitted the event.
    pub component: ComponentId,
    /// Operation kind.
    pub operation: OperationKind,
    /// Wall-clock timestamp when the event was recorded.
    pub wall_time: WallTimeMs,
    /// Monotonic journal sequence number assigned on append.
    pub sequence: Option<u64>,
    /// Typed domain payload.
    pub payload: E,
    /// Optional cryptographic commitment digest.
    pub commitment: Option<Digest32>,
}

/// Receipt returned after appending a single event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JournalReceipt {
    /// Appended event identifier.
    pub event_id: EventId,
    /// Assigned sequence number.
    pub sequence: u64,
}

/// Receipt returned after appending a batch of events.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BatchReceipt {
    /// Number of events persisted.
    pub count: usize,
    /// First assigned sequence number, if non-empty.
    pub first_sequence: Option<u64>,
    /// Last assigned sequence number, if non-empty.
    pub last_sequence: Option<u64>,
}

/// Query parameters for reading events from a journal.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct JournalQuery {
    /// Inclusive starting sequence number.
    pub from_sequence: Option<u64>,
    /// Filter by operation identifier.
    pub operation_id: Option<OperationId>,
    /// Filter by correlation identifier.
    pub correlation_id: Option<CorrelationId>,
    /// Maximum number of events to return.
    pub limit: Option<usize>,
}

/// Errors returned by [`Journal`] operations.
#[derive(Debug, Error)]
pub enum JournalError {
    /// Schema identifier was empty or contained control characters.
    #[error("invalid journal schema identifier")]
    InvalidSchema,
    /// Operation was cancelled before completion.
    #[error("journal operation cancelled")]
    Cancelled,
    /// Operation exceeded its deadline.
    #[error("journal operation timed out")]
    Timeout,
    /// Underlying storage append or query failed.
    #[error("journal persistence failed: {message}")]
    Persistence {
        /// Human-readable error summary.
        message: String,
    },
    /// Integrity check failed while reading or appending.
    #[error("journal integrity verification failed")]
    IntegrityFailure,
}

impl ClassifiedError for JournalError {
    fn class(&self) -> FailureClass {
        match self {
            Self::InvalidSchema => FailureClass::InvalidInput,
            Self::Cancelled => FailureClass::Cancelled,
            Self::Timeout => FailureClass::Timeout,
            Self::Persistence { .. } => FailureClass::PersistenceFailure,
            Self::IntegrityFailure => FailureClass::IntegrityFailure,
        }
    }

    fn retryable(&self) -> bool {
        self.class().is_default_retryable()
    }
}

/// Durable append-only event journal port.
pub trait Journal<E>: Send + Sync + 'static {
    /// Appends a single event envelope to the journal.
    fn append<'a>(
        &'a self,
        event: &'a EventEnvelope<E>,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<JournalReceipt, JournalError>>;

    /// Appends a batch of event envelopes atomically.
    fn append_batch<'a>(
        &'a self,
        events: &'a [EventEnvelope<E>],
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<BatchReceipt, JournalError>>;

    /// Queries persisted events matching `query`.
    fn query<'a>(
        &'a self,
        query: JournalQuery,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<Vec<EventEnvelope<E>>, JournalError>>;
}

/// Records intent before executing an irreversible external side effect:
/// `validate request -> append intent event -> execute external side effect -> append completion/failure -> return receipt`.
pub trait IntentRecorder<E>: Send + Sync {
    /// Appends an intent event prior to executing an irreversible external action.
    fn record_intent<'a>(
        &'a self,
        event: &'a EventEnvelope<E>,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<JournalReceipt, JournalError>>;
}

/// Records completion or failure after an irreversible external side effect.
pub trait CompletionRecorder<E>: Send + Sync {
    /// Appends a completion or failure event for a previously recorded intent.
    fn record_completion<'a>(
        &'a self,
        event: &'a EventEnvelope<E>,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<JournalReceipt, JournalError>>;
}

/// Records durable state mutations:
/// - Local durable state mutation: `validate -> compute next state -> save atomic snapshot -> append state-changed event -> publish in-memory state`.
/// - Journal-as-source-of-truth: `validate -> append domain event -> apply event to projection -> checkpoint projection`.
pub trait MutationRecorder<E>: Send + Sync {
    /// Appends a domain or state-changed event according to the module's persistence contract.
    fn record_mutation<'a>(
        &'a self,
        event: &'a EventEnvelope<E>,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<JournalReceipt, JournalError>>;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn schema_id_rejects_empty_and_control() {
        assert!(SchemaId::parse("").is_err());
        assert!(SchemaId::parse("bad\0schema").is_err());
        assert_eq!(SchemaId::parse("obligation.v1").unwrap().as_str(), "obligation.v1");
    }
}
