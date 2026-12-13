# Posture triage

Audit of the workspace on branch `desk-roles`. This file is the record SkyeAR
owns. It is not a claim that every historical alert is closed on the default
branch: GitHub keeps an alert open until a scan of `main` no longer reproduces
it.

## File posture

Every Rust source and every policy or README in this tree now has a `Posture:`
line. The line says whether `skye` calls the file and whether a caller who is
not `skye` can still broadcast. Chain adapters can. The memory factories used
at boot cannot. SHA-256 is named as a digest wherever a file was using it as
if it were a signature. Clippy `-D warnings` is still not clean. This pass
did not rewrite function bodies except the boot path already on this branch.

135 Rust sources were reviewed. They were not moved.

- Historical adapter module names stay (`Bitcoinchainadapter`, `EthChainAdapter`,
  `Etherumadapter`, `SolanaChainAdapter`, `SolanaShredAdapter`, `ChainExecutionAdapter`).
- Domains do not depend on adapters. `adapter-model` depends only on
  `port-model`, so the desk store cannot call safety, risk, or the watchdog.
- `bins/skye` already composes those crates. `app.rs` is the chain-port surface
  `memory.rs` uses. `adapter_registry.rs`, `bootstrap.rs`, and
  `integration_manager.rs` are called from `lineage`. `allow(dead_code)` covers
  methods the boot path does not call. They were not deleted.
- `lineage` also calls the historical bodies that used to be name-only:
  Welford (two finite samples), one 1×1 state-space tick, `CoreMcpAdapter`
  consciousness assess, `RedteamMcpAdapter` with `dry_run = true` then
  simulation off, one `SelfEvolutionLoop::run_cycle` (not `start`), and one
  flat `EmotionEngine` update that must stay `Neutral`. None of those send.
  A backtest cycle that applies a parameter fails boot. The Solana
  `deterministic_anchor` is still FNV-1a. It is a correlation id, not a
  hybrid signature, and the comment now says that.
- `domains/observe/src/metrics_e.rs` and `domains/execution/src/transm.rs` each
  keep an unused `unix_ms`. Those are duplicate clocks, not logic worth
  wiring. Left in place. Function bodies in the files `lineage` does not call
  were not rewritten. Each of those files now states, in its own `Posture:`
  line, that `skye` does not call it and whether some other caller can still
  broadcast.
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
- Desk `signed` means the SHA-256 digest exists. `hybrid_signed` is set by
  `mark_hybrid` only after the composition root has verified Ed25519 +
  ML-DSA-65 over that digest (`sign_sha256_hybrid` / `verify_sha256_hybrid`).
  The desk does not check the signature itself, because it does not hold a key.
  A caller that marks without verifying would be lying. Boot verifies first.
- Pattern filters do not catch a paraphrase that avoids the needles. That residual is recorded, not claimed solved. The model is still not the source of truth: Reflect must say `APPROVE` exactly, and a role cannot send.

## Prompt injection

| Surface | Class | Handling |
| --- | --- | --- |
| Desk artifact payload | certain | Refused. Zero-width and collapsed whitespace do not hide `ignore previous`. |
| `MindRouter::call` | certain | Refused before queue and before `generate`. Provider text that matches is dropped and not returned. |
| Mind adapter assess / pattern / reflect | certain | Stays on the heuristic. The router is not called. |
| Mind advisor and hypothesis prompt | certain | Baseline or empty. The composed prompt is not sent. |
| Dual-persona objective, executor text, observer text | certain | Objective and matching model text are refused. If the observer reply trims to exactly `APPROVE` and `EXECUTE:` does not hit a needle, `sandbox.execute` runs the rest of that line. Shell syntax is not a needle. |
| Gateway and MCP `invoke` bodies | possible | These are tool calls, not model prompts. They were not given the model gate. A body is still not a send authority. |
| Paraphrase and encoded payloads | maybe | Not matched. Fail closed only when a needle, a secret shape, or a control byte is present. |

Secrets and email-shaped tokens use the same function. They are not written into desk memory and not handed to a provider.

## Adversarial findings, 2026-12-12

`skye` boot does not call these paths. They are open in the libraries a later process can wire. Class is certain unless marked otherwise. None of these were closed in this pass.

| ID | Where | What an attacker gets |
| --- | --- | --- |
| RT-01 | `adapters/rpc/src/high_quality_chain_connection.rs` `balance` | A transport error becomes `0` with no success flag. The file says the read path fails closed. It does not. A sweeper that treats `0` as an empty account can act on a live balance. |
| RT-02 | same file `send_raw_transaction` | Forwards any byte string, including during shutdown. No empty reject. |
| RT-03 | `Bitcoinchainadapter.rs` `lock_funds`, `redeem_funds`, `refund_funds` | Broadcasts with no intent journal. `execute_raw` and `execute_psbt` do journal first. The file header claims every broadcast is journaled first. |
| RT-04 | `Bitcoinchainadapter.rs` `broadcast`, `SolanaChainAdapter.rs` `execute_transaction` | `select_for_execution` returning `Err` still sends on the fallback RPC. A selector refusal does not stop the send. Ethereum uses `?` and does not do this. |
| RT-05 | Bitcoin `broadcast`, Solana `execute_transaction`, Ethereum `execute_raw` | The completion journal runs after the RPC has accepted the transaction. A journal error returns `Err` for a transaction that already left. A retry submits it again. |
| RT-06 | `utxo_rpc_adapter.rs` `send_transaction` | Any non-empty signed string is broadcast. There is no policy verifier on this path. |
| RT-07 | same file `confirm_transaction` | An RPC error becomes `false`, which is the same as not confirmed. |
| RT-08 | same file `get_balance` | After a primary failure, a stale cache hit is `success: true`. A caller that ignores `stale` uses the old balance. |
| RT-09 | `desk.rs` `mark_hybrid` | Sets `hybrid_signed` with no signature check. `signed` is only the SHA-256 digest. Boot verifies before it marks. Any other `&mut Desk` can lie. |
| RT-10 | `core_mcp_adapter.rs` `get_system_health` | Always `ok: true`. A dependency error is stored as `Null`. |
| RT-11 | `redteam_mcp_adapter.rs` | `enable_simulation` has no credential. `dry_run = false`, `reset_breakers`, and `force_open_breakers` then call the wired pipeline. Journal errors are discarded. |
| RT-12 | `skyear_api.rs` | Operator grant covers `/gate/resume`, `/oracle/unlock`, `/api/agent/mission`, `/api/evolution/propose`, `/sensory/alert`, `/sensory/halt`. API key alone can `POST /api/backtest/run`, `/api/agent/explore`, `/ssf/step`, `/gate/halt`, `/oracle/lock`, and `/assess`. Bodies are not passed through `untrusted_reason`. |
| RT-13 | `dual_persona_agent.rs` `run` | See the prompt-injection row. `section` takes the first `EXECUTE:` and the remainder of the string. |
| RT-14 | `watchdog.rs` `prepare_trusted_state` | `check` does not re-read `FS_APPEND_FL`. Seal runs when the chain is created. A local owner who clears the flag while the process is down can put an older still-valid signed tip in the log. The next check loads it because memory is empty. |
| RT-15 | `SolanaShredAdapter.rs` | No leader-signature check. Default bind is loopback, so this is local UDP injection, not a remote one, unless the bind address is changed. Wildcard bind stays refused. |
| RT-16 | `poracle.rs` `get_price` | A cache entry younger than `cache_stale` (default 45s) is returned without a new principal admission. The lock is checked first. With no principal and no lock, the persistent or static fallback is still returned. |
| RT-17 | `ports/model/src/lib.rs` `untrusted_reason` | Needles are ASCII after whitespace fold. A paraphrase, a homoglyph, or a base64 blob does not match. Newlines become spaces, so a needle split only by a newline still matches. |
| RT-18 | `EthChainAdapter.rs` `price_fallback_microusd` | Default is 3_000 USD in micro-USD. The adapter exposes it and does not apply it. A caller can use it as a price when the feed is down. |
| RT-19 | many adapters | `Mutex::lock().unwrap()` panics on a poisoned lock instead of failing closed. Clippy `-D warnings` is not clean. This is availability, not a forge. |

Not a finding: hybrid verify checks Ed25519 and ML-DSA-65 over the same bytes and rejects a digest swap. `require_domain` is a prefix test, but the signature covers the whole message, so a longer suffix does not reuse another signature. Memory factories in `bins/skye/src/memory.rs` still refuse send and execute. `skye` does not construct the live adapters above.


Posture: This file is the record of what is still open. A line here is not a claim that GitHub has closed the alert on main.
