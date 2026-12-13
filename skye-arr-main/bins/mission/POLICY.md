operator

This binary wires adapters and does not reimplement a domain rule. It calls `domain-mission`. Dry-run verifies the Ed25519 + ML-DSA-65 baseline through `adapter-integrity` and does not open a sandbox or a chain client. A request without `--dry-run` exits as a configuration error.



Posture: Dry-run verifies Ed25519 + ML-DSA-65 and does not open a sandbox or a chain client. Any other invocation exits as a configuration error before that runner.
