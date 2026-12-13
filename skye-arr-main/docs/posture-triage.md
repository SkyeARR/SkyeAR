# Posture triage

Audit of the workspace on branch `desk-roles`. This file is the record SkyeAR
owns. It is not a claim that every historical alert is closed on the default
branch: GitHub keeps an alert open until a scan of `main` no longer reproduces
it.

## Reorg

135 Rust sources were reviewed. They were not moved.

- Historical adapter module names stay (`Bitcoinchainadapter`, `EthChainAdapter`,
  `Etherumadapter`, `SolanaChainAdapter`, `SolanaShredAdapter`, `ChainExecutionAdapter`).
- Domains do not depend on adapters. `adapter-model` depends only on
  `port-model`, so the desk store cannot call safety, risk, or the watchdog.
- `bins/skye` already composes those crates. `app.rs` is the chain-port surface
  `memory.rs` uses. `adapter_registry.rs`, `bootstrap.rs`, and
  `integration_manager.rs` are the retained refuse surface (`allow(dead_code)`
  because the binary does not call every method). They are not unused files
  and they were not deleted.
- `domains/observe/src/metrics_e.rs` and `domains/execution/src/transm.rs` each
  keep an unused `unix_ms`. Those are duplicate clocks, not logic worth
  wiring. Left in place.
- `desk.rs` stays the event store, the monotonic clock, and the artifact
  budget. The free-text policy that used to live only there is now
  `port_model::untrusted_reason`. The mind router, mind adapter, advisor,
  hypothesis engine, and dual-persona agent call that function before a model
  is invoked. A refused string is not stored and not sent.

## Open code-scanning alerts

| Alert | CWE | What was still true | Disposition |
| --- | --- | --- | --- |
| 50 `dry_run.rs` | 345 authenticity | Transcript digest is already length-prefixed (`Sha256Digest::digest`). Manifest canonical bytes were still `path=digest\n`, so `a` / `b\nc=d` aliased `a=b` / `c=d`. | Fixed. Manifest bytes are `mission-manifest/v2` and length-prefixed. |
| 39 `high_quality_chain_connection.rs` | 532 sensitive log | Userinfo stripping existed on that one function. `rpc_selector` did not strip userinfo, and short secret-shaped path segments survived both. | Fixed. One `redact_endpoint` serves both status paths. |
| 38 `poracle.rs` | 636 fail open | `get_price` already checked the degradation lock. A cache miss still returned a principal without classifying it, including a quote that should have locked the hierarchy. | Fixed. `get_price` admits the principal with the same lock as `get_fair_value`. A static fallback is not returned in place of that lock. |

## Still not closed, on purpose

- Stale-cache window inside `cache_stale` is the oracle's documented grace. It is not a desk lesson. A locked symbol does not read the cache.
- A fallback price is still possible when there is no principal and the hierarchy is not locked. That is the module contract. It cannot bypass a lock.
- Clippy `-D warnings` is not clean. `unwrap` / `expect` / `panic` remain.
- `FS_APPEND_FL` is still not required at check time. Owner rewind while the process is down is possible if the kernel refuses the flag.
- `core_pq_adapter` is compiled again. It no longer wraps a `core_pq` crate
  that is not in the workspace, and it no longer imports the dashboard.
  It verifies Ed25519 + ML-DSA-65 seals through `adapter-integrity`.
  `skye` runs that verifier from the historical bootstrap, registry, and
  integration manager. The boot check is a self-test, not an operator
  baseline, and it still does not send. Shred leader signatures were not added.
- Pattern filters do not catch a paraphrase that avoids the needles. That residual is recorded, not claimed solved. The model is still not the source of truth: Reflect must say `APPROVE` exactly, and a role cannot send.

## Prompt injection

| Surface | Class | Handling |
| --- | --- | --- |
| Desk artifact payload | certain | Refused. Zero-width and collapsed whitespace do not hide `ignore previous`. |
| `MindRouter::call` | certain | Refused before queue and before `generate`. Provider text that matches is dropped and not returned. |
| Mind adapter assess / pattern / reflect | certain | Stays on the heuristic. The router is not called. |
| Mind advisor and hypothesis prompt | certain | Baseline or empty. The composed prompt is not sent. |
| Dual-persona objective, executor text, observer text, `EXECUTE:` command | certain | Objective returns an error. Model or command text is not stored, not shown to the other persona, and not executed. |
| Gateway and MCP `invoke` bodies | possible | These are tool calls, not model prompts. They were not given the model gate. A body is still not a send authority. |
| Paraphrase and encoded payloads | maybe | Not matched. Fail closed only when a needle, a secret shape, or a control byte is present. |

Secrets and email-shaped tokens use the same function. They are not written into desk memory and not handed to a provider.
