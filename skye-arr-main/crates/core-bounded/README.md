# core-bounded

## Responsibility

Provides bounded collections and capacity-enforced data structures to prevent unbounded memory growth.

## Inputs

- Bounded capacity limits and pushed items

## Outputs

- Bounded containers with deterministic eviction or rejection

## Must not

- Allow unbounded heap growth
- Panic on full capacity

## Durability requirements

In-memory bounded structures; serialization supported via `serde`.

## Failure behavior

Returns explicit capacity errors or evicts deterministically according to container semantics.

## Public API

Bounded collection types and capacity error types.

## Dependencies

`serde`, `thiserror`.

## Testing obligations

Capacity boundary, eviction order, and serialization round-trip tests.
