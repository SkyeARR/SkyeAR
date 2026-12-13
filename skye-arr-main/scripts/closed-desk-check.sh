#!/bin/sh
# Local stand-in for the checks GitHub Actions on skyeRay does not run.
# The token that pushes this tree cannot edit .github/workflows.
set -eu
cd "$(dirname "$0")/.."

if grep -nE '^[[:space:]]*(adapter-[a-z0-9-]+|chain-adapters)[[:space:]]*=' domains/*/Cargo.toml; then
  echo "a domain crate depends on an adapter" >&2
  exit 1
fi

cargo test --offline -p adapter-model -p domain-gateway -p port-model -p skye -- --test-threads=8
echo "closed desk checks passed; live send is still refused"
