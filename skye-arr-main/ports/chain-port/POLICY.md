# Policy: chain-port

## Authority

Defines the abstract contract for staged blockchain execution. Implementations may execute only authorized plans.

## Safety posture

Fail closed on stale quotes, missing authorization, expired deadlines, or ambiguous transaction state.

## Inputs

Authorized execution plans with `OperationId`, `Deadline`, and `Cancellation`.

## Outputs

Transaction receipts, confirmation status, or `ClassifiedError`.

## Invariants

- UTXO and account-based execution flows remain strictly separated.
- No raw signal reaches a chain adapter.
- Fee and slippage bounds cannot be widened by an adapter.

## Persistence policy

### Durable before state change

Nonce and UTXO reservation intents must be persisted before broadcast.

### Best effort

RPC latency and node health metrics.

## Timeout policy

Every RPC/submission call must respect the caller's `Deadline` and `Cancellation`.

## Retry policy

Only idempotent reads and explicitly retryable transient RPC errors may be retried.

## Idempotency policy

Keyed by `OperationId` to prevent duplicate transaction broadcast.

## Error policy

Fail closed on uncertain broadcast outcomes until reconciliation confirms or expires.

## Data retention

Port is stateless; implementations retain reservation state until settlement.

## Secrets policy

Port traits never handle raw private keys; signing is delegated to isolated signing services.

## Network policy

Implementations may contact only approved chain RPC endpoints.

## Shutdown policy

Drain active submissions and release reservations cleanly before `Stopped`.

## Required tests

Mock port tests covering deadline expiration, cancellation, and duplicate `OperationId` handling.
