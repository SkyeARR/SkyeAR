# Central Policy: Journal Durability

## Durability classes

- **Durable before state change**: execution authorizations, final execution plans, UTXO/nonce reservations, regime transitions, and snapshot commits.
- **Best effort**: latency histograms, cache statistics, and routine health snapshots.

## Guarantees

- Events are ordered per stream/component using monotonic sequence numbers and cryptographic commitment chains (`core-integrity`).
- State locks must never be held across disk or journal I/O.
- Replay must be deterministic and idempotent with respect to `OperationId` and `EventId`.
