#!/bin/sh
# Checks the two programs of a package against each other: `kiln-server` has built-in Tailscale if
# `kiln` has it, starts on an empty home, answers and stops. The other package checks use this.
#
#   scripts/check-server-program.sh KILN KILN_SERVER
set -eu

fail() { echo "check-server-program: FAIL: $*" >&2; exit 1; }

[ $# -eq 2 ] || fail "usage: $0 KILN KILN_SERVER"
app=$1
server=$2

# Go keeps its package names in the program, also in a stripped one.
has_tailscale() { LC_ALL=C grep -aq 'tailscale\.com/tsnet\.(\*Server)' "$1"; }
if has_tailscale "$app"; then
  has_tailscale "$server" || fail "kiln has built-in Tailscale, but kiln-server doesn't"
  tailscale="built-in Tailscale in both"
else
  ! has_tailscale "$server" || fail "kiln-server has built-in Tailscale, but kiln doesn't"
  tailscale="built-in Tailscale in neither"
fi

home=$(mktemp -d)
pid=
cleanup() {
  [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
  rm -rf "$home"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
off='{"enabled": false}'
echo "{\"providers\": {\"claudeAgent\": $off, \"codex\": $off, \"antigravity\": $off, \"vibe\": $off}}" \
  > "$home/settings.json"
export HOME="$home" KILN_HOME="$home" SHELL=/bin/sh

"$server" serve --host 127.0.0.1 --port 0 > "$home/output" 2>&1 &
pid=$!
tries=0
until status=$("$server" status 2>/dev/null); do
  kill -0 "$pid" 2>/dev/null || { cat "$home/output" >&2; fail "kiln-server did not start"; }
  tries=$((tries + 1))
  [ "$tries" -lt 150 ] || { cat "$home/output" >&2; fail "kiln-server did not answer"; }
  sleep 0.2
done
echo "$status" | grep -q "pid $pid," || fail "another server answered: $status"
"$server" stop >/dev/null 2>&1 || fail "kiln-server did not stop"
wait "$pid" || fail "kiln-server failed as it stopped"
pid=
echo "  ok: kiln-server starts and stops; $tailscale"
