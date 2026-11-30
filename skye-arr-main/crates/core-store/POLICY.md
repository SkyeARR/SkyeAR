# Policy: core-store

## Authority

Owns snapshot versioning, schema migrations, and atomic persistence contracts.

## Safety posture

Fail closed on corrupt snapshots, checksum mismatches, or missing migration paths.

## Inputs

Typed `Snapshot` structs and JSON payloads.

## Outputs

Validated/migrated snapshots or `SnapshotError` / `MigrationError`.

## Invariants

- Every snapshot carries an explicit schema name and monotonic version.
- Missing migration paths return `MigrationError::MissingPath` rather than guessing defaults.
- Atomic replacement never leaves a partially written primary snapshot.

## Persistence policy

### Durable before state change

All committed state snapshots.

### Best effort

None.

## Timeout policy

All async store operations accept `Deadline` and `Cancellation`.

## Retry policy

Transient I/O errors only, bounded by `Deadline`.

## Idempotency policy

Snapshot writes for the same version/state are idempotent.

## Error policy

Fail closed on validation or migration errors.

## Data retention

Retains current primary and durable backup snapshots per backend configuration.

## Secrets policy

Must never store unencrypted secrets in snapshots.

## Network policy

No network access.

## Shutdown policy

Complete in-flight atomic writes during `Flushing` before `Stopped`.

## Required tests

Migration chain tests, corrupt payload rejection, and atomic write verification.
