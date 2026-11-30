# Central Policy: Time and Clocks

## Rules

- Use **monotonic time** (`MonotonicInstant`, `Deadline`) for durations, cooldowns, timeouts, and latency measurement.
- Use **wall time** (`WallTimeMs`) only for external timestamps, observation metadata, and human-readable audit logs.
- Never use wall-clock differences to measure elapsed duration or enforce cooldowns.
- Reject or flag stale observations when wall-clock skew exceeds configured bounds.
