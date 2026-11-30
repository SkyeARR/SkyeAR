# notification-port

## Responsibility

Decouples domain alerts (`Notification`, `NotificationLevel`) from concrete notification engines.

## Inputs

- Structured `Notification` events (`Info`, `Warning`, `Critical`) with `ComponentId`, `CorrelationId`, `OperationId`, `WallTimeMs`

## Outputs

- Delivery status via `NotificationSink`

## Must not

- Block critical safety or execution paths
- Include raw secrets in notification payloads

## Durability requirements

Best-effort alerting; critical events are independently recorded in `core-journal`.

## Failure behavior

Returns classified errors without panicking or halting domain state machines.

## Public API

`NotificationLevel`, `Notification`, `NotificationSink`.

## Dependencies

`core-error`, `core-resilience`, `core-time`, `core-types`, `serde`, `thiserror`.

## Testing obligations

Severity serialization and sink error-handling tests.
