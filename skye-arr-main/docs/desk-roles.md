# Desk roles

The five roles are charters in `adapters/model/src/desk.rs`. That file is the
event store and the schedule. It is not a second operating system. Free text
is refused by `port_model::untrusted_reason`, the same gate the mind router,
the mind adapter, the advisor, the hypothesis engine, and the dual-persona
agent call before a model sees the text. This page is the map. The roles do
not chat with each other, and none of them is the source of truth.

Memory, the schedule, and the policy engine are the operating-system tools
(`Desk::tools`). A role handles one typed event and either stores one artifact
or is refused. Free text is an untrusted payload. It cannot change the
producer, grant a send, or carry a secret.

Numerical truth is a snapshot id produced by code. The desk does not accept a
number a role invented. `sends` is always false. Live capital is refused even
when every other gate is true. Broadcast stays on the safety pipeline, which
this process does not open.

Every stored artifact is committed with SHA-256 of the canonical bytes. That
digest is not an authenticity check by itself. `memory::boot` signs it with
Ed25519 + ML-DSA-65 (`sign_sha256_hybrid`) and sets `hybrid_signed` only after
`verify_sha256_hybrid` accepts it. A flipped digest does not verify. The desk
does not hold the key. A failed recommendation is not stored. A leakage defect
is stored as a finding with `discovery = false`, so it is not learned as an edge.

Authorities named on each charter are existing modules. The charter does not
replace them.

## Sequence

Research, then leakage, then a different role's acknowledgment, then risk, then
time and the kill switch. Reflect does not author what it judges. Adaptive does
not author a strategy. Custom can stop the desk and cannot send.

## Assess

Mandate: qualify data and state hypotheses. Do not judge or move capital.

Skills:

- schema evolution and statistical data quality
- hypothesis and factor-weight records tied to a snapshot
- RPC, indexer, event-log, label, and reorg ingestion recorded as a vintage
- validation plans for Python, SQL, and Rust stored as artifacts, not run as a side channel from the role

Gifted skill: point-in-time vintage. A fact whose `available_at_ms` is after
`decision_ms`, or whose decision is after the desk clock, is refused and not
stored. A chain fact needs a block height. The only origins are a feed, an
API, or a chain.

Authorities: `domains/observe` replay and continuity, `adapters/rpc` selection,
`domains/market` regime detection.

Emits: `QualityReport`, `Hypothesis`.

## Pattern

Mandate: account for leakage and microstructure. A dirty backtest is a failure.

Skills:

- execution quality, fees, and sequencing
- survivorship, fake volume, and capacity
- address labels and reorg-aware event decoding
- the difference between a token existing and the desk being able to have traded it

Gifted skill: leakage accounting. Survivorship, fake volume, or look-ahead is
stored as a finding and is not a discovery.

Authorities: fee viability, the transaction reconstructor, and the trend tracker.

Emits: `LeakageFinding`.

## Reflect

Mandate: second acknowledgment only.

Skills:

- dual-persona attestation (the existing agent still requires the exact word `APPROVE`)
- drift and hallucination checks against a stored artifact
- cross-validation before a strategy is held
- purge of a failed recommendation

Gifted skill: segregation. Reflect cannot attest an artifact it produced. The
judge does not author the strategy.

Authorities: `dual_persona_agent`, `safety_pipeline`, `compound_safety_gate`.

Emits: `Attestation`, `ApprovalVote`.

## Adaptive

Mandate: preserve the portfolio. Cost, tail risk, and time online outrank a raw edge.

Skills:

- per-artifact cost and the output budget
- capacity and net-of-cost edge as flags from a snapshot
- custody hygiene as a precondition
- alpha-decay windows and sweeps of stale simulations

Gifted skill: the tail constraint. If capacity, net-of-cost edge, custody, or
the tail bound is missing, the recommendation is purged. It is not a discovery.

Authorities: the obligation engine, the dynamic buffer, adaptive leverage, and
capital runtime state.

Emits: `RiskBudget`, `ApprovalVote`.

## Custom

Mandate: keep time and the audit link.

Skills:

- a monotonic schedule (the clock does not move backwards)
- SHA-256 digest of the canonical bytes, then Ed25519 + ML-DSA-65 over that digest
- incident notes for corruption, vendor restatement, chain halt, and API failure
- red-team and core MCP as tools, never as truth
- SBOM and sandbox posture recorded, not waived

Gifted skill: the kill switch. One vote halts new research, attestation,
graduation, and risk. It cannot be outvoted. A sweep and an incident may still
be recorded. The kill does not send.

Authorities: the watchdog, `system_halt`, the red-team adapter, and core MCP.

Emits: `Incident`, `Sweep`, `Kill`, `CapitalTicket`.

## Pre-trade

A held strategy is not a trade. Reflect, Adaptive, or Custom may vote that hold.
The author may not. One vote is stored and does not arm anything. Two distinct
control votes store a `CapitalTicket` whose body is `armed-not-sent`. The
ticket is the record that dual control happened. `LiveCapital` still returns
`broadcast_refused` after the ticket exists. The desk does not open a socket.

## What is still not a role

Holding a strategy (`StrategyHeld`) still does not broadcast. Two pre-trade votes arm a `CapitalTicket` and that ticket still does not broadcast. `skye` boots the
historical bootstrap, adapter registry, and integration manager, runs one
Ed25519 + ML-DSA-65 self-test through `CorePqVerifier`, stores one quality
report, proves live capital is refused, and exits. The self-test is not an
operator baseline. No vault, no user PII, and no instruction override is
written into memory.


Posture: The five roles store artifacts. They do not chat and they do not send. hybrid_signed is set only after the composition root verifies Ed25519 + ML-DSA-65 over the SHA-256 digest. The desk does not hold that key.
