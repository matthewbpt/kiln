#!/usr/bin/env bash
# Replicates one at a time from one fixed folder, so the prebuilt target's fingerprints match and a
# run only rebuilds what its agent changed (parallel clones each rebuilt the workspace and filled
# the disk). Each run's target is deleted once it is graded.
#
#   scripts/agent-eval/sequential.sh <base-commit> <A-2> <B-2> ...
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="${EVAL_ROOT:-/tmp/kiln-eval}"
base="$1"; shift
export EVAL_WORK="$root/work/slot" EVAL_TARGET="$root/target-base"

if [[ ! -d "$EVAL_TARGET" ]]; then
  # Built once at the slot's path, from a condition tree (the code is the same in every condition).
  EVAL_DRY=1 EVAL_TARGET=/nonexistent "$here/run.sh" C prebuild "$base" || true
  rm -rf "$EVAL_WORK/target"
  (cd "$EVAL_WORK" && CARGO_TARGET_DIR="$EVAL_TARGET" cargo test --workspace --no-run \
     && CARGO_TARGET_DIR="$EVAL_TARGET" cargo clippy --workspace --all-targets)
  rm -rf "$root/runs/C-prebuild"
fi

for id in "$@"; do
  "$here/run.sh" "${id%-*}" "${id#*-}" "$base"
  # A run the usage limit refused did no work: stop rather than grade an untouched tree.
  if grep -q '"rateLimitType":"[a-z_]*","overageStatus":"rejected"\|"status":"rejected"' \
      "$root/runs/$id/transcript.jsonl" && ! grep -q '"type":"tool_use"' "$root/runs/$id/transcript.jsonl"; then
    echo "rate limited at $id; stopping" >&2
    exit 3
  fi
  "$here/grade.sh" "$id"
  rm -rf "$EVAL_WORK/target"
  rm -rf "$root/work/$id"
  mv "$EVAL_WORK" "$root/work/$id"
done
