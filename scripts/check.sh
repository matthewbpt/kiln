#!/usr/bin/env bash
# Everything CI checks, in its order: formatting, clippy (warnings are errors), every test
# (`--no-fail-fast`, so one failing binary does not hide the rest). The repository rules are tests
# in crates/kiln-repo-lints.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
