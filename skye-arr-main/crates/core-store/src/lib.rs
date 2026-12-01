//! Versioned snapshot persistence, migration registry, and atomic replacement contracts.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_resilience::{Cancellation, Deadline};
use core_time::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use thiserror::Error;

/// Error returned when validating a [`Snapshot`].
#[derive(Clone, Debug, Eq, PartialEq, Error)]
#[error("snapshot validation failed: {reason}")]
pub struct SnapshotError {
    /// Validation failure reason.
    pub reason: String,
}

/// Error returned during snapshot schema migration.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum MigrationError {
    /// No migration path exists between the stored version and target version.
    #[error("missing migration for schema {schema} from version {from_version} to {to_version}")]
    MissingPath {
        /// Snapshot schema name.
        schema: String,
        /// Version found on disk.
        from_version: u32,
        /// Target version expected by the application.
        to_version: u32,
    },
    /// Migration step rejected or failed to transform the JSON payload.
    #[error("migration failed: {reason}")]
    TransformFailed {
        /// Failure reason.
        reason: String,
    },
}

/// Error returned by [`AtomicStore`] operations.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Snapshot validation failed before save or after load.
    #[error(transparent)]
    Validation(#[from] SnapshotError),
    /// Schema migration failed during load.
    #[error(transparent)]
    Migration(#[from] MigrationError),
    /// Operation was cancelled.
    #[error("store operation cancelled")]
    Cancelled,
    /// Operation exceeded its deadline.
    #[error("store operation timed out")]
    Timeout,
    /// Underlying I/O or serialization failure.
    #[error("store persistence failed: {message}")]
    Persistence {
        /// Human-readable failure summary.
        message: String,
    },
}

impl ClassifiedError for StoreError {
    fn class(&self) -> FailureClass {
        match self {
            Self::Validation(_) => FailureClass::InvalidInput,
            Self::Migration(_) => FailureClass::IntegrityFailure,
            Self::Cancelled => FailureClass::Cancelled,
            Self::Timeout => FailureClass::Timeout,
            Self::Persistence { .. } => FailureClass::PersistenceFailure,
        }
    }

    fn retryable(&self) -> bool {
        self.class().is_default_retryable()
    }
}

/// Versioned, self-validating snapshot data structure.
pub trait Snapshot: Serialize + DeserializeOwned + Send + Sync {
    /// Stable schema identifier for this snapshot type.
    const SCHEMA: &'static str;
    /// Current schema version.
    const VERSION: u32;

    /// Validates domain invariants after deserialization or before persistence.
    fn validate(&self) -> Result<(), SnapshotError>;
}

/// Origin from which a snapshot was recovered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotOrigin {
    /// Loaded directly from the primary snapshot file.
    Primary,
    /// Recovered from the backup snapshot file.
    Backup,
    /// Loaded from an older schema version and migrated.
    Migrated {
        /// Original schema version prior to migration.
        from_version: u32,
    },
}

/// Snapshot loaded from an [`AtomicStore`] along with recovery metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedSnapshot<T> {
    /// Deserialized and validated snapshot.
    pub snapshot: T,
    /// Recovery origin.
    pub origin: SnapshotOrigin,
    /// Schema version of the returned snapshot.
    pub version: u32,
}

/// Receipt returned after atomically saving a snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotReceipt {
    /// Schema version persisted.
    pub version: u32,
    /// Serialized byte size.
    pub bytes_written: usize,
}

/// Atomic snapshot persistence port.
pub trait AtomicStore<T: Snapshot>: Send + Sync + 'static {
    /// Loads and validates the latest snapshot, returning `None` if no snapshot exists yet.
    fn load<'a>(
        &'a self,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<Option<LoadedSnapshot<T>>, StoreError>>;

    /// Atomically persists `snapshot` (serialize -> temp sibling -> sync -> rotate backup -> rename -> sync dir).
    fn save<'a>(
        &'a self,
        snapshot: &'a T,
        deadline: Deadline,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<SnapshotReceipt, StoreError>>;
}

/// Single-step schema migration from `from_version` to `to_version`.
pub trait Migration: Send + Sync {
    /// Target schema identifier.
    fn schema(&self) -> &'static str;
    /// Source version.
    fn source_version(&self) -> u32;
    /// Destination version.
    fn to_version(&self) -> u32;
    /// Transforms a JSON snapshot payload from `from_version` to `to_version`.
    fn migrate(&self, value: serde_json::Value) -> Result<serde_json::Value, MigrationError>;
}

/// Registry of sequential [`Migration`] steps keyed by `(schema, from_version)`.
#[derive(Default)]
pub struct MigrationRegistry {
    steps: HashMap<(&'static str, u32), Box<dyn Migration>>,
}

impl MigrationRegistry {
    /// Creates an empty migration registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a migration step.
    pub fn register(&mut self, migration: Box<dyn Migration>) {
        let key = (migration.schema(), migration.source_version());
        self.steps.insert(key, migration);
    }

    /// Migrates `value` for `schema` from `from_version` up to `target_version`.
    pub fn migrate_to(
        &self,
        schema: &str,
        from_version: u32,
        target_version: u32,
        mut value: serde_json::Value,
    ) -> Result<serde_json::Value, MigrationError> {
        let mut current = from_version;
        while current < target_version {
            let step = self
                .steps
                .get(&(schema, current))
                .ok_or_else(|| MigrationError::MissingPath {
                    schema: schema.to_owned(),
                    from_version: current,
                    to_version: target_version,
                })?;
            value = step.migrate(value)?;
            if step.to_version() <= current {
                return Err(MigrationError::TransformFailed {
                    reason: "migration must advance version".to_owned(),
                });
            }
            current = step.to_version();
        }
        Ok(value)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    struct V1ToV2;

    impl Migration for V1ToV2 {
        fn schema(&self) -> &'static str {
            "regime"
        }

        fn source_version(&self) -> u32 {
            1
        }

        fn to_version(&self) -> u32 {
            2
        }

        fn migrate(
            &self,
            mut value: serde_json::Value,
        ) -> Result<serde_json::Value, MigrationError> {
            if let Some(obj) = value.as_object_mut() {
                obj.insert("migrated".to_owned(), serde_json::Value::Bool(true));
            }
            Ok(value)
        }
    }

    #[test]
    fn migration_registry_advances_versions() {
        let mut reg = MigrationRegistry::new();
        reg.register(Box::new(V1ToV2));
        let out = reg
            .migrate_to("regime", 1, 2, serde_json::json!({ "name": "test" }))
            .unwrap();
        assert_eq!(out["migrated"], serde_json::Value::Bool(true));
    }
}
