# chain-port

## Responsibility

Defines the staged blockchain execution port separating UTXO and account-based transactions cleanly.

## Inputs

- Authorized execution commands, `ChainId`, `AssetId`, `OperationId`, `Deadline`, `Cancellation`

## Outputs

- Staged transaction results, confirmations, and classified port errors

## Must not

- Generate trading signals or strategy proposals
- Bypass risk/safety authorization
- Widen fee or slippage limits

## Durability requirements

Implementations must persist nonce or UTXO reservations before acknowledging allocation.

## Failure behavior

Fail closed on ambiguous submission or expired `Deadline`; classify errors via `ClassifiedError`.

## Public API

`ChainId`, `AssetId`, and staged chain execution port traits.

## Dependencies

`core-error`, `core-fixed`, `core-resilience`, `core-time`, `core-types`, `serde`, `thiserror`.

## Testing obligations

Contract tests for UTXO/account separation, timeout handling, and error classification.
