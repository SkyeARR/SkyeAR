# SkyeAR

**Rust Workspace** — Multi-chain execution, risk management, and autonomous agent platform (Solana, Ethereum, Bitcoin) with hardened continuity, durable event journaling, and strict architectural boundaries.

## Status

Active workspace migration.
Core foundational crates (`crates/*`), hexagonal ports (`ports/*`), the `regime` domain (`domains/*`), and the staged `chain-adapters` package (`adapters/chain`) are structured in the Cargo workspace.
Legacy root-level `.rs` modules continue to migrate into workspace crates and binaries.

## System Purpose

SkyeAR implements a safety-first, fail-closed platform where:
- **Intelligence** proposes
- **Risk** constrains and authorizes
- **Safety Authority** validates
- **Chain Workers** execute only authorized plans

Every execution boundary enforces fail-closed behavior when required safety evidence is absent, stale, invalid, or contradictory.

## Safety Model

```text
Intelligence proposes.
Risk constrains.
The safety authority authorizes.
The chain worker executes.
```

Failure-closed guarantees are applied at every boundary.

## Workspace Layout

```text
skye-arr-main/
├── README.md
├── Cargo.toml
├── .gitlab-ci.yml
├── policies/
├── adapters/
│   └── chain/             staged Bitcoin, Ethereum, and generic chain adapters
├── crates/                core primitives and infrastructure
├── ports/                 hexagonal port interfaces
├── domains/               domain logic
└── *.rs                   remaining legacy modules pending migration
```

## Migration Dashboard

| Legacy area | Status | Workspace location | Notes |
|---|---|---|---|
| `Bitcoinchainadapter.rs` | In progress | `adapters/chain` | Included through workspace crate; physical source relocation pending |
| `ChainExecutionAdapter.rs` | In progress | `adapters/chain` | Included through workspace crate; physical source relocation pending |
| `EthChainAdapter.rs` | In progress | `adapters/chain` | Included through workspace crate; physical source relocation pending |
| Core crates, ports, and `domains/regime` | Migrated | `crates/*`, `ports/*`, `domains/regime` | Included in Cargo workspace |
| Runtime binaries | Pending | `bins/*` | Not yet extracted |
| Remaining root modules | Pending | To be assigned per domain or adapter crate | Migration in progress |

## Runtime Containers

Containerized binaries (`bins/*`) are not yet extracted.
Each future binary must declare its own `POLICY.md` separating production chain workers from simulation/sandbox runners.

## Quick Start

**Prerequisites**
- Rust 1.85+ (Edition `2024`)

**Build and test the workspace**

```bash
cd skye-arr-main
cargo build --workspace
cargo test --workspace
cargo clippy --workspace
```

## Adversarial Integration Tests

The chain-adapter package includes a fail-closed pipeline integration suite:

```bash
cd skye-arr-main
cargo test -p chain-adapters
```

It verifies that risk rejection and safety denial stop before journal writes and chain calls, and that journal failure prevents chain execution.

## Configuration

- Workspace compiler and Clippy lints are inherited by member crates:
  - `unsafe_code = "forbid"`
  - `deny` on `unwrap_used`, `expect_used`, `panic`, `float_cmp`
- All policy documents are validated and versioned through `core-policy`.

## CI Strategy

GitHub Actions is not currently configured. The repository uses the GitLab mirror configuration in [`skye-arr-main/.gitlab-ci.yml`](skye-arr-main/.gitlab-ci.yml). The current mirror enables GitLab SAST but does not yet run the full Rust format, test, and Clippy matrix.

Until parity is added, CI is validated locally with:

```bash
cargo fmt --check
cargo test --workspace
cargo clippy --workspace
```

See [`CI.md`](CI.md) for the intended strategy.

## Security & Compliance

- `unsafe_code` is forbidden across the workspace
- GitLab SAST is configured in `.gitlab-ci.yml`
- Cryptographic digests and domain-separated commitment chains are provided by `core-integrity`
- Durable state transitions and atomic snapshot replacement are governed by `core-journal` and `core-store`
- Report concerns through [`SECURITY.md`](SECURITY.md)

## Documentation

### Central Policies

- [`policies/execution-authority.md`](policies/execution-authority.md)
- [`policies/journal-durability.md`](policies/journal-durability.md)
- [`policies/correlation-id.md`](policies/correlation-id.md)
- [`policies/time-and-clocks.md`](policies/time-and-clocks.md)
- [`policies/error-taxonomy.md`](policies/error-taxonomy.md)
- [`policies/lifecycle.md`](policies/lifecycle.md)

### Crate & Domain Documentation

Each crate and domain directory contains its own `README.md` and, where applicable, `POLICY.md`. Refer to them for subsystem-specific details.

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md). Proposed migrations must preserve fail-closed ordering and add adversarial tests.

## License

The workspace manifest intentionally declares `Proprietary`, and the repository currently has no open-source license. The public source is therefore not granted a permissive or copyleft license for reuse; it may be viewed and researched on GitHub unless a separate written grant is provided. If open research distribution is intended, the owner should add an approved license file and update `license =` in `Cargo.toml` consistently.

---

**Built with love for secure, deterministic, multi-chain autonomy.**
SkyeAR — where risk is never traded away.
