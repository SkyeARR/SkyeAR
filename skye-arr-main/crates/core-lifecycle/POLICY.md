# Policy: core-lifecycle

## Authority

Governs component startup, operation admission gating, and coordinated shutdown.

## Safety posture

Fail closed on admission once draining or shutting down; never allow new work after `Draining`.

## Inputs

Lifecycle transition commands and `ShutdownRequest`.

## Outputs

Watchable `LifecycleState` updates and gate results.

## Invariants

- Terminal states (`Stopped`, `Failed`) never transition back to `Running`.
- `Draining` rejects all new operations immediately.
- Shutdown is idempotent and bounded by `drain_timeout`.

## Persistence policy

Triggers `Flushing` phase; delegates actual persistence to component stores/journals.

## Timeout policy

Draining is bounded by `ShutdownRequest::drain_timeout` using monotonic time.

## Retry policy

Not applicable; lifecycle transitions are deterministic.

## Idempotency policy

Repeated shutdown requests converge to the same terminal state without error.

## Error policy

Unrecoverable startup/flush failures transition the component to `Failed`.

## Data retention

In-memory state only.

## Secrets policy

No access to secrets.

## Network policy

No network access.

## Shutdown policy

Defines the workspace shutdown contract (see `policies/lifecycle.md`).

## Required tests

Full state machine transition tests, concurrent drain/admission tests, and timeout tests.
