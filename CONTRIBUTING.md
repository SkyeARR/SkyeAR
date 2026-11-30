# Contributing to SkyeAR

SkyeAR is safety-critical research software. Contributions must preserve the rule
that proposals cannot reach a chain executor without successful risk evaluation,
safety authorization, and durable intent recording.

## Before opening a change

- Use Rust 1.85+ and edition 2024.
- Keep chain-specific code under `adapters/chain/`; do not introduce new root-level
  adapter modules.
- Add adversarial tests for rejection, errors, timeouts, and persistence failure at
  every boundary changed.
- Run `cargo fmt --check`, `cargo test --workspace`, and `cargo clippy --workspace`
  from `skye-arr-main/`.
- Document public APIs and subsystem policy changes alongside the code.
- Never include credentials, signing keys, seed phrases, or production endpoints.

## Review expectations

Changes to authorization order, persistence-before-broadcast, retry behavior, or
shutdown semantics require explicit tests and reviewer attention. Tests and
simulation code do not establish production readiness; deployment requires a
separate operational and security review.
