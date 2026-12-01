# Binaries

Runtime binaries have not yet been extracted. The following policy is mandatory for
new entries under `bins/*`.

## Production binaries

Production binaries may load real chain endpoints and signing integrations only
when explicitly configured. They must fail closed on missing authorization,
expired deadlines, unavailable evidence, persistence failure, or ambiguous
broadcast state. Private keys and RPC credentials must not be hard-coded or logged.

## Simulation binaries

Simulation binaries may use mock chains and journals only. They must be unable to
select production chain endpoints, production signing services, or production
credentials. Simulation mode must be explicit and visibly represented in status
and journal output.

## Required policy files

Each binary directory must contain `POLICY.md` and declare the binary as one of:

- `production`
- `simulation`

A binary may not combine production transaction submission with simulation claims.
