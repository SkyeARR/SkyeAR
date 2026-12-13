A review rejects a `Cargo.toml` that points outward.

| Crate kind | May depend on | May not depend on |
|---|---|---|
| `domain-foundation` | nothing in this workspace | ports, other domains, adapters, bins |
| any other `domain-*` | `domain-foundation`, the ports it calls | adapters, bins |
| `port-*` | `domain-foundation` | domains that are not foundation, adapters, bins |
| `adapter-*` | the port it implements, `domain-foundation` | bins, domain services |
| `bins/*` | the driving ports it calls, the adapters it constructs | nothing further; it contains no rule |

`landlock` is a dependency of `adapter-integrity` only. `domain-safety` cannot name it.
`bins/mission` calls `domain-mission`. That is the process edge, not a domain rule.
`bins/skye` calls `domain-safety::safety_pipeline`. That is the same kind of edge: the binary wires ports and does not contain a trading rule.


Posture: A domain crate must not depend on an adapter. This file is the review rule. It does not compile a crate and it does not open a socket.
