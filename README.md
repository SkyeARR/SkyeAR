# SkyeAR

**Rust Workspace** — Multi-chain execution, risk management, and autonomous agent platform (Solana, Ethereum, Bitcoin) with hardened continuity, durable event journaling, and strict architectural boundaries.

## Status

Active workspace migration.  
Core foundational crates (`crates/*`), hexagonal ports (`ports/*`), and the `regime` domain (`domains/regime`) are already structured in the Cargo workspace.  
Legacy root-level `.rs` modules are being migrated into workspace crates and binaries.

## System Purpose

SkyeAR implements a safety-first, fail-closed platform where:
- **Intelligence** proposes
- **Risk** constrains and authorizes
- **Safety Authority** validates
- **Chain Workers** execute only authorized plans

Every execution boundary enforces fail-closed behavior when required safety evidence is absent, stale, invalid, or contradictory.

## Safety Model

```
Intelligence proposes.
Risk constrains.
The safety authority authorizes.
The chain worker executes.
```

Failure-closed guarantees are applied at every boundary.

## Workspace Layout

```text
skye-arr/  ├── README.md                 # This file
          ├── Cargo.toml
          ├── .gitlab-ci.yml
          ├── policies/                  # Workspace-wide operational policies
          ├── execution-authority.md
          ├── journal-durability.md
          ├── correlation-id.md
          ├── time-and-clocks.md
          ├── error-taxonomy.md
          ├── lifecycle.md
          ├── crates/                   # Core foundational crates
          │   ├── core-bounded/
          │   ├── core-error/
          │   ├── core-fixed/
          │   ├── core-integrity/
          │   ├── core-journal/
          │   ├── core-lifecycle/
          │   ├── core-observability/
          │   ├── core-policy/
          │   ├── core-resilience/
          │   ├── core-store/
          ├── ports/                    # Hexagonal port interfaces
          │   ├── chain-port/
          │   ├── market-port/
          │   ├── model-port/
          │   ├── notification-port/
          ├── domains/                  # Domain logic
          ├── regime/
          ├── *.rs                      # Legacy root modules (pending migration)
```

## Runtime Containers

Containerized binaries (`bins/*`) are not yet extracted.  
Each future binary will declare its own `POLICY.md` separating production chain workers from simulation/sandbox runners.

## Quick Start

**Prerequisites**  
- Rust 1.85+ (Edition `2024`)

**Build the workspace**

```bash
cargo build --workspace
```

## Configuration

- Workspace-wide compiler and Clippy lints are enforced in `Cargo.toml`:
  - `unsafe_code = "forbid"`
  - `deny` on `unwrap_used`, `expect_used`, `panic`, `float_cmp`
- All policy documents are validated and versioned via `core-policy` (`PolicyDocument`, `PolicyVersion`)

## Testing & Linting

```bash
cargo test --workspace
cargo clippy --workspace
```

## Security & Compliance

- `unsafe_code` is forbidden across the entire workspace
- GitLab SAST enabled in `.gitlab-ci.yml`
- Cryptographic digests and domain-separated commitment chains provided by `core-integrity`
- Durable state transitions and atomic snapshot replacement governed by `core-journal` and `core-store`

## Documentation

### Central Policies

- [`policies/execution-authority.md`](policies/execution-authority.md)
- [`policies/journal-durability.md`](policies/journal-durability.md)
- [`policies/correlation-id.md`](policies/correlation-id.md)
- [`policies/time-and-clocks.md`](policies/time-and-clocks.md)
- [`policies/error-taxonomy.md`](policies/error-taxonomy.md)
- [`policies/lifecycle.md`](policies/lifecycle.md)

### Crate & Domain Documentation

Each crate and domain directory contains its own `README.md` and (where applicable) `POLICY.md`.  
Refer to those files for subsystem-specific details.

## Contributing

1. Ensure Rust 1.85+ and the latest `stable` toolchain are installed.
2. Run `cargo fmt` and `cargo clippy --fix --all-targets --allow-dirty --allow-staged`.
3. Add new crates under `crates/`, ports under `ports/`, or domains under `domains/`.
4. Update `.gitlab-ci.yml` when adding CI jobs.
5. Document new public APIs in the corresponding `README.md`.

## License

This project doesn't have a license., but it's got the keys!! under the terms defined in the root. 
Please consult the file(s) in the repository root for the exact license text.

---

**Built with love for secure, deterministic, multi-chain autonomy.**  
SkyeAR — where risk is never traded away.
