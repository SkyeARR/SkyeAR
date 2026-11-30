# core-error

## Responsibility

Defines the workspace error taxonomy (`ClassifiedError`, `FailureClass`) separating retryable transient errors from permanent/policy rejections.

## Inputs

- Domain and port error types

## Outputs

- `FailureClass` and `retryable()` classifications

## Must not

- Depend on I/O, network, or concrete runtime crates
- Classify `PolicyRejected` as retryable

## Durability requirements

Stateless error classification traits and enums.

## Failure behavior

Pure classification; never panics.

## Public API

`ClassifiedError`, `FailureClass`.

## Dependencies

`core-types`.

## Testing obligations

Classification mapping and retryability invariant tests.
