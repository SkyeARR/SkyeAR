//! Semantic identifiers and shared primitive wrappers with zero I/O.

#![forbid(unsafe_code)]

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;
use uuid::Uuid;

/// Maximum allowed byte length for validated identifiers.
pub const MAX_IDENTIFIER_LEN: usize = 128;

/// Validation error returned when constructing a semantic identifier.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum IdError {
    /// Identifier input was empty.
    #[error("identifier must not be empty")]
    Empty,
    /// Identifier contained a control character.
    #[error("identifier must not contain control characters")]
    ControlCharacter,
    /// Identifier exceeded the maximum encoded byte length.
    #[error("identifier length {actual} exceeds maximum {max}")]
    TooLong {
        /// Maximum allowed byte length.
        max: usize,
        /// Actual byte length provided.
        actual: usize,
    },
}

fn validate_identifier(value: String) -> Result<String, IdError> {
    if value.is_empty() {
        return Err(IdError::Empty);
    }
    if value.chars().any(char::is_control) {
        return Err(IdError::ControlCharacter);
    }
    if value.len() > MAX_IDENTIFIER_LEN {
        return Err(IdError::TooLong {
            max: MAX_IDENTIFIER_LEN,
            actual: value.len(),
        });
    }
    Ok(value)
}

macro_rules! define_id_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
        pub struct $name(String);

        impl $name {
            /// Validates and parses an externally supplied identifier.
            pub fn parse(value: impl Into<String>) -> Result<Self, IdError> {
                validate_identifier(value.into()).map(Self)
            }

            /// Generates a new time-ordered UUIDv7 identifier.
            pub fn new_generated() -> Self {
                Self(Uuid::now_v7().to_string())
            }

            /// Returns the identifier as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::parse(raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

define_id_type!(
    /// Unique identifier for a domain or system event.
    EventId
);

define_id_type!(
    /// Identifier correlating related operations across boundaries.
    CorrelationId
);

define_id_type!(
    /// Unique identifier for an individual operation execution.
    OperationId
);

define_id_type!(
    /// Identifier for a logical system component.
    ComponentId
);

/// Wall-clock timestamp expressed in Unix epoch milliseconds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WallTimeMs(u64);

impl WallTimeMs {
    /// Zero Unix epoch timestamp.
    pub const ZERO: Self = Self(0);

    /// Creates a `WallTimeMs` from Unix epoch milliseconds.
    pub const fn new(ms: u64) -> Self {
        Self(ms)
    }

    /// Returns the underlying milliseconds value.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Adds a millisecond delta, returning `None` on overflow.
    pub const fn checked_add_ms(self, delta_ms: u64) -> Option<Self> {
        match self.0.checked_add(delta_ms) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Subtracts an earlier timestamp, saturating at zero.
    pub const fn saturating_sub_ms(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

/// Monotonic duration wrapper for elapsed-time and timeout calculations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct MonotonicDuration(Duration);

impl MonotonicDuration {
    /// Zero duration.
    pub const ZERO: Self = Self(Duration::ZERO);

    /// Creates a `MonotonicDuration` from a standard [`Duration`].
    pub const fn from_duration(duration: Duration) -> Self {
        Self(duration)
    }

    /// Creates a `MonotonicDuration` from milliseconds.
    pub const fn from_millis(millis: u64) -> Self {
        Self(Duration::from_millis(millis))
    }

    /// Returns the underlying [`Duration`].
    pub const fn as_duration(self) -> Duration {
        self.0
    }
}

/// High-level classification of system operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum OperationKind {
    /// Signal or anomaly detection.
    Detect,
    /// Risk or state assessment.
    Assess,
    /// Action or execution planning.
    Plan,
    /// Durable state persistence.
    Persist,
    /// External message or transaction broadcast.
    Broadcast,
    /// Confirmation or finality tracking.
    Confirm,
    /// Post-hoc reflection.
    Reflect,
    /// Prompt or policy evolution.
    Evolve,
    /// Buffer or journal flush.
    Flush,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn identifier_validation_rejects_empty_control_and_oversized() {
        assert_eq!(EventId::parse(""), Err(IdError::Empty));
        assert_eq!(CorrelationId::parse("bad\nid"), Err(IdError::ControlCharacter));
        let oversized = "a".repeat(MAX_IDENTIFIER_LEN + 1);
        assert!(matches!(
            OperationId::parse(oversized),
            Err(IdError::TooLong { .. })
        ));
    }

    #[test]
    fn generated_identifiers_are_valid() {
        let id = ComponentId::new_generated();
        assert!(!id.as_str().is_empty());
        assert_eq!(ComponentId::parse(id.as_str()).unwrap(), id);
    }
}
