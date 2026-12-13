# Security

This repository is a research prototype of a closed desk. `skye` boots in memory, runs one safety pass, and exits. It does not broadcast. A capital ticket is a record that two control roles voted. It is not a send.

## Reporting a vulnerability

Use GitHub private vulnerability reporting on this repository (Security → Advisories). Do not open a public issue, pull request, or discussion for an unfixed vulnerability.

There is no security email in this tree. If private reporting is disabled on the repository, that is a configuration gap for the owner to turn on. It is not permission to disclose in public.

Give the commit, the file, and what an attacker can do that the code claims it refuses. Do not include a live key, a customer record, or a payload that only works against someone else's deployment.

## Threat model

Defended in this tree, by tests:

- A role approving its own strategy, or any role moving live capital.
- Model text after `APPROVE` that contains `EXECUTE:`. That path journals `shell_refused` and returns an error. It does not start a shell.
- An API key without the operator grant calling halt, lock, assess, step, backtest, explore, or a mission route.
- A fact whose available time is after the decision, or a chain fact with no block height.
- A Bitcoin send without a journal token, and a send after a selector error. The fallback client is not that send.
- A UTXO broadcast of a non-hex string, a stale balance reported as success, or an RPC confirm error collapsed into `false`.
- A hybrid flag set without a signature that verifies over that digest.
- A watchdog tip loaded when `FS_APPEND_FL` is missing.
- A price served from the static fallback when there is no principal market.

Not defended here:

- A local owner. They can read process memory and `/proc/<pid>/environ`, clear an append-only flag if the kernel lets them, and write `<root>/.quarantine` or `.watchdog_baseline.json`. Those root paths are not in the signed map.
- A paraphrase of an injection needle that avoids the phrases in `untrusted_reason`. Homoglyphs and one layer of base64 of those phrases are folded. The function is not a boundary by itself.
- A transport, signer, or model host that a fork adds later. Ports are contracts. This tree does not review an implementation it does not contain.
- Supply-chain bugs in crates. `Cargo.lock` is pinned by the lockfile. `cargo audit` is not run by the workflows on this repository. Run it before you depend on the lockfile.
- Landlock on `skye`. Confinement is `check` and `watch` in `codebase-watchdog` only.
- A hardware security module. The hybrid verifier checks Ed25519 and ML-DSA-65. It does not store, rotate, or isolate a live trading key.

## What a report will not change by itself

Opening live capital is not a vulnerability fix. A send still needs a signer outside this process, a confined runner, and a second person. Those are not in this tree.
