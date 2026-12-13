# SkyeAR

> **Safety-first, open-source crypto research desk — written in Rust.**

> [!WARNING]
> SkyeAR is experimental research software. Crypto markets are volatile, venues fail, and automated systems misbehave. **This repository is not a connected trading desk.** `skye` boots in-memory Solana, Bitcoin, and Ethereum factories, binds the five desk roles, runs one safety-pipeline pass, and exits 0. Those adapters refuse broadcast and execute. No role can send. `mission` exits 2 unless it is a dry run with a manifest and a public key, and even then it only verifies and journals. Nothing here is financial, investment, or legal advice. You are responsible for your own keys, configuration, and compliance.

> [!IMPORTANT]
> **This tree is unfinished. Not everything is wired up.** If you clone it, expect missing wiring: the modules describe what they are *written* to do once transports and a runner exist. Prices, RPC, signing, and model providers are ports — contracts, not bundled implementations. Verify every command, path, exit code, and default against the tree you actually have, and do not assume this repository is accurate for any tree other than the one it ships with. See [What is not implemented as a running desk](#what-is-not-implemented-as-a-running-desk) for the per-gate breakdown.

---

## Contents

- [What is SkyeAR?](#what-is-skyear)
- [Status at a glance](#status-at-a-glance)
- [Closed in this pass](#closed-in-this-pass)
- [What is not implemented as a running desk](#what-is-not-implemented-as-a-running-desk)
- [Why SkyeAR?](#why-skyear)
- [Key features](#key-features)
- [Architecture](#architecture)
- [Safety model](#safety-model)
- [Getting started](#getting-started)
- [Watching the tree](#watching-the-tree)
- [Repository layout](#repository-layout)
- [Configuration](#configuration)
- [Contributing](#contributing)
- [Security](#security)
- [License](#license)
- [Disclaimer](#disclaimer)

---

## What is SkyeAR?

SkyeAR is a Rust workspace split into `domains/`, `ports/`, `adapters/`, and `bins/`. The domains hold the trading logic; the ports are the contracts; the adapters are the outside world. A domain crate cannot depend on an adapter, so the order of operations is enforced by the dependency graph rather than by convention.

Three rules run through the tree. Advisory modules propose. Risk constrains. Safety authorizes. A chain adapter runs only a plan that safety has already accepted, and the signer is the only place a key is supposed to live. When a check cannot complete, the desk stops or asks a person — it does not guess.

Two of the three binaries now run a closed check. `skye` boots in-memory Solana, Bitcoin, and Ethereum factories, binds the five desk roles (Assess, Pattern, Reflect, Adaptive, Custom), runs one `safety_pipeline::execute` pass, signs the stored SHA-256 digest with Ed25519 + ML-DSA-65, and exits 0. The same boot calls Welford, one state-space tick, core MCP consciousness assess, a dry-run red-team signal, one evolution cycle that must not apply a parameter, and one flat emotion update. `send_transaction` and `execute` on those adapters still refuse, and `wire(None, …)` still refuses, so nothing is broadcast. The roles emit typed artifacts through `adapters/model/src/desk.rs`. They do not chat, and none of them is the source of truth. Free text is refused by `port_model::untrusted_reason` before a model is called and before an artifact is stored. The charter is in [skye-arr-main/docs/desk-roles.md](skye-arr-main/docs/desk-roles.md). The CWE and dead-code triage is in [skye-arr-main/docs/posture-triage.md](skye-arr-main/docs/posture-triage.md). `mission` runs only with `--dry-run`, `--manifest`, and `--public-key`: it verifies an Ed25519 + ML-DSA-65 manifest, journals, and returns. Any other mode is exit 2. It does not open a sandbox or a chain client. `codebase-watchdog` records and checks a dual-signed tree.

---

## Status at a glance

Research prototype. Crates are publish = false. Three of the five rows are intentionally incomplete; the verdict column says which.


<table>
  <thead>
    <tr><th>Component</th><th>What it does today</th><th>Verdict</th></tr>
  </thead>
  <tbody>
    <tr>
      <td><strong>Workspace</strong></td>
      <td>Compiles all 30 crates with <code>cargo build --release</code>. Tests pass with <code>cargo test</code>.</td>
      <td>Ready to read.</td>
    </tr>
    <tr>
      <td><strong><code>skye</code> — the desk</strong></td>
      <td>Boots three in-memory chains, binds the five roles, runs one safety-pipeline pass, hybrid-signs the quality-report digest, runs the historical math and MCP facades in memory, and exits 0. Broadcast and execute stay refused. No role can send. The backtest cycle does not apply a parameter.</td>
      <td>Not a live desk.</td>
    </tr>
    <tr>
      <td><strong><code>mission</code> — the agent</strong></td>
      <td><code>--dry-run</code> with <code>--manifest</code> and <code>--public-key</code> verifies Ed25519 + ML-DSA-65, journals, and returns. Any other invocation exits 2 before a sandbox or a chain client.</td>
      <td>Dry run only.</td>
    </tr>
    <tr>
      <td><strong><code>codebase-watchdog</code></strong></td>
      <td>Runs <code>keygen</code>, <code>trap</code>, <code>baseline</code>, <code>check</code>, <code>watch</code>.</td>
      <td>Usable today.</td>
    </tr>
    <tr>
      <td><strong>Live order routing</strong></td>
      <td>Not enabled by the composition root.</td>
      <td>Off by design.</td>
    </tr>
  </tbody>
</table>

A binary that builds is not a live venue. `skye` exits 0 after one closed pass. `mission` exits 2 unless the dry-run files are present. Live order routing stays off.

---

## Closed in this pass

These checks are in the tree. They do not turn the closed pass into live order routing. `skye` still exits 0 only after that closed pass. `mission` still exits 2 unless the dry-run files are present.

**Bitcoin does not send without a durable intent.** [Bitcoinchainadapter.rs](skye-arr-main/adapters/chain/src/Bitcoinchainadapter.rs) broadcasts only with a `JournaledBroadcast` token from `commit_intent` or `reconcile`. `execute_raw`, `execute_psbt`, and the HTLC lock, redeem, and refund paths all use it. A retry after a lost journal acknowledgement does not append a second intent and does not send twice. A selector error returns before any RPC send, including the fallback client.

**Solana does not fall back into a send.** [SolanaChainAdapter.rs](skye-arr-main/adapters/solana/src/SolanaChainAdapter.rs) treats selector failure as abort. The fallback client is not a send path.

**Every API route says whether it needs the operator grant.** [skyear_api.rs](skye-arr-main/domains/gateway/src/skyear_api.rs) parses the method and path into `ApiRoute`, then `route_requires_operator` matches every variant. There is no wildcard. An unknown path is 404. A new handler does not compile until it is marked operator or not.

**Reflector reasons are untrusted text.** [reflector.rs](skye-arr-main/domains/advisory/src/reflector.rs) normalizes a gate reason and keeps it only if it is `gas_fee_too_high` or `unknown`. Any other shape becomes `untrusted`. The proposal text never includes the raw reason.

**An approved `EXECUTE:` section is not a shell.** [dual_persona_agent.rs](skye-arr-main/domains/advisory/src/dual_persona_agent.rs) journals `shell_refused` and returns an error. Model output is not passed to a command.

**A sensory hybrid seal is a token, not a flag the caller sets.** [domains/sensory](skye-arr-main/domains/sensory/src/lib.rs) sets `dual_signed` only with `VerifiedHybrid`. The only constructor calls `verify`.

**The watchdog chain is append-only, and the descriptors are opened first.** [watchdog.rs](skye-arr-main/adapters/integrity/src/watchdog.rs) re-reads `FS_APPEND_FL` before it loads a tip, and `check_once` and every `watch` pass fail closed if that flag is gone. `<root>/.quarantine` and the root baseline files are not in the signed map.

Poisoned mutexes on status and flush paths recover with `into_inner` instead of panicking. That recovers the lock. It does not claim the data is uncorrupted.

---

### The desk boots a closed pass

`bins/skye` calls `memory::boot` after `lineage`. That loads in-memory Solana, Bitcoin, and Ethereum factories, refuses `send_transaction` and `execute` on them, runs `safety_pipeline::execute` once, binds the five roles, stores one quality report, and hybrid-signs that report's SHA-256 digest. `lineage` runs the historical bootstrap, registry, and integration manager, then Welford, one state-space tick, core MCP, a dry-run red-team pass, one evolution cycle, and one flat emotion update. `wire(None, …)` still returns `None`. A refused composition is not the path `main` takes. SHA-256 alone is the digest. Authenticity of that digest at boot is Ed25519 + ML-DSA-65. The Solana correlation anchor is still FNV-1a and is not that signature.

---

## The mission CLI dry-runs, or it exits 2

`bins/mission` always enters `dry_run::run`. Missing `--dry-run`, `--manifest`, or `--public-key` is exit 2, before a sandbox or a chain client. With all three, the hybrid signature over `codebase-watchdog/baseline/v2` is verified, the run journals, and it returns.

---

## Why SkyeAR?
>
The claim is not that SkyeAR is a safe trading desk today. The claim is that its halt conditions are written down, typed, and testable — a plan only safety can mint, a gate that returns human review on its own failure, a dependency graph that prevents a domain from reaching the chain. Those are things you can write a test against. A hidden halt can only be discovered by being burned by it.

---

## Key features

Every claim below is backed by a snippet from the tree, taken from skye-arr-main.

> **Safety pipeline — journal before seal, seal before chain**.

domains/safety/src/safety_pipeline.rs is the execution coordinator. Risk and safety authorization precede every write and chain call; an error at either boundary stops the pipeline. The AuthorizedPlan is created only after journal.record_authorized returns Ok.

```rust
pub fn execute(
    proposer: &P,
    risk: &R,
    authority: &S,
    journal: &J,
    chain: &C,
) -> Result<(), PipelineError>
where
    P: ProposalSource,
    R: RiskEvaluator,
    S: SafetyAuthority,
    J: ExecutionJournal,
    C: ChainExecutor,
{
    let proposal = proposer.propose()?;
    if !risk.evaluate(&proposal).map_err(|_| PipelineError::RiskUnavailable)? {
        return Err(PipelineError::RiskRejected);
    }
    if !authority.authorize(&proposal).map_err(|_| PipelineError::SafetyUnavailable)? {
        return Err(PipelineError::SafetyDenied);
    }
    journal.record_authorized(&proposal)?;
    let plan = seal_authorized(proposal);
    chain.execute_authorized(&plan)
}
```

The chain trait does not accept a Proposal; it accepts an AuthorizedPlan, which can only come from seal_authorized.

---

> **AuthorizedPlan — the type is the gate**.

ports/chain/src/lib.rs defines the plan with a private field and a crate-private constructor. The comment states the single-call-site rule explicitly: seal_authorized is called only from the safety pipeline, and CI rejects any other call site.

```rust
#[derive(Debug)]
pub struct AuthorizedPlan {
    proposal: Proposal,
}

impl AuthorizedPlan {
    pub(crate) fn new(proposal: Proposal) -> Self {
        Self { proposal }
    }

    pub fn proposal(&self) -> &Proposal {
        &self.proposal
    }
}

pub fn seal_authorized(proposal: Proposal) -> AuthorizedPlan {
    AuthorizedPlan::new(proposal)
}

pub trait ChainExecutor {
    fn execute_authorized(&self, plan: &AuthorizedPlan) -> Result<(), PipelineError>;
}
```

A chain adapter cannot be handed a raw proposal, because a raw proposal has no execute_authorized path.

---

> **Compound safety gate — evaluation failure is human review**.

domains/safety/src/compound_safety_gate.rs defines Action as exactly three states: Hitl, Throttle, Continue. The evaluate function takes the ledger, health, and regime statuses; if any status call returns Err, it routes to failure, and failure returns Hitl.

```rust
pub fn evaluate(&self) -> Decision {
    let started = Instant::now();
    {
        let mut s = self.state.lock().unwrap();
        if s.shutting_down {
            return decision(Action::Hitl, Some("shutting_down"), Detail::empty(), self.started.elapsed());
        }
        while s.evaluating && !s.shutting_down {
            s = self.cv.wait(s).unwrap();
        }
        if s.shutting_down {
            return decision(Action::Hitl, Some("shutting_down"), Detail::empty(), self.started.elapsed());
        }
        s.evaluating = true;
    }

    let (result, journaled) = self.evaluate_inner();
    // ...
    result
}
```

evaluate_inner calls self.failure(e) on every status error, and failure returns Action::Hitl. There is no continue on an unavailable check.

---

> **Integrity verifier — constant-time compare and fail-closed manifest**.

domains/safety/src/integrity_verifier.rs uses subtle::ConstantTimeEq for the digest comparison, so a mismatch cannot leak timing information.

```rust
pub fn verify(&self, resource: &str, expected: &str) -> Result<(), IntegrityError> {
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(IntegrityError("invalid expected digest".into()));
    }
    let actual = self.compute_hash(resource)?;
    let pass = match (hex_bytes(expected), hex_bytes(&actual)) {
        (Some(e), Some(a)) => bool::from(e.ct_eq(&a)),
        _ => false,
    };
    {
        let mut s = self.state.lock().map_err(|_| IntegrityError("lock poisoned".into()))?;
        s.checks += 1;
        s.last_check = Some(wall());
        if !pass {
            s.mismatches += 1;
        }
    }
    self.journal.append("integrity_check", resource, self.timeout)?;
    if pass {
        Ok(())
    } else {
        Err(IntegrityError(format!("integrity mismatch: {resource}")))
    }
}
```

An invalid expected digest is rejected before hashing. A mismatch increments mismatches and returns Err, not a warning.

---

> **System halt — journal the halt before cleanup**.

domains/safety/src/system_halt.rs states the order in its crate doc: once triggered, the coordinator atomically blocks new work, journals the halt before cleanup, runs every registered cleanup handler, records failures, and returns a typed report.

```rust
pub struct HaltPolicy {
    pub cleanup_timeout: Duration,
    pub journal_timeout: Duration,
    pub maximum_handlers: usize,
    pub history_capacity: usize,
    pub max_identifier_len: usize,
}

impl Default for HaltPolicy {
    fn default() -> Self {
        Self {
            cleanup_timeout: Duration::from_secs(10),
            journal_timeout: Duration::from_secs(2),
            maximum_handlers: 128,
            history_capacity: 256,
            max_identifier_len: 256,
        }
    }
}
```

The HaltReport carries cleanup_failures, so a cleanup handler that fails is counted rather than hidden.

---

> **Architecture boundary enforcer — the dependency rule in code**.

domains/safety/src/architecture_boundary_enforcer.rs scans source units for forbidden path fragments and forbidden imported symbols. The default policy protects domain, domain/risk, domain/strategy, domain/metabolic, domain/yield, core, fsm, application, and ports, and forbids /infra/ and /adapters/.

```rust
pub struct BoundaryPolicy {
    pub strict: bool,
    pub protected_roots: Vec<String>,
    forbidden_path_fragments: Vec<String>,
    forbidden_filename_patterns: Vec<String>,
    forbidden_symbols: HashSet<String>,
    pub maximum_file_bytes: usize,
    pub maximum_violations: usize,
    pub journal_timeout: Duration,
    pub max_identifier_len: usize,
}

impl Default for BoundaryPolicy {
    fn default() -> Self {
        Self {
            strict: true,
            protected_roots: vec![
                "domain".into(),
                "domain/risk".into(),
                "domain/strategy".into(),
                "domain/metabolic".into(),
                "domain/yield".into(),
                "core".into(),
                "fsm".into(),
                "application".into(),
                "ports".into(),
            ],
            forbidden_path_fragments: vec!["/infra/".into(), "/adapters/".into()],
            forbidden_filename_patterns: vec![
                "Adapter".into(),
                "hsm".into(),
                "wsManager".into(),
                "apilimiter".into(),
                "registry".into(),
                "Telemetry".into(),
                "quorum".into(),
                "Poller".into(),
                "Guard".into(),
                "database".into(),
                "schema".into(),
            ],
            forbidden_symbols: ["hsmSigner", "HsmSigner", "Database", "execSync", "spawnSync", "createWriteStream", "createReadStream"]
                .into_iter().map(str::to_owned).collect(),
            maximum_file_bytes: 2 * 1024 * 1024,
            maximum_violations: 10_000,
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 512,
        }
    }
}
```

A domain file that imports from /adapters/ or names hsmSigner is a violation, and strict: true means the violation is a hard error.

---

> **Ethereum adapter — fee estimation is not exposure**.

adapters/ethereum/src/Etherumadapter.rs separates fee estimation from explicit exposure registration. The source comment explains the correction: the original called fee estimation a possible exposure increase and opened a hold covenant on every estimate. The Rust adapter does not.

```rust
pub fn execution_profile(&self) -> &ExecutionProfile {
    &self.profile
}

pub fn mev_strategy(&self) -> MevStrategy {
    MevStrategy {
        strategy: "flashbots_bundle",
        tip_native_wei: 0,
        fragment_threshold_wei: 5 * WEI_PER_ETH,
        pressure_multiplier_milli: 1_000,
        routing_preference: "PRIVATE",
    }
}

pub fn mempool_config(&self) -> MempoolConfig {
    MempoolConfig {
        kind: "evm",
        websocket_capable: true,
        block_time_ms: 12_000,
        private_routing: true,
    }
}

pub fn estimate_fee(&self, urgency: Urgency) -> FeeEstimate {
    let cached = self.state.lock().ok().and_then(|state| state.fee_cache.get(&urgency).cloned());
    if let Some(entry) = &cached {
        if entry.written.elapsed() <= self.config.fee_cache_ttl {
            return entry.value.clone();
        }
    }
    // ...
}
```

The EthereumConfig default sets a 5-second RPC timeout, a 2-second journal timeout, a 30-second fee cache TTL, a 120-second maximum hold, and a 512-entry emergency queue. Transaction execution remains fail-closed until a concrete executor is injected.

---

## Safety model

The intended order of operations is fixed. A later step never runs if an earlier step fails.

**Step 1 — Collect.** Market and venue data come in through injected ports. No adapter is bundled.

**Step 2 — Analyze.** Market and advisory analysis run. Advisory modules produce a proposal. They do not execute.

**Step 3 — Risk.** Risk and exposure limits are applied. The code default in `RiskPolicy` is a 20% global drawdown (`200_000` ppm) and 60% exposure per area (`600_000` ppm). Those are struct defaults, not a config file.

**Step 4 — Integrity.** Integrity and security checks run. A proposal is not offered to risk while the integrity port reports a bad signature, a path difference, or a touched decoy. Both Ed25519 and ML-DSA-65 must verify.

**Step 5 — Safety gate.** The compound safety gate returns one of three actions: *continue*, *throttle*, or *human review*. Evaluation failure maps to *human review*, never to *continue*.

**Step 6 — Chain.** A chain adapter runs only a plan that safety has already accepted. The signer is the only place secrets for that path are supposed to live.


## Architecture

Data enters through ports, passes through four domain layers in order, and leaves only as a plan that safety has already authorized. A failure at any layer stops the chain of custody; nothing downstream runs on an upstream error.

<table>
  <thead>
    <tr><th>Stage</th><th>What it does</th><th>What it produces</th><th>If it fails</th></tr>
  </thead>
  <tbody>
    <tr>
      <td><strong>Ports</strong></td>
      <td>Market data and external signals. Contracts only; no vendor is bundled.</td>
      <td>Snapshots and proposals from outside the tree.</td>
      <td>Nothing enters. The desk has no data to act on.</td>
    </tr>
    <tr>
      <td><strong>Market</strong></td>
      <td>Regime detection and the short trend beside it.</td>
      <td>A regime and trend classification.</td>
      <td>Advisory has no context to condition on.</td>
    </tr>
    <tr>
      <td><strong>Advisory</strong></td>
      <td>Signals, sentiment, and the two-model agent. One model proposes; the other checks it.</td>
      <td>A proposal. Never an executable plan.</td>
      <td>An observer reject discards the command.</td>
    </tr>
    <tr>
      <td><strong>Risk</strong></td>
      <td>Drawdown, exposure, leverage, asset quality, wallet reputation.</td>
      <td>Allow, constrain, or refuse.</td>
      <td>A refusal halts new work; the halt is journaled.</td>
    </tr>
    <tr>
      <td><strong>Safety</strong></td>
      <td>Signed-tree check, import boundaries, the halt, and the compound gate.</td>
      <td><em>Continue</em>, <em>throttle</em>, or <em>human review</em>.</td>
      <td>Evaluation failure maps to human review, not continue.</td>
    </tr>
    <tr>
      <td><strong>Chain adapter</strong></td>
      <td>Runs a plan. The signer is the only place a key is supposed to live.</td>
      <td>A broadcast transaction.</td>
      <td>Nothing is broadcast. A raw proposal has no path here.</td>
    </tr>
  </tbody>
</table>

**Authority**, from [policy/authority.md](skye-arr-main/policy/authority.md): *advisory modules propose, risk constrains, safety authorizes.* That file does not order a journal write relative to a chain call; the sensory layer does. The journal append must succeed, then the dual-signed record, before an outcome may be offered onward. See [policy/sensory.md](skye-arr-main/policy/sensory.md).

**Dependency rule**, documented in [policy/dependency.md](skye-arr-main/policy/dependency.md): a domain crate does not depend on an adapter. Landlock is named only by `adapters/integrity`. `bins/mission` calls `domain-mission`. `bins/skye` calls `domain-safety::safety_pipeline` and constructs adapters. The workflows in this tree are [boundaries.yml](.github/workflows/boundaries.yml) and [codeql.yml](.github/workflows/codeql.yml). There is no `landlock-lanes.yml`.

The workspace has 30 members, including `domains/*`, `ports/*`, `adapters/*`, `adapters/integrity/landlock-abi`, and `bins/{skye,integrity,mission}`. The manifest enforces `unsafe_code = "forbid"` workspace-wide.

---

### What is not a live desk

<table>
  <thead>
    <tr><th>Piece</th><th>Where it lives</th><th>What the binary does today</th><th>Why it is not live</th></tr>
  </thead>
  <tbody>
    <tr>
      <td><strong>Chain transports</strong></td>
      <td><code>bins/skye</code></td>
      <td>In-memory factories run one authorized pass and exit 0.</td>
      <td><code>send_transaction</code> and <code>execute</code> refuse. No role is given a send.</td>
    </tr>
    <tr>
      <td><strong>Five roles</strong></td>
      <td><code>adapters/model/src/desk.rs</code></td>
      <td>Boot stores one quality report and refuses live capital.</td>
      <td>Artifacts are committed and held. They are not orders. See <a href="skye-arr-main/docs/desk-roles.md">desk-roles.md</a>.</td>
    </tr>
    <tr>
      <td><strong>Mission</strong></td>
      <td><code>bins/mission</code></td>
      <td>Dry run with a dual-signed manifest journals and returns. Anything else exits 2.</td>
      <td>No sandbox and no chain client on that path.</td>
    </tr>
    <tr>
      <td><strong>Post-quantum seal</strong></td>
      <td><code>adapters/integrity</code> and the mission dry run</td>
      <td>Ed25519 + ML-DSA-65 over <code>codebase-watchdog/baseline/v2</code>.</td>
      <td><code>core_pq_adapter</code> verifies Ed25519 + ML-DSA-65 seals. <code>skye</code> runs that check as a self-test through the historical bootstrap and does not start the dashboard. A self-test is not an operator baseline. The desk digest is SHA-256, then the same hybrid scheme over those 32 bytes (<code>sign_sha256_hybrid</code>).</td>
    </tr>
    <tr>
      <td><strong>Landlock + seccomp</strong></td>
      <td><code>adapters/integrity</code></td>
      <td>Active for <code>check</code> and <code>watch</code> only. <code>skye</code> is not confined.</td>
      <td><code>keygen</code>, <code>trap</code>, and <code>baseline</code> are not sandboxed. <code>check</code> re-reads <code>FS_APPEND_FL</code> before it loads a tip.</td>
    </tr>
  </tbody>
</table>

There is no switch in this repository that turns broadcast on.

---

## What is not implemented as a running desk

The link in the banner points here. These are gaps, not hidden modes. A fork that adds a transport is outside what this tree guarantees.

| Gap | What the tree actually does |
|---|---|
| Live chain send | `skye` boots in-memory factories, runs one safety pass, and exits 0. `send_transaction` and `execute` on those factories return an error. `DeskEvent::LiveCapital` returns `broadcast_refused` even after two control votes store a `CapitalTicket`. |
| Runner and transports | Prices, RPC, signing, and model calls are ports. In-tree adapters are contracts plus fail-closed stubs. They are not a production venue, a price vendor, or a model host. |
| Signer | Ed25519 + ML-DSA-65 verify lives in `adapters/integrity`. The desk does not hold a private key. There is no HSM, no enclave, no rotation service, and no claim against a local process that can read memory. Do not put a live key in this repository. |
| Sandbox of the desk | Landlock and seccomp run on `codebase-watchdog` `check` and `watch` only. `skye` is not sandboxed. Confining a binary that does not send is not a substitute for confining a future runner. |
| Dependency audit | `Cargo.lock` is committed. This tree does not run `cargo audit` or `cargo deny` in GitHub Actions. An operator must run those before treating a dependency as reviewed. |
| Clippy | Workspace lints deny `unwrap_used`, `expect_used`, and `panic`, and forbid `unsafe_code`, for crates that opt in. `cargo clippy --workspace --all-targets -- -D warnings` is still not claimed clean. |
| Tests | Unit tests cover the desk gates, the API route table, the Bitcoin journal abort, and the watchdog. There is no fuzz suite and no live end-to-end test. A live end-to-end test would be a send, and send is refused. |
| Input boundary | `port_model::untrusted_reason` folds homoglyphs and one layer of base64 of its needles. A paraphrase that avoids those needles is not matched. It is not a shell sanitizer. The shell path is the structural refusal in `dual_persona_agent`, not the needle list. |
| Unsigned watcher paths | `<root>/.quarantine` and the root files `.watchdog_baseline.json`, `.watchdog_alerts.log`, and `.watchdog.lock` are not in the signed map. A local owner who can write them is outside the signature. The baseline mode is `0600`. |
| Disclosure | See [SECURITY.md](SECURITY.md). There is no separate email. |

Shipping a desk that moves capital requires a signer that is not this process, a confined runner, audited dependencies, and a second human on the capital ticket. None of those are in this tree. The ticket can be armed. It still does not send.

---

## Getting started

**Prerequisites**

· Rust 1.85 or newer (rust-version in the workspace manifest). Edition 2024.
· Cargo.
· Linux kernel with Landlock ABI v6 (Linux 6.12) if you intend to run codebase-watchdog check or watch. keygen, trap, and baseline are not sandboxed. A kernel that cannot enforce the ruleset exits; it does not run the check unconfined.

No market-data vendor is bundled. `skye` does not stay up, and it does not broadcast.

## Build, test, lint

From skye-arr-main/:

```sh
git clone https://github.com/SkyeARR/SkyeAR.git
cd SkyeAR/skye-arr-main
cargo build --release
cargo test
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

The workflows in `.github/workflows/` are `boundaries.yml` (dependency boundaries and the integrity baseline) and `codeql.yml`. There is no `landlock-lanes.yml`. `cargo clippy -- -D warnings` is not claimed clean: `unwrap_used`, `expect_used`, and `panic` are denied and this tree still has call sites.

## Run

```sh
# Closed desk pass. Exits 0. Does not broadcast.
cargo run -p skye

# Dry run only. Without --dry-run, --manifest, and --public-key this exits 2.
cargo run -p mission -- demo "describe the book" operator --dry-run --manifest path --public-key path

# Tree watcher.
cargo run -p integrity --bin codebase-watchdog -- --help
```

The watcher’s --help output documents its exit codes, and the binary’s crate doc repeats them: 0 no differences, 1 differences reported, 2 fatal error, 3 Landlock ENOSYS, 4 Landlock ABI too old, 5 sandbox misconfigured.

There is no paper-trading flag on skye and no config/local.toml. Replay of a recorded sensory stream is the path that does not touch a live venue; see policy/sensory.md.

## Watching the tree

codebase-watchdog (bins/integrity) is the one binary that runs end to end. It walks a directory, signs what it finds, and reports a difference. The walk, the two signatures, the text scan, the decoys, the quarantine rename, and the Linux sandbox live in adapters/integrity. The decision to stop a proposal on a bad signature, a moved path, or a touched decoy lives in domains/safety.

---

```text

SUBCOMMAND   WHAT IT DOES                                               SANDBOXED           EXIT CODES
──────────────────────────────────────────────────────────────────────────────────────────────────────
keygen       Writes a signing key and its public key to a directory.   No                  0 ok, 2 fatal
trap         Writes read-only decoys under <dir>/.watchdog_traps.      No                  0 ok, 2 fatal
             They count only after a later baseline.
baseline     Walks the tree and records both signatures. A baseline    No                  0 ok, 2 fatal
             counts only when both verify.
check        Walks the tree and compares against the baseline. Takes    Yes — Landlock      0 same, 1 differs,
             the lock, loads the public keys, then restricts the        ABI v6              2 fatal, 3 ENOSYS,
             process.                                                                       4 ABI too old,
                                                                                            5 misconfigured
watch        Repeats check on an interval.                              Yes — Landlock      Same as check

                                                                        ABI v6

```

---

Two flags change what check and watch do. --quarantine moves a differing entry into <dir>/.quarantine and does not put a replacement where the file was. --fast compares size and whole-second mtime instead of hashing, and cannot be combined with --quarantine. Changed text files are scanned for a few dangerous patterns. The file is not run, and a symlink is not followed.

---

From skye-arr-main/:
```markdown
cargo run -p integrity --bin codebase-watchdog -- keygen --out-dir keys
cargo run -p integrity --bin codebase-watchdog -- trap <dir>
cargo run -p integrity --bin codebase-watchdog -- baseline <dir> --signing-key keys/default.key --public-key keys/default.pub
cargo run -p integrity --bin codebase-watchdog -- check <dir> --public-key keys/default.pub
cargo run -p integrity --bin codebase-watchdog -- watch <dir> --public-key keys/default.pub --interval 5
```

check and watch take the lock, load the public keys, and only then restrict the process. The binary does not call Landlock itself. SKYE_HEARTBEAT_PATH, when set, is the fifo the supervisor uses for liveness, because the sandboxed process is not allowed to signal outside its domain.

---

## Repository layout

Commands below are run from `skye-arr-main/`.

<table>
  <thead>
    <tr><th>Path</th><th>What is there</th></tr>
  </thead>
  <tbody>
    <tr><td><code>domains/market</code></td><td>regime and the short trend</td></tr>
    <tr><td><code>domains/advisory</code></td><td>new etchings and inscriptions, other bidders, signals, emotion, courage, the two-model agent, and inference routing</td></tr>
    <tr><td><code>domains/risk</code></td><td>drawdown, leverage, the daily target, the cash buffer, asset quality, wallet scores</td></tr>
    <tr><td><code>domains/capital</code></td><td>the book: positions, evaluations, nonces, account and price events</td></tr>
    <tr><td><code>domains/execution</code></td><td>posture, hops, entry, exit, fees, staggered submission, account sequence, UTXO reservation, the empty-account sweep</td></tr>
    <tr><td><code>domains/safety</code></td><td>stop rules: signed-tree check, import boundaries, the halt, and the gate that can hand a decision to a person</td></tr>
    <tr><td><code>domains/sensory</code></td><td>journal-then-sign decisions; no chain calls</td></tr>
    <tr><td><code>domains/observe</code></td><td>audit, metrics, prices, replay, continuity, the dashboard, the supervised worker</td></tr>
    <tr><td><code>domains/gateway</code></td><td>the API in front of missions, backtests, and proposed changes</td></tr>
    <tr><td><code>domains/mission</code></td><td>the mission itself; the process edge is <code>bins/mission</code></td></tr>
    <tr><td><code>domains/foundation</code></td><td>shared identity, the hot-path buffer, the running mean, the Kalman update</td></tr>
    <tr><td><code>ports/</code></td><td>contracts the desk calls or offers; the chain contract has no sockets in it</td></tr>
    <tr><td><code>adapters/chain</code></td><td>Bitcoin transactions, Ethereum broadcast, shared chain identity, the priority lane</td></tr>
    <tr><td><code>adapters/ethereum</code></td><td>Ethereum identity and fee estimates; closed until an executor is supplied</td></tr>
    <tr><td><code>adapters/solana</code></td><td>broadcast, bundles, and shred ingest; one 1228-byte datagram per slot; parsing is left to the consumer</td></tr>
    <tr><td><code>adapters/utxo</code></td><td>UTXO routing</td></tr>
    <tr><td><code>adapters/rpc</code></td><td>which endpoint to use, and reads that stop when the answer is not good enough</td></tr>
    <tr><td><code>adapters/model</code></td><td>the call site for a model provider</td></tr>
    <tr><td><code>adapters/observe</code></td><td>operator-facing facades, and the post-quantum check the dashboard turns red on</td></tr>
    <tr><td><code>adapters/sensory</code></td><td>exchange client and dual-signed sensory records</td></tr>
    <tr><td><code>adapters/integrity</code></td><td>the tree watcher, including <code>scan.rs</code></td></tr>
    <tr><td><code>bins/skye</code></td><td>starts the desk and names the outside pieces; no trading rule lives here</td></tr>
    <tr><td><code>bins/integrity</code></td><td>how an operator starts the tree watcher</td></tr>
    <tr><td><code>bins/mission</code></td><td>arguments, signals, and the process exit for a mission</td></tr>
    <tr><td><code>policy/</code></td><td>authority, the watched tree, which crate may depend on which, Landlock, and the sensory pipeline</td></tr>
  </tbody>
</table>

---

## Finding a piece

<table>
  <thead>
    <tr><th>If you want</th><th>Look in</th></tr>
  </thead>
  <tbody>
    <tr><td>Regime, trend</td><td><code>domains/market/src/regime_detector.rs</code>, <code>trend_tracker.rs</code></td></tr>
    <tr><td>New assets</td><td><code>domains/advisory/src/discovery_poller.rs</code></td></tr>
    <tr><td>Other bidders</td><td><code>domains/advisory/src/competitive_intelligence.rs</code></td></tr>
    <tr><td>Turning a candidate into an intent</td><td><code>domains/advisory/src/autonomous_signal_generator.rs</code></td></tr>
    <tr><td>Leverage</td><td><code>domains/risk/src/adaptive_leverage_engine.rs</code></td></tr>
    <tr><td>Who issued it, who holds it</td><td><code>domains/risk/src/asset_quality_filter.rs</code></td></tr>
    <tr><td>Wallet scores</td><td><code>domains/risk/src/reputation.rs</code></td></tr>
    <tr><td>Daily target, cash buffer</td><td><code>domains/risk/src/obligation_engine.rs</code>, <code>dynamic_buffer_calculator.rs</code></td></tr>
    <tr><td>Shutting the book</td><td><code>domains/risk/src/risk_conductor.rs</code>, <code>domains/safety/src/system_halt.rs</code></td></tr>
    <tr><td>The book</td><td><code>domains/capital/src/runtime_state.rs</code>, <code>portfolio_state_tracker.rs</code></td></tr>
    <tr><td>Hot, yield, cool, defensive, hold</td><td><code>domains/execution/src/execution_clutch.rs</code> (<code>Pathway</code>)</td></tr>
    <tr><td>Hops</td><td><code>domains/execution/src/yield_arb_con.rs</code></td></tr>
    <tr><td>Confirmed entry, the open position, the exit</td><td><code>domains/execution/src/confirmed_liquidity_entry.rs</code>, <code>liquidity_opportunity_service.rs</code>, <code>position_exit_manager.rs</code></td></tr>
    <tr><td>Fee ceiling</td><td><code>domains/execution/src/fee_viability_adapter.rs</code></td></tr>
    <tr><td>The signer</td><td><code>domains/execution/src/aggregated_swap_service.rs</code></td></tr>
    <tr><td>Handing a decision to a person</td><td><code>domains/safety/src/compound_safety_gate.rs</code></td></tr>
    <tr><td>Refusing a chain call that was not authorized</td><td><code>domains/safety/src/safety_pipeline.rs</code></td></tr>
    <tr><td>The two-model agent</td><td><code>domains/advisory/src/dual_persona_agent.rs</code></td></tr>
    <tr><td>Starting that mission</td><td><code>bins/mission</code>, body in <code>domains/mission/src/mission_runner.rs</code></td></tr>
    <tr><td>Routing a model call</td><td><code>domains/advisory/src/mind_router.rs</code>, <code>ports/model</code></td></tr>
    <tr><td>The board</td><td><code>domains/observe/src/skye_ar_dashboard.rs</code></td></tr>
    <tr><td>Looking without changing anything</td><td><code>domains/observe/src/passive_auditor_engine.rs</code>, <code>auditor.rs</code></td></tr>
    <tr><td>Prices, replay, continuity</td><td><code>domains/observe/src/poracle.rs</code>, <code>replay.rs</code>, <code>continuity_store.rs</code></td></tr>
    <tr><td>The API</td><td><code>domains/gateway/src/skyear_api.rs</code></td></tr>
    <tr><td>Post-quantum check</td><td><code>adapters/observe/src/core_pq_adapter.rs</code> implements <code>port_safety::PqcVerifier</code> with Ed25519 + ML-DSA-65. The dashboard joins that port through <code>PortPqcVerifier</code> in <code>domains/observe/src/skye_ar_dashboard.rs</code>. <code>skye</code> runs a self-test from <code>bins/skye/src/main.rs</code> and does not start the dashboard. <code>sign_sha256_hybrid</code> in <code>adapters/integrity/src/crypto.rs</code> signs a SHA-256 digest with the same two algorithms. SHA-256 is the digest, not the signature.</td></tr>
    <tr><td>Sensory pipeline</td><td><code>domains/sensory</code>, <code>adapters/sensory</code>, <code>policy/sensory.md</code></td></tr>
  </tbody>
</table>

---

## Configuration

Values are loaded into Zeroizing and nothing is hardcoded. They are still visible to anything that can read the process environment (/proc/<pid>/environ). Prefer a sealed store before any real key lives here. The sensory adapter does not call a chain method; loading these variables does not start a trade.

The API dispatch core (domains/gateway) takes its key and operator grant as ApiPolicy fields, not environment variables. A normal API key is not enough for `POST /assess`, `/oracle/lock`, `/oracle/unlock`, `/gate/halt`, `/gate/resume`, `/sensory/alert`, `/sensory/halt`, `/ssf/step`, `/api/backtest/run`, `/api/agent/mission`, `/api/agent/explore`, or `/api/evolution/propose`. Classification is exhaustive: `route_requires_operator` has an arm for every route, and an unknown path is 404. POST bodies are refused when `untrusted_reason` matches. That filter is not a shell boundary.

Risk limits, venue allowlists, and model routing are types in the domain crates (RiskPolicy, RunnerPolicy, AgentPolicy, GatePolicy). They are not a documented operator file yet.

The two-model agent defaults (domains/advisory): 8 turns, a reflection every 3 turns, a 400s model timeout, a 180s sandbox timeout. The mission runner default is 20 turns and refuses the same provider id for executor and observer unless allow_same_provider is set. The shipping mission binary does not apply those defaults, because it never builds the runner.

---

> ## Contributing

There is no CONTRIBUTING.md and no code of conduct in the repository yet. But feel free to contribute. Pull requests are still checked.

Useful places to work: safety-gate failure tests, venue adapters behind the existing ports, deterministic replay, and documentation that names the file a behavior lives in.

---

> ## Security

Read [SECURITY.md](SECURITY.md). Assume the adversary can read this repository. Security must not depend on them not reading it.

Private vulnerability reports go through GitHub Security Advisories on this repository. Do not open a public issue for a vulnerability. There is no separate email in this tree.

Live trading is not enabled by the binaries in this tree. A fork that injects transports changes that, and is outside what this repository guarantees.

---

> ## License
Apache License 2.0. See LICENSE.


Posture: skye exits 0 after an in-memory pass. It does not open a venue. SHA-256 on a stored desk artifact is the digest; Ed25519 + ML-DSA-65 over that digest is the boot signature. Clippy -D warnings is not clean. A self-test is not an operator baseline.
