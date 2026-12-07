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

## Integrity worker

`codebase-watchdog` 0.3.0 is the `integrity` binary in this workspace. `bins/integrity` is how an operator or a test enters. `adapters/integrity` is the driven adapter: the walk, both signatures, Landlock, the decoys, and the quarantine rename. The rule sits in `domains/safety`, with `integrity_verifier.rs`, `architecture_boundary_enforcer.rs`, and `system_halt.rs`. A bad signature, a path difference, or a touched decoy is safety evidence. A baseline counts only when both signatures verify: Ed25519 and ML-DSA-65 (`fips204`). The private key file is the public bundle's secret half, sealed with Argon2id and XChaCha20-Poly1305. `check` and `watch` hold the lock, load the public keys, then confine inside the adapter. `keygen`, `trap`, and `baseline` do not. No binary calls Landlock.

`trap` writes read-only decoys under `<dir>/.watchdog_traps`. They are covered only after a later `baseline`. `--quarantine` renames a differing directory entry into `<dir>/.quarantine` and does not write a replacement at the original path. `--fast` uses size and whole-second mtime for ordinary files and cannot be combined with `--quarantine`.

```text
codebase-watchdog keygen --out-dir keys
codebase-watchdog trap <dir>
codebase-watchdog baseline <dir> --signing-key keys/default.key --public-key keys/default.pub
codebase-watchdog check <dir> --public-key keys/default.pub
codebase-watchdog watch <dir> --public-key keys/default.pub --interval 5
```

Exit 0 when nothing differs, 1 when a difference is reported, 2 on a fatal error.

## Application

The application owns the rules and the ports. An adapter may name the port it implements and `domain-foundation`. A port may name `domain-foundation`. A domain may name `domain-foundation` and the ports it calls. A domain does not name an adapter. `bins/skye` is the composition root and the only crate that names both sides.

| | Who calls | Who implements |
|---|---|---|
| Driving port | an adapter calls the application | the application |
| Driven port | the application calls out | an adapter |

`ProposalSource` is the driving port. `RiskEvaluator` and `SafetyAuthority` are inside. `ExecutionJournal` and `ChainExecutor` are separate driven ports. The call order inside `safety_pipeline` is provisional behavior of that module. It is not a workspace rule. Nothing in policy orders a journal write relative to a chain call. A chain adapter runs only a plan safety has accepted. A proposal is not offered to risk while the integrity port reports a bad signature, a path difference, or a touched decoy.

Money is integer atomic units or scaled PPM. State that becomes visible is journaled first. Advisory modules do not authorize a chain call. Workspace lint: `unsafe_code` forbidden, Rust edition 2024, rust-version 1.85.

```sh
cargo test -p chain-adapters
cargo clippy -p chain-adapters --all-targets
```

Run both from `skye-arr-main/`.

### Inside

Domain rules. No RPC, no HTTP, no process, no vendor.

`regime_detector.rs`, `emotion_engine.rs`, `courage_engine.rs`, `obligation_engine.rs`, `adaptive_leverage_engine.rs`, `asset_quality_filter.rs`, `reputation.rs`, `trend_tracker.rs`, `welford_accumulator.rs`, `state_space_worker.rs`, `ring_buffer.rs`.

Application services. They implement a driving port and call driven ports.

`safety_pipeline`, `transm.rs`, `execution_clutch.rs`, `pre_execution_gate.rs`, `compound_safety_gate.rs`, `risk_conductor.rs`, `runtime_state.rs`, `portfolio_state_tracker.rs`, `autonomous_signal_generator.rs`, `confirmed_liquidity_entry.rs`, `liquidity_opportunity_service.rs`, `position_exit_manager.rs`, `aggregated_swap_service.rs`, `yield_arb_con.rs`, `mev_e.rs`, `account_recovery_sweeper.rs`, `nonce_manager.rs`, `transaction_sequencer.rs`, `transaction_reconstructor.rs`, `utxo_reservation_manager.rs`, `dynamic_buffer_calculator.rs`, `fee_viability_adapter.rs`, `self_adversary_engine.rs`, `selfelvloop.rs`, `prompt_evolution.rs`, `reflection_orchestrator.rs`, `reflector.rs`, `competitive_intelligence.rs`, `abductive_hypothesis_engine.rs`, `discovery_poller.rs`, `dual_persona_agent.rs`, `mind_router.rs`, `mind_advisor.rs`, `auditor.rs`, `passive_auditor_engine.rs`, `metrics_e.rs`, `poracle.rs`, `replay.rs`, `integrity_verifier.rs`, `continuity_store.rs`, `skye_ar_continuity.rs`, `skye_ar_dashboard.rs`, `system_halt.rs`, `architecture_boundary_enforcer.rs`, `skyebase.rs`.

### Driving ports

The application implements these. `mission_runner.rs`, `skyear_api.rs`, and `orchestration_harness.rs` call in. The use case stays inside. The trigger sits with the driving adapters.

### Driven ports

| File | The application asks for |
|---|---|
| `btcface.rs` | Balances, quotes, swaps, transfers, confirmations. |
| `bot_port.rs` | A trading or yield adapter. |
| `execution_safety_port.rs` | Priority cost, ordering threats, ledger lag, venue integrity, capital reservation. |
| integrity | Whether this workspace still matches its signed baseline. `codebase-watchdog` is the adapter. |

Also driven, named by the service that uses them: `ExecutionJournal`, `ChainExecutor`, the signer and executor behind `aggregated_swap_service.rs`, and `InferenceProvider` inside `mind_router.rs`. `fee_viability_adapter.rs` keeps the ceiling check inside and the fee estimate behind a port.

### Driving adapters

`bins/skye` is the production composition root. Its modules are `app.rs`, `bootstrap.rs`, `integration_manager.rs`, and `adapter_registry.rs`. `bins/mission` is the operator process edge of `mission_runner.rs`. `skyear_api.rs` and `orchestration_harness.rs` stay in the domain crates.

### Driven adapters

`adapters/chain` is the chain adapter package. Ethereum, Solana, UTXO, and RPC adapters are their own packages. `adapters/integrity` is the integrity adapter. `adapters/model` and `adapters/observe` hold the model and observe adapters. The chain, UTXO, and broadcast modules are in the table below.

### Chain boundaries

| Module | Scope |
|---|---|
| `ChainExecutionAdapter.rs` | Shared adapter identity, health, journaling, and flush checkpoints. |
| `Bitcoinchainadapter.rs` | Bitcoin raw transactions and PSBTs, addresses, fees, RPC selection. Parsing, policy, signing, and transport are injected. |
| `EthChainAdapter.rs` | Ethereum raw-transaction broadcast, provenance, fees, mempool metadata. |
| `Etherumadapter.rs` | Ethereum identity, EIP-1559 fee estimates, exposure, journal-first shutdown. Execution stays closed until an executor is injected. |
| `SolanaChainAdapter.rs` | Solana broadcast, Jito bundles, bounded tips, reconstruction. |
| `SolanaShredAdapter.rs` | Ingest-only. One 1228-byte datagram per slot; parsing is a consumer. |
| `btcface.rs` | Strategy-facing chain port: balances, quotes, swaps, transfers, confirmations. No networking in the interface. |
| `utxo_rpc_adapter.rs`, `utxo_reservation_manager.rs` | UTXO routing, selection, and reservation. |
| `rpc_selector.rs`, `high_quality_chain_connection.rs` | Token-bucket endpoint selection and fail-closed reads. |
| `nonce_manager.rs`, `transaction_sequencer.rs`, `transaction_reconstructor.rs` | Account sequence, marker allocation, serialized-transaction rebuild. |
| `priority_lane_strategy_v2.rs` | Priority-lane broadcast and escalation. |
| `account_recovery_sweeper.rs` | Bounded recovery of empty accounts. Intent is recorded before the executor runs. |
| `adapter_registry.rs` | Lifecycle registry for runtime adapters. |

### Execution

| Module | Scope |
|---|---|
| `safety_pipeline` | Risk and safety authorization before journal writes and chain calls. |
| `transm.rs` | Serialized decision path: regime, yield opportunity, reputation, leverage, clutch, gate, journal. |
| `execution_clutch.rs` | Selects HOT, YIELD_ARB, COOL, DEFENSIVE, or HOLD. |
| `pre_execution_gate.rs` | Ordered signal checks: validation, freshness, deduplication. |
| `compound_safety_gate.rs`, `execution_safety_port.rs` | Compound safety decision, and the contracts for priority cost, ordering threats, ledger lag, venue integrity, and capital reservations. |
| `yield_arb_con.rs` | Regime-adaptive yield paths. Each hop is gated; execution is delegated. |
| `aggregated_swap_service.rs` | Order, signer, and managed executor. Secrets stay in the signer. |
| `confirmed_liquidity_entry.rs`, `liquidity_opportunity_service.rs`, `position_exit_manager.rs` | Confirmed entry, monitored position, and exit rules. |
| `fee_viability_adapter.rs` | Native-fee check against a value ceiling and a quote ceiling. |
| `mev_e.rs` | Submission timing, bounded tips, per-mint anomaly cooldowns. |

### Risk and capital

| Module | Scope |
|---|---|
| `risk_conductor.rs` | Equity snapshots, drawdown, per-domain exposure, halt. |
| `adaptive_leverage_engine.rs` | One leverage formula from confidence, reputation, regime, and loss streak. |
| `obligation_engine.rs` | Daily native-unit profit against a capital-aware target. |
| `dynamic_buffer_calculator.rs` | Quote-currency reserve target converted through an injected price. |
| `runtime_state.rs` | Single-writer runtime state. Positions, evaluations, and nonces share the capital path. |
| `portfolio_state_tracker.rs` | Bootstrap scan, then account and price events. |
| `asset_quality_filter.rs` | Authority, reputation, holders, age, and social presence. |
| `reputation.rs` | Bounded, chain-normalized wallet scores. Journaled before they are visible. |
| `system_halt.rs` | Blocks new work, journals, runs cleanup handlers. |

### Advisory

These modules propose, score, or simulate. They do not authorize execution.

| Module | Scope |
|---|---|
| `autonomous_signal_generator.rs` | Filtered candidates to journaled intents. Dedup, cooldown, and capital limits stay here; venue swap construction does not. |
| `regime_detector.rs`, `trend_tracker.rs` | Regime from outcomes and pressure. Fixed-window OLS trend. |
| `competitive_intelligence.rs` | Bounded fingerprints, tip and latency samples, venue competition. |
| `abductive_hypothesis_engine.rs` | Causal explanations through an injected router. Empty when inference or journaling fails. |
| `emotion_engine.rs`, `courage_engine.rs` | Seven-state operational FSM. One exploratory position at a time. |
| `self_adversary_engine.rs`, `selfelvloop.rs` | Seeded attack simulation. One allow-listed parameter change, applied only when a backtest clears the configured bar. |
| `prompt_evolution.rs`, `reflection_orchestrator.rs`, `reflector.rs` | Assessment context, mission reflection, forensic policy proposals. |
| `dual_persona_agent.rs` | Mission agent with a bounded turn ledger. |
| `mind_router.rs`, `mind_advisor.rs`, `mind_adapter.rs` | Provider-agnostic inference, a baseline-plus-enrichment advisor, and a legacy call-site adapter. |
| `discovery_poller.rs` | Bounded poll for newly created assets. |

### Continuity, audit, runtime

| Module | Scope |
|---|---|
| `skyebase.rs` | Module identity, validated config, injected ports, one-shot flush. |
| `app.rs`, `bootstrap.rs`, `integration_manager.rs`, `bot_port.rs` | Adapter ports, idempotent wiring, named post-bootstrap steps, trading-adapter contract. |
| `mission_runner.rs`, `orchestration_harness.rs` | Mission transcript and disposition. Supervised worker, telemetry, dead-man, and restart policy. |
| `skyear_api.rs` | REST dispatch. HTTP, auth, and clocks are ports. |
| `auditor.rs`, `passive_auditor_engine.rs` | Deadline-bounded health audit, and a passive audit that does not mutate adapters. |
| `metrics_e.rs`, `poracle.rs`, `replay.rs` | Operational metrics, aggregated prices with an L1–L3 lock, JSONL replay against a caller-supplied decision function. |
| `integrity_verifier.rs` | SHA-256 manifest verification with in-flight coalescing. |
| `continuity_store.rs`, `skye_ar_continuity.rs` | Bounded continuity records. Temp file, sync, and rename persistence. |
| `skye_ar_dashboard.rs`, `core_pq_adapter.rs` | Dashboard aggregation. ML-DSA provenance is the verifier input. |
| `core_mcp_adapter.rs`, `redteam_mcp_adapter.rs` | Observability facade, and simulation-only adversarial analysis. |
| `architecture_boundary_enforcer.rs` | Forbidden import and path rules over an injected source inventory. |
| `state_space_worker.rs`, `ring_buffer.rs`, `welford_accumulator.rs` | Kalman update, power-of-two hot-path buffers, online mean and variance. |
