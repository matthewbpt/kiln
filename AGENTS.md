# Kiln

A native Rust take on [T3 Code](https://github.com/pingdotgg/t3code): tokio server, GPUI desktop
client, libghostty terminals; macOS and Linux. `cargo metadata` lists what each crate owns.

- **Wire compatibility is the hard requirement.** The T3 mobile app and real T3 servers must work
  with our server, and our client with theirs; when unsure, match the TypeScript exactly. Read-only
  T3 clone: `~/projects/reference/t3code` (clone it there if missing). Never modify it.
- `docs/reference/*.md` distils T3's behaviour (protocol, orchestration, providers, MCP and peer
  links, GPUI/libghostty). Read only what your task touches; T3's source wins, so fix a doc that is
  wrong.
- Capture real frames instead of guessing: `scripts/t3-oracle.sh` starts an isolated real T3
  server. Prefer fixtures derived from T3's tests over hand-written ones.
- Our names are Kiln (`kiln-*`, `~/.kiln`, `KILN_*`). Anything on the wire or naming T3 itself keeps
  its T3 name (RPC and event names, `t3.json`, auth paths, MCP tool names, `t3-thread://`).
- `~/.t3/userdata` is the user's live T3 install (port 3773): read only. Run dev servers with a
  temporary `KILN_HOME` on another port. Kill only PIDs you started, never by pattern.
- The app's server is a process of its own that outlives it. Start an isolated Kiln app with
  `--stop-server-on-quit`, so that its server and providers end with it (`KILN_EXIT_AFTER` implies
  it). It runs the `kiln-server` beside it: build both.
- UI controls need an accessible name and a Click action routed like the pointer's; check them
  in the accessibility tree with headless `agent-desktop` against an isolated Kiln.
- Done means `scripts/check.sh` passes. Commit on your branch; do not merge to main or push.
- Tickets are GitHub issues (`gh issue view <n>`); the body is the spec. When one is merged, close
  it; closed issues and git history are the record of finished work.

## Agent skills

- Issue tracker: GitHub Issues on `matthewbpt/kiln`. See `docs/agents/issue-tracker.md`.
- Triage labels: the default vocabulary. See `docs/agents/triage-labels.md`.
- Domain docs: single-context, root `GLOSSARY.md` and `docs/adr/`. See `docs/agents/domain.md`.
