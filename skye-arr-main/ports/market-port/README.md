# market-port

## Responsibility

Defines the market data port for quotes (`MarketQuote`), liquidity, volatility, and pressure readings.

## Inputs

- Asset symbols/pairs, `Deadline`, `Cancellation`

## Outputs

- `MarketQuote` (with `NativePrice` and `WallTimeMs` observation timestamp) and liquidity snapshots

## Must not

- Execute trades or sign transactions
- Use floating-point prices

## Durability requirements

Read-only market observation port; no durable state required.

## Failure behavior

Returns classified port errors on stale, missing, or timed-out market data.

## Public API

`MarketQuote` and market data port traits.

## Dependencies

`core-error`, `core-fixed`, `core-resilience`, `core-time`, `core-types`, `serde`, `thiserror`.

## Testing obligations

Quote deserialization, staleness/timestamp validation, and timeout tests.
