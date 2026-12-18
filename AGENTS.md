# Kiln

A native Rust take on [T3 Code](https://github.com/pingdotgg/t3code): tokio server, GPUI desktop
client, libghostty terminals; macOS and Linux. `cargo metadata` lists what each crate owns.

- **Wire compatibility is the hard requirement.** The T3 mobile app and real T3 servers must work
  with our server, and our client with theirs; when unsure, match the TypeScript exactly. Read-only
  T3 clone: `/Users/matthew/Projects/reference/t3code` (Linux: `~/Projects/reference/t3code`; clone
  it there if missing). Never modify it.
- Capture real frames instead of guessing: `scripts/t3-oracle.sh` starts an isolated real T3
  server. Prefer fixtures derived from T3's tests over hand-written ones.
- Our names are Kiln (`kiln-*`, `~/.kiln`, `KILN_*`). Anything on the wire or naming T3 itself keeps
  its T3 name (RPC and event names, `t3.json`, auth paths, MCP tool names, `t3-thread://`).
- `~/.t3/userdata` is the user's live T3 install (port 3773): read only. Kill only PIDs you
  started, never by pattern.
- UI controls need an accessible name and a Click action routed like the pointer's; check them
  in the accessibility tree with headless `agent-desktop` against an isolated Kiln.
- Done means `scripts/check.sh` passes. Commit on your branch; do not merge to main or push.
- Open tickets: `docs/PLAN.md`.
