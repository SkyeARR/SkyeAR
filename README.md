# SkyeAR

SkyeAR is a trading desk that also runs missions. It watches Bitcoin, Ethereum, and Solana, notices a new asset or a yield gap, and is supposed to act only when the books, the venue, and its own code still look trustworthy. If a check cannot be finished, it stops or asks a person. It does not fill in the blank.

It reads the market rather than assuming one mood. Recent trades, outside pressure, and volatility settle into a regime, and a short trend is kept beside that. A poller looks for new etchings and inscriptions, drops duplicates, and backs off when the source keeps failing. A separate watcher fingerprints other bidders, their tips, and how fast they show up, so a crowded auction is visible before a bid goes out.

A candidate becomes an intent only after filters, cooldowns, and a capital limit. Confidence, wallet reputation, the current regime, and a losing streak set the leverage. Asset quality looks at who issued it, how old it is, who holds it, and whether anyone is talking about it. Wallet scores stay bounded and are written down before anyone else can see the new number. A daily profit target and a cash buffer sit over the book, both in whole units, not floating prices.

The desk then picks a posture: press, hunt yield, cool off, defend, or hold. Yield work is a short path of hops. Each hop is checked, capital is sized up front, and unused capital comes back when the path ends. A new pool is not entered on a rumor. Liquidity has to be confirmed, capital reserved, and the order recorded before it is broadcast. Exits are ladders, trailing stops, time, volatility, a hard stop, creator risk, a migration, or a crowd. Submission is staggered, tips are capped, and a mint that starts behaving strangely is cooled down. Fees are checked against a ceiling so a winning trade cannot be spent on the way out. Account sequence numbers, UTXO reservations, and a sweeper for empty accounts keep the chain side from tripping over itself. The signer holds the secrets. The rest of the desk never sees them.

Risk can shut the whole book. Drawdown and exposure per area are watched from equity snapshots. Past the line, new work stops and the halt is recorded first. A second gate can keep going, slow down, or hand the decision to a person. If that gate cannot evaluate, it hands it to a person.

There is also an agent, not only a strategy. One model does the work, another watches it, and a sandbox runs commands the agent is allowed to try. Turns are counted, lessons and critiques are kept, and the mission will not start if the operator lock is on, the manifest does not match, or the two model providers are missing. A dry run is a mode, not a way around that check. Other model work explains a surprise, attacks the desk's own parameters in simulation, and may change one allow-listed setting if a backtest clears the bar. Inference can be routed across providers. The router does not decide that a trade is allowed.

What an operator can see is a dashboard of filters, integrity, the journal, the agents, and whether the post-quantum check still holds. If that check fails, the board goes red and execution is not ready. Audits can look without changing anything. Prices are aggregated. A recorded stream can be replayed against a decision function. Continuity is written to a temporary file and renamed into place, so a crash does not leave a half record. An API sits in front of missions, backtests, exploration, and proposed changes, with a body limit and a rate limit. HTTP and clocks are supplied from outside.

The same product watches its own tree. A baseline is signed twice, with Ed25519 and ML-DSA-65. Later checks look for a bad signature, a path that moved, or a decoy that was touched. Changed text files are scanned for a few dangerous patterns. The file is not run, and a symlink is not followed. A mismatch can be moved aside. It is not overwritten in place.

None of this is a live venue connection by itself. Prices, RPC, signing, and models are expected to be plugged in. The composition root still exits when those transports are absent. The capabilities above are what the modules are written to perform once that wiring exists.

## Watching the tree

The command is `codebase-watchdog`. It lives in `skye-arr-main/bins/integrity`. The walk, the two signatures, the text scan, the decoys, the quarantine rename, and the Linux sandbox live in `skye-arr-main/adapters/integrity`. The choice to stop a proposal on a bad signature, a moved path, or a touched decoy lives with the other stop rules in `skye-arr-main/domains/safety`.

A baseline counts only when both signatures verify. The private half is sealed with Argon2id and XChaCha20-Poly1305. `keygen`, `trap`, and `baseline` are not sandboxed. `check` and `watch` take the lock, load the public keys, and only then restrict the process. The command does not call Landlock itself.

`trap` writes read-only decoys under `<dir>/.watchdog_traps`. They count only after a later `baseline`. `--quarantine` moves a differing entry into `<dir>/.quarantine` and does not put a replacement where the file was. `--fast` compares size and whole-second mtime, and it cannot be combined with `--quarantine`.

From `skye-arr-main/`:

```sh
cargo run -p integrity --bin codebase-watchdog -- keygen --out-dir keys
cargo run -p integrity --bin codebase-watchdog -- trap <dir>
cargo run -p integrity --bin codebase-watchdog -- baseline <dir> --signing-key keys/default.key --public-key keys/default.pub
cargo run -p integrity --bin codebase-watchdog -- check <dir> --public-key keys/default.pub
cargo run -p integrity --bin codebase-watchdog -- watch <dir> --public-key keys/default.pub --interval 5
```

Exit 0 when nothing differs, 1 when a difference is reported, 2 on a fatal error.

## Where to look

The Cargo workspace is `skye-arr-main/`. Commands below are run from there. Edition 2024, Rust 1.85, no `unsafe`.

| Path | What is there |
|---|---|
| `domains/market` | Regime and the short trend. |
| `domains/advisory` | New etchings and inscriptions, other bidders, signals, emotion, courage, the two-model agent, and inference routing. |
| `domains/risk` | Drawdown, leverage, the daily target, the cash buffer, asset quality, wallet scores. |
| `domains/capital` | The book: positions, evaluations, nonces, account and price events. |
| `domains/execution` | Posture, hops, entry, exit, fees, staggered submission, account sequence, UTXO reservation, the empty-account sweep. |
| `domains/safety` | The stop rules, including the signed-tree check, import boundaries, the halt, and the gate that can hand a decision to a person. |
| `domains/observe` | Audit, metrics, prices, replay, continuity, the dashboard, the supervised worker. |
| `domains/gateway` | The API in front of missions, backtests, and proposed changes. |
| `domains/mission` | The mission itself. Starting it is `bins/mission`. |
| `domains/foundation` | Shared identity, the hot-path buffer, the running mean, the Kalman update. |
| `ports/` | Contracts the desk calls or offers. The chain contract has no sockets in it. |
| `adapters/chain` | Bitcoin transactions, Ethereum broadcast, shared chain identity, the priority lane. |
| `adapters/ethereum` | Ethereum identity and fee estimates. Closed until an executor is supplied. |
| `adapters/solana` | Broadcast, bundles, and shred ingest. One 1228-byte datagram per slot. Parsing is left to the consumer. |
| `adapters/utxo` | UTXO routing. |
| `adapters/rpc` | Which endpoint to use, and reads that stop when the answer is not good enough. |
| `adapters/model` | The call site for a model provider. |
| `adapters/observe` | Operator-facing facades, and the post-quantum check the dashboard turns red on. |
| `adapters/integrity` | The tree watcher, including `scan.rs`. |
| `bins/skye` | Starts the desk and plugs the outside pieces in. No trading rule lives here. |
| `bins/integrity` | How an operator or a test starts the tree watcher. |
| `bins/mission` | Arguments, signals, and the process exit for a mission. |
| `policy/` | Short notes on authority, the watched tree, which crate may depend on which, and where Landlock is allowed. |

A domain crate does not depend on an adapter. Landlock is named only by `adapters/integrity`. `bins/mission` is the one binary that calls a domain crate, because it is the process that starts the mission.

## Finding a piece

| If you want | Look in |
|---|---|
| Regime, trend | `domains/market/src/regime_detector.rs`, `trend_tracker.rs` |
| New assets | `domains/advisory/src/discovery_poller.rs` |
| Other bidders | `domains/advisory/src/competitive_intelligence.rs` |
| Turning a candidate into an intent | `domains/advisory/src/autonomous_signal_generator.rs` |
| Leverage | `domains/risk/src/adaptive_leverage_engine.rs` |
| Who issued it, who holds it | `domains/risk/src/asset_quality_filter.rs` |
| Wallet scores | `domains/risk/src/reputation.rs` |
| Daily target, cash buffer | `domains/risk/src/obligation_engine.rs`, `dynamic_buffer_calculator.rs` |
| The book | `domains/capital/src/runtime_state.rs`, `portfolio_state_tracker.rs` |
| Press, yield, cool, defend, hold | `domains/execution/src/execution_clutch.rs` |
| The serialized decision | `domains/execution/src/transm.rs` |
| Hops | `domains/execution/src/yield_arb_con.rs` |
| Confirmed entry, the open position, the exit | `domains/execution/src/confirmed_liquidity_entry.rs`, `liquidity_opportunity_service.rs`, `position_exit_manager.rs` |
| Staggered submission and tips | `domains/execution/src/mev_e.rs` |
| Fee ceiling | `domains/execution/src/fee_viability_adapter.rs` |
| Account sequence, rebuild, UTXO hold, empty accounts | `domains/execution/src/nonce_manager.rs`, `transaction_sequencer.rs`, `transaction_reconstructor.rs`, `utxo_reservation_manager.rs`, `account_recovery_sweeper.rs` |
| The signer | `domains/execution/src/aggregated_swap_service.rs` |
| Shutting the book | `domains/risk/src/risk_conductor.rs`, `domains/safety/src/system_halt.rs` |
| Handing a decision to a person | `domains/safety/src/compound_safety_gate.rs` |
| Refusing a chain call that was not authorized | `domains/safety/src/safety_pipeline.rs` |
| The two-model agent | `domains/advisory/src/dual_persona_agent.rs` |
| Starting that mission | `bins/mission`, body in `domains/mission/src/mission_runner.rs` |
| Explaining a surprise, attacking its own settings | `domains/advisory/src/abductive_hypothesis_engine.rs`, `self_adversary_engine.rs`, `selfelvloop.rs` |
| Routing a model call | `domains/advisory/src/mind_router.rs`, `ports/model` |
| Emotion, one exploratory position | `domains/advisory/src/emotion_engine.rs`, `courage_engine.rs` |
| The board | `domains/observe/src/skye_ar_dashboard.rs` |
| Looking without changing anything | `domains/observe/src/passive_auditor_engine.rs`, `auditor.rs` |
| Prices, replay, continuity | `domains/observe/src/poracle.rs`, `replay.rs`, `continuity_store.rs`, `skye_ar_continuity.rs` |
| The API | `domains/gateway/src/skyear_api.rs` |
| Bitcoin, Ethereum broadcast, Solana, shreds | `adapters/chain`, `adapters/ethereum`, `adapters/solana` |
| Balances, quotes, swaps, as a contract | `ports/chain/src/btcface.rs` |
| A trading or yield worker, as a contract | `ports/bot/src/bot_port.rs` |
| Priority cost, ordering, ledger lag, venue integrity, a capital hold | `ports/safety/src/execution_safety_port.rs` |

## Checks

```sh
cargo test -p chain-adapters
cargo clippy -p chain-adapters --all-targets
```

Code scanning looks at Rust only, and it does not build the workspace.
