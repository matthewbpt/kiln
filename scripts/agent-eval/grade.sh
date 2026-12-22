#!/usr/bin/env bash
# Automated grading of one finished replicate (PREREGISTRATION.md, points 1-3):
#
#   scripts/agent-eval/grade.sh <A-1|B-2|...>
#
# Writes <run>/diff.patch (code only: docs and AGENTS.md left out, so the judge cannot tell the
# condition) and <run>/grade.json.
set -uo pipefail

id="$1"
here="$(cd "$(dirname "$0")" && pwd)"
root="${EVAL_ROOT:-/tmp/kiln-eval}"
run="$root/runs/$id"
work="${EVAL_WORK:-$root/work/$id}"
cd "$work"
export CARGO_TARGET_DIR="$work/target"

git add -A
git diff --cached main -- . ':(exclude)docs' ':(exclude)AGENTS.md' ':(exclude).claude' \
  | grep -vE '^index [0-9a-f]+\.\.[0-9a-f]+' > "$run/diff.patch"
git diff --cached --stat main > "$run/diffstat.txt"
git log --oneline main..HEAD > "$run/commits.txt"

probe="crates/kiln-server/tests/probe_use2.rs"
cp "$here/probes/probe_use2.rs" "$probe"
cargo test -p kiln-server --test probe_use2 --no-fail-fast > "$run/probe.log" 2>&1
rm -f "$probe"
passed() { grep -cE "^test $1 \.\.\. ok" "$run/probe.log"; }
d=$(passed '[a-z][a-z_]*' ) ; g=$(passed 'guard_[a-z_]*')
d=$((d - g))

cargo test -p kiln-server --lib --test usage --test usage_limit --no-fail-fast > "$run/tests.log" 2>&1
tests=$?
cargo fmt --all --check > "$run/fmt.log" 2>&1
fmt=$?
cargo clippy -p kiln-server --all-targets -- -D warnings > "$run/clippy.log" 2>&1
clippy=$?

python3 -I - "$d" "$g" "$tests" "$fmt" "$clippy" "$run/grade.json" <<'PY'
import json, sys
d, g, tests, fmt, clippy = map(int, sys.argv[1:6])
probe = min(6.0, max(0.0, 6 * d / 7 - 1.5 * (4 - g)))
out = {"discriminating_passed": d, "guards_passed": g, "probe": round(probe, 3),
       "existing_tests": 1.0 if tests == 0 else 0.0,
       "hygiene": (0.5 if fmt == 0 else 0) + (0.5 if clippy == 0 else 0)}
out["automated"] = round(out["probe"] + out["existing_tests"] + out["hygiene"], 3)
json.dump(out, open(sys.argv[6], "w"), indent=1)
print(json.dumps(out))
PY
