# Chain adapters: migration and safety boundary

This package brings the Bitcoin, chain-generic, and Ethereum adapter modules under
Cargo workspace compilation and the workspace Rust/Clippy lint policy. Their
implementations are temporarily included from the former root-level source files;
physical source relocation is still pending. Do not add a parallel root-level
adapter implementation.

## Boundary order

`ProposalSource → RiskEvaluator → SafetyAuthority → ExecutionJournal → ChainExecutor`

Risk rejection short-circuits before safety authorization. Safety denial or an
indeterminate/error result blocks both journal writes and chain calls. A successful
authorization must be recorded before the chain executor is invoked. Integration
tests use adversarial probes to assert these side-effect invariants.

Run from the workspace root (`skye-arr-main/`):

```sh
cargo test -p chain-adapters
cargo clippy -p chain-adapters --all-targets
```
