#!/usr/bin/env bash
# One replicate of the agent-text ablation (PREREGISTRATION.md):
#
#   scripts/agent-eval/run.sh <A|B|C> <replicate> <base-commit>
#
# Builds an isolated clone under $EVAL_ROOT (default /tmp/kiln-eval) with no history before the
# base (old docs cannot be read from git), applies the condition's text, gives it a clone of the
# prebuilt target dir, and runs Claude Code headless on the task. Writes <run>/transcript.jsonl.
set -euo pipefail

condition="$1" replicate="$2" base="$3"
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
root="${EVAL_ROOT:-/tmp/kiln-eval}"
run="$root/runs/$condition-$replicate"
work="${EVAL_WORK:-$root/work/$condition-$replicate}"
original=fa800c2 # the text as it was before this audit

rm -rf "$run" "$work"
mkdir -p "$run" "$(dirname "$work")"

# A fresh tree of the base, as one root commit.
mkdir -p "$work"
git -C "$repo" archive "$base" | tar -x -C "$work"
cd "$work"
git init -q -b main
git add -A
git -c user.name=Kiln -c user.email=kiln@example.invalid commit -q -m "Kiln"

# Identical in every condition: text-size lints cannot fail because of the text under test.
perl -pi -e 's/const BUDGET: usize = [0-9_]+;/const BUDGET: usize = 100_000;/' \
  crates/kiln-repo-lints/tests/repo.rs
perl -0pi -e 's/#\[test\]\nfn markdown_names_only_files_that_exist/#[test]\n#[ignore]\nfn markdown_names_only_files_that_exist/' \
  crates/kiln-repo-lints/tests/repo.rs

minimal="$(cat AGENTS.md)"
case "$condition" in
  A)
    git -C "$repo" archive "$original" AGENTS.md docs | tar -x -C "$work"
    mkdir -p .claude/skills
    cp -RL "$HOME/.claude/skills/tdd" "$HOME/.claude/skills/code-review" .claude/skills/
    ;;
  B)
    rm -rf docs/specs docs/DONE.md
    printf '%s\n- T3 distilled: `docs/reference/*.md` (protocol, orchestration, providers, mcp-and-peers,\n  usage, ...). Read the ones your task touches before coding; fix them if wrong.\n' \
      "$minimal" > AGENTS.md
    ;;
  C)
    rm -rf docs/specs docs/DONE.md docs/reference/*.md
    ;;
  *) echo "condition must be A, B or C" >&2; exit 2 ;;
esac
git add -A
git -c user.name=Kiln -c user.email=kiln@example.invalid commit -q -m "docs: agent instructions"
git checkout -q -b task
git rev-parse HEAD > "$run/start"

# The prebuilt target, cloned copy-on-write (APFS); workspace crates rebuild for the new path.
target="${EVAL_TARGET:-$repo/target}"
cp -c -R "$target" "$work/target" 2>/dev/null || cp -R "$target" "$work/target"

# Three replicates build at once on one machine: the same share of it for each.
export CARGO_BUILD_JOBS=4

flags=(--model opus --output-format stream-json --verbose --dangerously-skip-permissions
  --setting-sources project --strict-mcp-config --mcp-config '{"mcpServers":{}}'
  --no-session-persistence --max-budget-usd 40)
[[ "$condition" == A ]] || flags+=(--disable-slash-commands)

[[ -z "${EVAL_DRY:-}" ]] || exit 0
date +%s > "$run/started_at"
set +e
timeout 5400 claude -p "$(cat "$here/task.txt")" "${flags[@]}" > "$run/transcript.jsonl" 2> "$run/stderr.log"
echo $? > "$run/exit"
set -e
date +%s > "$run/ended_at"
