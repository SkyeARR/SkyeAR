# Policy: core-journal

## Authority

Owns the event journaling contract and envelope schema validation.

## Safety posture

Fail closed when durable journal appends fail, time out, or encounter invalid schemas.

## Inputs

Structured domain events and `SchemaId` identifiers.

## Outputs

Ordered, digest-linked journal envelopes or `JournalError`.

## Invariants

- `SchemaId` is non-empty and contains no control characters.
- Commitment chains link sequentially via `Digest32`.
- State locks are never held across journal I/O.

## Persistence policy

### Durable before state change

All committed domain, authorization, and reservation events.

### Best effort

None within `core-journal` itself; best-effort telemetry belongs in `core-observability`.

## Timeout policy

Every append accepts a `Deadline` and `Cancellation` token.

## Retry policy

Only transient I/O failures marked `retryable() == true` may be retried within the caller's `Deadline`.

## Idempotency policy

Duplicate writes are keyed by `OperationId` / `EventId`.

## Error policy

Fail closed on `InvalidSchema` or unacknowledged durable writes.

## Data retention

Append-only; retention and compaction are governed by the concrete storage backend.

## Secrets policy

Must never log or persist raw secret material in journal payloads.

## Network policy

No direct network access unless implemented by a remote journal adapter.

## Shutdown policy

Flush pending journal entries before lifecycle transition to `Stopped`.

## Required tests

Schema rejection, ordering/digest verification, and deadline expiration tests.
