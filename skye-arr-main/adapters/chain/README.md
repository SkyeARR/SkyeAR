# Chain adapters

This package is the chain adapter. It is not the application design.

Journal and chain execution are separate driven ports. The call order inside
`safety_pipeline` is provisional behavior of that module, not a rule of this
package. Nothing here orders a journal write relative to a chain call. The
fail-closed probes include that module by path so this crate does not depend
on a domain crate.

Run from the workspace root (`skye-arr-main/`):

```sh
cargo test -p chain-adapters
cargo clippy -p chain-adapters --all-targets
```


Posture: This package does not order a journal write before a chain call. Concrete adapters in this package can broadcast when a caller supplies a client and a transaction. skye does not construct those clients.
