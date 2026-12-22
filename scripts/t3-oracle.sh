#!/usr/bin/env bash
# Starts an isolated real T3 Code server to compare wire behaviour against Kiln's.
#
#   scripts/t3-oracle.sh [port]          # default 3790
#
# Prints the server's PID and base dir; stop it with `kill <PID>` (that PID only). Mint pairing
# credentials with `~/.t3/bin/t3 auth --help` / `t3 pair`, passing the same `--base-dir`.
#
# Safe by construction: the base dir is always a fresh temporary folder (never ~/.t3, the user's
# live install), and port 3773 (the live server's) is refused.
set -euo pipefail

port="${1:-3790}"
t3="${T3_CLI:-$HOME/.t3/bin/t3}"

if [[ "$port" == 3773 ]]; then
  echo "refusing port 3773: the user's live T3 Code server uses it" >&2
  exit 2
fi
if [[ ! -x "$t3" ]]; then
  echo "no T3 CLI at $t3 (set T3_CLI)" >&2
  exit 2
fi

base="$(mktemp -d "${TMPDIR:-/tmp}/t3-oracle.XXXXXX")"
"$t3" serve --base-dir "$base" --port "$port" --no-browser >"$base/server.log" 2>&1 &
pid=$!
echo "T3 oracle: pid=$pid port=$port base-dir=$base log=$base/server.log"
