# regime

## Responsibility

Implements the market and system regime detection domain with hysteresis confirmation (`RegimeService`).

## Inputs

- `UpdateRegime` commands with `CommandContext`
- `RegimeConfig` and `RegimeRules` (`core_policy::RegimePolicy`)

## Outputs

- `RegimeOutcome`, `RegimeContext`, `RegimeTransition`
- `RegimeEvent` (journaled) and `RegimeSnapshot` (persisted)

## Must not

- Sign or broadcast transactions
- Use wall-clock time for hysteresis cooldowns
- Mutate state without journaling/snapshot contracts

## Durability requirements

Persists `RegimeSnapshot` atomically (`core-store`) and journals `RegimeEvent` (`core-journal`).

## Failure behavior

Fails closed on invalid policy/config or persistence failure (`RegimeError`).

## Public API

`RegimeService`, `RegimeConfig`, `RegimeRules`, `RegimeContext`, `RegimeKind`, `RegimeTransition`, `RegimeOutcome`, `UpdateRegime`, `RegimeEvent`, `RegimeSnapshot`, `RegimeError`.

## Dependencies

`core-bounded`, `core-error`, `core-fixed`, `core-journal`, `core-lifecycle`, `core-observability`, `core-policy`, `core-resilience`, `core-store`, `core-time`, `core-types`, `serde`, `thiserror`.

## Testing obligations

Hysteresis confirmation, monotonic cooldown, snapshot recovery, and lifecycle shutdown tests.
