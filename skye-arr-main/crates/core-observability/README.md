# core-observability

## Responsibility

Provides structured metrics, health/status reporting, and telemetry primitives tied to `core-lifecycle`.

## Inputs

- Component health states, `CorrelationId`, and metric observations

## Outputs

- Serializable status snapshots and telemetry records

## Must not

- Block critical execution paths on telemetry sinks
- Leak secrets or credentials in logs or metrics

## Durability requirements

Best-effort telemetry; must not block durable state transitions.

## Failure behavior

Degrades gracefully if telemetry sinks are unavailable.

## Public API

Observability status, metric, and health types.

## Dependencies

`core-lifecycle`, `core-types`, `serde`.

## Testing obligations

Status serialization and non-blocking metric recording tests.
