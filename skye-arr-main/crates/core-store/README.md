# core-store

## Responsibility

Provides versioned snapshot persistence, schema migration registry, and atomic replacement contracts.

## Inputs

- Versioned `Snapshot` payloads
- `Deadline` and `Cancellation` handles

## Outputs

- Persisted or migrated snapshots
- `SnapshotError` and `MigrationError`

## Must not

- Mutate primary state in place without atomic replacement
- Silently discard unmigrated or corrupt snapshots
- Hold state locks across disk I/O

## Durability requirements

Atomic write-and-replace semantics with versioned schema verification.

## Failure behavior

Returns `SnapshotError` or `MigrationError` when validation or migration paths are missing; never falls back to unvalidated state.

## Public API

`SnapshotError`, `MigrationError`, `Snapshot`, and migration registry traits.

## Dependencies

`core-error`, `core-resilience`, `core-time`, `serde`, `serde_json`, `thiserror`.

## Testing obligations

Round-trip serialization, missing migration path rejection, and atomic replacement tests.
