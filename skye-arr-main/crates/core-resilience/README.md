# core-resilience

## Responsibility

Provides `CommandContext`, monotonic `Deadline` enforcement, cooperative `Cancellation`, and resilience primitives.

## Inputs

- `OperationId`, `CorrelationId`, `MonotonicInstant`, `Deadline`, `Cancellation`

## Outputs

- `CommandContext` and expiration/cancellation checks

## Must not

- Use wall-clock time for deadlines or elapsed durations
- Swallow cancellation signals

## Durability requirements

Stateless execution context primitives.

## Failure behavior

Marks expired deadlines and cancelled contexts deterministically.

## Public API

`CommandContext`, `Deadline`, `Cancellation`, and resilience helpers.

## Dependencies

`core-error`, `core-fixed`, `core-time`, `core-types`, `serde`, `thiserror`.

## Testing obligations

Deadline expiration, remaining-time saturation, and cancellation propagation tests.
