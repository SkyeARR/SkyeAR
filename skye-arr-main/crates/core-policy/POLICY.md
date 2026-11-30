# Policy: core-policy

## Authority

This crate validates and versions declarative policy documents. It does not authorize execution or mutate runtime state.

## Safety posture

Fail closed on any malformed, out-of-range, or contradictory policy field.

## Inputs

Untrusted configuration/policy data implementing `PolicyDocument`.

## Outputs

Validated policy structs or non-retryable `PolicyError`.

## Invariants

- `PolicyVersion` is strictly monotonic.
- Every `PolicyError` classifies as `FailureClass::PolicyRejected` with `retryable() == false`.
- No `unsafe` code; no panics.

## Persistence policy

Stateless; persistence is delegated to callers (`core-store` / `core-journal`).

## Timeout policy

Pure synchronous validation; no external calls.

## Retry policy

Validation failures are never retryable.

## Idempotency policy

Validation is pure and deterministic.

## Error policy

Fail closed (`Err(PolicyError)`).

## Data retention

In-memory only for the lifetime of the validated struct.

## Secrets policy

Must never access, store, or log secrets.

## Network policy

No network access.

## Shutdown policy

Stateless; no shutdown hooks required.

## Required tests

Boundary validation tests for all numeric/fixed-point policy thresholds and `ClassifiedError` invariants.
