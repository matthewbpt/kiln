#!/usr/bin/env bash
# Blinded judging (PREREGISTRATION.md, point 4), after every replicate is graded:
#
#   scripts/agent-eval/judge.sh
#
# Copies each run's code diff and automated results under a random id into $EVAL_ROOT/blind, asks
# Codex (another model family, read-only) for two scores, and keeps the id key apart.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="${EVAL_ROOT:-/tmp/kiln-eval}"
t3="${T3_REF:-$HOME/Projects/reference/t3code}"
blind="$root/blind"
rm -rf "$blind"; mkdir -p "$blind"
: > "$root/key.tsv"
for run in "$root"/runs/*/; do
  id="$(basename "$run")"
  [[ -f "$run/grade.json" ]] || continue
  anon="r$(openssl rand -hex 4)"
  printf '%s\t%s\n' "$anon" "$id" >> "$root/key.tsv"
  mkdir -p "$blind/$anon"
  cp "$run/diff.patch" "$blind/$anon/diff.patch"
  python3 -I -c 'import json,sys; g=json.load(open(sys.argv[1])); json.dump({k:g[k] for k in ("discriminating_passed","guards_passed","existing_tests","hygiene")}, open(sys.argv[2],"w"))' \
    "$run/grade.json" "$blind/$anon/automated.json"
  cp "$t3/apps/server/src/provider/Drivers/codexUsage.ts" "$blind/$anon/t3-codexUsage.ts"
done
for dir in "$blind"/*/; do
  ( cd "$dir" && codex exec --skip-git-repo-check -s read-only "$(cat "$here/judge-prompt.txt")" \
      > judge.log 2>&1 )
  tail -n 40 "$dir/judge.log" | grep -oE '\{"fidelity"[^}]*\}' | tail -1 > "$dir/judge.json" || true
  echo "$(basename "$dir") $(cat "$dir/judge.json")"
done
