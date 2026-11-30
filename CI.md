# CI strategy

The repository currently has a GitLab CI configuration at
[`skye-arr-main/.gitlab-ci.yml`](skye-arr-main/.gitlab-ci.yml). It includes GitLab's
SAST template, but does not currently define Rust build, test, formatting, or Clippy
jobs. GitHub Actions workflows are not currently present.

For local validation, run from `skye-arr-main/`:

```sh
cargo fmt --check
cargo test --workspace
cargo clippy --workspace
```

A future CI update should add these Rust checks to the GitLab pipeline or establish
GitHub Actions as the canonical pipeline; avoid silently duplicating required checks
across both providers.
