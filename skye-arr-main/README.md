# SkyeAR workspace

This directory is the Cargo workspace. The repository [README](../README.md) says what the desk is for. Run commands from here.

```sh
cargo test -p chain-adapters
cargo clippy -p chain-adapters --all-targets
cargo run -p integrity --bin codebase-watchdog -- --help
```


Posture: Commands run from this directory. The desk behavior is the repository README and SECURITY.md, not this file. cargo test is the check. Clippy -D warnings is not claimed clean. Live send is refused.
