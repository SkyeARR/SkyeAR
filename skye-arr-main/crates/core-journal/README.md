# core-journal

## Responsibility

Defines the event journaling port, versioned envelopes (`SchemaId`), and explicit transaction-ordering contracts.

## Inputs

- Domain and execution events with `CorrelationId`, `OperationId`, `EventId`, and `WallTimeMs`
- `Deadline` and `Cancellation` handles

## Outputs

- Durable append acknowledgments
- `Digest32` commitment chain links
- `JournalError`

## Must not

- Hold state locks across journal I/O
- Drop durable events silently
- Modify event payloads after commitment

## Durability requirements

See [`policies/journal-durability.md`](../../policies/journal-durability.md).

## Failure behavior

Propagates `JournalError` with explicit `FailureClass` and retryability; callers fail closed on durable write failure.

## Public API

`SchemaId`, `JournalError`, and journal envelope/port traits.

## Dependencies

`core-error`, `core-integrity`, `core-resilience`, `core-time`, `core-types`, `serde`, `thiserror`.

## Testing obligations

Schema validation tests, commitment-chain ordering tests, and timeout/cancellation tests.
