# model-port

## Responsibility

Defines the provider-agnostic model inference port (`ModelCapability`, `ModelId`) for generation, embeddings, and classification.

## Inputs

- Inference requests with `CorrelationId`, `OperationId`, `Deadline`, `Cancellation`

## Outputs

- Structured inference responses or classified port errors

## Must not

- Authorize or execute chain transactions
- Access signing keys or production secrets outside provider auth

## Durability requirements

Stateless inference port; callers journal proposals if required.

## Failure behavior

Respects `Deadline` and `Cancellation`; classifies provider errors via `ClassifiedError`.

## Public API

`ModelCapability` and model port traits.

## Dependencies

`core-error`, `core-resilience`, `core-time`, `core-types`, `serde`, `serde_json`, `thiserror`.

## Testing obligations

Capability routing, timeout/cancellation, and error classification tests.
