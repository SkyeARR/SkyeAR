# SkyeAR workspace

This directory is the Cargo workspace. The repository [README](../README.md) says what the desk is for. Run commands from here.

```sh
cargo test -p chain-adapters
cargo clippy -p chain-adapters --all-targets
cargo run -p integrity --bin codebase-watchdog -- --help
```
