# core-integrity

## Responsibility

Provides cryptographic digests (`Digest32`), constant-time comparisons, and domain-separated commitment chains.

## Inputs

- Raw byte slices and previous `Digest32` links

## Outputs

- `Digest32` SHA-256 digests and commitment chain roots

## Must not

- Use non-constant-time equality for sensitive digest checks
- Perform network or disk I/O
- Access secrets

## Durability requirements

Stateless cryptographic primitives.

## Failure behavior

Infallible pure functions; no panics.

## Public API

`Digest32` and domain-separated hashing helpers.

## Dependencies

`serde`, `sha2`, `subtle`.

## Testing obligations

Deterministic digest vectors, `ZERO` root checks, and constant-time equality tests.
