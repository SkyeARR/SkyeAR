# Central Policy: Correlation ID

## Rules

- Every end-to-end flow carries one `CorrelationId` from observation through settlement.
- Each discrete mutating command carries a unique `OperationId` for idempotency and deduplication.
- Parent/child operations must preserve the root `CorrelationId`.
- All journal records, notifications, and structured telemetry must include `CorrelationId` when present.
