production

This binary wires in-memory chain factories and calls `domain-safety::safety_pipeline`. It does not reimplement a domain rule and it does not open a venue connection.



Posture: The binary wires in-memory factories and one safety-pipeline pass. It also runs lineage (bootstrap, registry, integration, Welford, one state-space tick, core MCP, dry-run red team, one evolution cycle, one flat emotion update). It does not open a venue and it does not call SelfEvolutionLoop::start.
