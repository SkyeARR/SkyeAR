# Central Policy: Lifecycle

## Rules

- All long-lived components must follow the `core-lifecycle` state machine: `Created -> Starting -> Running -> Draining -> Flushing -> Stopped` (or `Failed`).
- Entering `Draining` immediately rejects new operations while allowing in-flight work to complete up to `drain_timeout`.
- Shutdown must be idempotent and never invoke `std::process::exit`.
- Flush/persistence must complete before transitioning to `Stopped`.
