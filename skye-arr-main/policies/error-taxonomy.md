# Central Policy: Error Taxonomy

## Rules

- All domain and port errors must implement `ClassifiedError` (`core-error`) with an explicit `FailureClass` and `retryable()` determination.
- `PolicyRejected` and validation errors are never retryable.
- Transient I/O or RPC errors may be retried only within bounded `Deadline` and `RetryPolicy` limits.
- Panicking (`unwrap`, `expect`, `panic!`) is denied workspace-wide.
