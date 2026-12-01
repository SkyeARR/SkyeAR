# core-fixed

## Responsibility

Provides deterministic fixed-point arithmetic types (`BasisPoints`, `MicroUsd`, `MultiplierPpm`, `Ppm`, `NativeAmount`, `NativePrice`) without floating-point rounding drift.

## Inputs

- Integer representations of financial and ratio quantities

## Outputs

- Checked fixed-point values and arithmetic results

## Must not

- Use `f32` or `f64` for financial, risk, or policy calculations
- Panic on overflow/underflow

## Durability requirements

Stateless value types with `serde` support.

## Failure behavior

Uses checked arithmetic and returns explicit errors on overflow or invalid bounds.

## Public API

Fixed-point newtypes and arithmetic error types.

## Dependencies

`serde`, `thiserror`.

## Testing obligations

Overflow/underflow, rounding, and serialization tests.
