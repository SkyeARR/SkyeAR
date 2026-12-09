# Sensory Layer (research)

This layer is research only. It sits behind the existing ports and does not bypass the safety pipeline, mission lock, or dual-signed integrity baseline.

- Secrets are loaded from the environment and immediately wrapped in `Zeroizing`. They are never hardcoded.
- The concrete exchange client lives in `adapters/sensory`. Domains depend only on `port-sensory`.
- Rate limiting and backoff are applied in the adapter.
- Any long-lived key material or signed decision must use the hybrid Ed25519 + ML-DSA-65 scheme already present in `adapter-integrity` (Argon2id sealed private bundle, domain separation, zeroize on drop).
- A failed journal write or missing evidence produces a Halt decision and does not transition state.
- Burn-rs (or any learned policy) is not a default dependency. A deterministic policy is the baseline; a learned model may be added later behind a feature flag and must still pass the same journal and integrity gates.
- TLS 1.3 is required of any HTTP client used by the adapter (rustls with modern defaults).

Residual risks:
- Environment variables can still be leaked by process listings or misconfigured containers. Prefer a sealed file or an external secret store for production.
- The stub client does not yet perform real exchange calls.
