# core-lifecycle

## Responsibility

Manages the component lifecycle state machine (`LifecycleState`), operation gating, and coordinated shutdown.

## Inputs

- Startup and `ShutdownRequest` signals (`reason`, `drain_timeout`)
- In-flight operation guards

## Outputs

- `LifecycleState` transitions (`Created -> Starting -> Running -> Draining -> Flushing -> Stopped | Failed`)
- Operation gate admission/rejection

## Must not

- Call `std::process::exit`
- Accept new operations once `Draining` begins
- Transition to `Stopped` before draining/flushing completes

## Durability requirements

Coordinated `Flushing` phase must complete before terminal `Stopped` state.

## Failure behavior

Transitions to `Failed` on unrecoverable startup or shutdown errors.

## Public API

`LifecycleState`, `ShutdownRequest`, and lifecycle coordinator types.

## Dependencies

`core-error`, `core-time`, `core-types`, `thiserror`, `tokio`.

## Testing obligations

State transition validity, drain timeout enforcement, and idempotent shutdown tests.
