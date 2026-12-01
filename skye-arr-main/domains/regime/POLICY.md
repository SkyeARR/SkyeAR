# Policy: regime

## Authority

Owns market/system regime classification and hysteresis-confirmed regime transitions. It does not authorize or execute trades.

## Safety posture

Fail closed on invalid `RegimeRules`, stale inputs, or unrecoverable snapshot/journal errors.

## Inputs

`UpdateRegime` commands carrying `CommandContext` (`OperationId`, `Deadline`, `Cancellation`).

## Outputs

Deterministic `RegimeOutcome` and `RegimeContext` projections.

## Invariants

- Regime transitions require hysteresis confirmation per `core_policy::RegimePolicy`.
- Cooldowns and durations use monotonic time, never wall time.
- Transition history is bounded (`core-bounded`).
- Shutdown (`Draining`) rejects new `UpdateRegime` commands.

## Persistence policy

### Durable before state change

`RegimeEvent` journal entries and `RegimeSnapshot` atomic checkpoints.

### Best effort

Status/metric projections (`core-observability`).

## Timeout policy

All `UpdateRegime` operations respect `CommandContext::deadline` and `cancellation`.

## Retry policy

Transient store/journal failures may be retried within `Deadline`; `PolicyRejected` errors are never retryable.

## Idempotency policy

Commands are deduplicated by `OperationId`.

## Error policy

Returns `RegimeError` implementing `ClassifiedError`; never panics.

## Data retention

Bounded transition history in memory; snapshots and journal entries retained per store/journal backend.

## Secrets policy

No access to secrets.

## Network policy

No direct network access.

## Shutdown policy

Follows `core-lifecycle`: drains active updates, flushes snapshot/journal, and transitions to `Stopped`.

## Required tests

Hysteresis boundary tests, monotonic clock tests, snapshot migration/recovery tests, and shutdown drain tests.
