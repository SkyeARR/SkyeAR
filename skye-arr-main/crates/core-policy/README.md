# core-policy

## Responsibility

Owns validated, versioned policy documents (`PolicyDocument`, `PolicyVersion`) separated from domain state machines.

## Inputs

- Raw configuration/policy payloads
- Policy version metadata

## Outputs

- Validated `PolicyDocument` instances
- `PolicyError` (`FailureClass::PolicyRejected`, non-retryable)

## Must not

- Mutate domain or execution state
- Perform network or disk I/O
- Access secrets

## Durability requirements

Policy documents are immutable once validated and versioned; active versions are recorded by consuming domains.

## Failure behavior

Fails closed on any validation error with `PolicyError`.

## Public API

`PolicyVersion`, `PolicyError`, `PolicyDocument`, and domain policy types.

## Dependencies

`core-error`, `core-fixed`, `core-types`, `serde`, `thiserror`.

## Testing obligations

Unit tests covering valid/invalid policy bounds, version ordering, and error classification.
