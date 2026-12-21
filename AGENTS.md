# Kiln

Kiln: a native Rust harness for coding agents (Claude Code, Codex, Antigravity), inspired by
[T3 Code](https://github.com/pingdotgg/t3code) and wire-compatible with it. Tokio server + GPUI
desktop client + libghostty terminals. Runs on macOS and Linux.

Our own identity is Kiln (crates `kiln-*`, binaries `kiln` / `kiln-server`, `~/.kiln`, `KILN_*`
variables, `kiln/` worktree branches). Anything that crosses the wire or names T3 itself keeps its
T3 name: RPC, command and event names, `t3.json`, auth and pairing paths and headers, MCP tool names
(`t3_thread_send`, …), `t3-thread://` links, and the import's reading of `~/.t3/userdata`.

**Hard requirement: wire compatibility.** The T3 Code mobile app and real T3 Code environments must
be able to connect to our server, and our client must connect to real T3 servers. When in doubt,
match the TypeScript implementation's wire behaviour exactly.

## Reference material

- Read-only t3code clone: `/Users/matthew/Projects/reference/t3code` (on Linux machines it may live
  at `~/Projects/reference/t3code`; clone `https://github.com/pingdotgg/t3code` there if missing).
  Never modify it.
- Our distilled specs: `docs/reference/*.md` (protocol, orchestration, providers, MCP & peer links,
  GPUI/libghostty). Read the ones relevant to your task before coding. Fix them if you find them wrong.
- Open tickets (in progress, todo, backlog) are GitHub issues (`gh issue list`); the issue body is the
  spec. When a ticket is merged, close its issue and add its row to `docs/DONE.md` (don't read that
  whole; search it by ticket id when you need a feature's history).

## Compatibility oracle: a real T3 server

The real T3 CLI is installed at `~/.t3/bin/t3` (Mac). Run an **isolated** reference server to
compare wire behaviour against ours:

```sh
REF=$(mktemp -d); ~/.t3/bin/t3 serve --base-dir "$REF" --port 3790 --no-browser &   # remember the PID
~/.t3/bin/t3 auth --help    # / `t3 pair` to mint pairing credentials for it (pass --base-dir "$REF")
```

Always pass `--base-dir` to a temp dir and a port other than 3773, and kill only the PID you started.
Capturing real frames from it beats guessing.

## Layout

| Crate            | Owns                                                                                    |
| ---------------- | --------------------------------------------------------------------------------------- |
| `kiln-protocol`  | Wire types (serde) matching `packages/contracts`, RPC framing, ids. No I/O.             |
| `kiln-domain`    | Orchestrator: commands → events → projections. Pure, no I/O.                            |
| `kiln-store`     | SQLite persistence (events, projections, receipts, outbox).                             |
| `kiln-search`    | Thread search: query folding, message grading, snippets, highlights, ranking. Pure.     |
| `kiln-git`       | Git worktrees, checkpoints (hidden refs), diffs.                                        |
| `kiln-providers` | Provider trait + adapters: Claude (CLI stream-json), Codex (app-server), ACP/Antigravity |
| `kiln-mcp`       | T3 MCP server exposed to agents (orchestration tools).                                  |
| `kiln-html`      | `html_preview` / `html_render`: T3's page theme and bootstrap, page checks, headless Chrome (installed) over CDP. |
| `kiln-server`    | HTTP/WebSocket server, auth/pairing, RPC dispatch, effect worker, peer links. Bin `kiln-server`. |
| `kiln-client`    | Connection runtime + client state (UI-agnostic), talks to any T3 server.                |
| `kiln-terminal`  | PTY + libghostty VT state, UI-agnostic grid model.                                      |
| `kiln-app`       | GPUI desktop app. Bin `kiln`. Embeds the server.                                        |
| `kiln-icons`     | Dev tool: `cargo run -p kiln-icons` regenerates the committed icon assets from `assets/icon.svg`. Not linked into the app. |

Shared dependency versions go in the root `[workspace.dependencies]`.

## How we work (implementor agents)

1. Read your ticket (a GitHub issue, `gh issue view <n>`) (or the brief you were given) and the relevant `docs/reference` docs.
2. Implement with the `tdd` skill (red → green, vertical slices). The seams listed in your brief are
   **pre-agreed by the orchestrator** — treat them as confirmed by the user; don't stop to ask. If you
   must add a seam, pick it yourself and note it in your final report.
3. Then review your own diff with the `code-review` skill (against `main`) and fix what it finds.
4. Before finishing: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
   `cargo test --workspace --no-fail-fast` all pass (without `--no-fail-fast` cargo stops at the first failing test binary and hides the rest). Commit on your branch with clear messages. **Do not merge to
   main and do not push** — the orchestrator merges.
5. Final report: what you built, seams tested, anything deferred, commit sha, branch.

Prefer wire fixtures copied/derived from the TS repo's tests over hand-invented frames. Keep
modules deep and interfaces small. YAGNI.

## UI accessibility

Give every new or changed interactive control a descriptive accessible name, including icon-only
buttons and custom triggers. Expose semantic accessibility actions for the control's behavior,
including Click for activation, and route them through the same behavior as pointer and keyboard
input. Verify the accessible name and action in the accessibility tree and confirm the resulting
UI state after invoking the action. On macOS, use headless `agent-desktop` against an isolated Kiln
instance for this check.

## Safety

- `~/.t3/userdata` is the user's **live** T3 Code install (running on port 3773). Read only. Never
  start a server against it or write to it.
- Our dev servers use their own home dir (e.g. `KILN_HOME=$(mktemp -d)`) and ports other than 3773.
- Never kill processes by pattern (`pkill -f`, etc.). Only kill PIDs you spawned.
- Never commit secrets.

## Gotchas

- `serde_json` has `preserve_order` enabled workspace-wide (GPUI's deps force it via feature
  unification anyway). JSON object key order is insertion order — test against that, and run
  `cargo test --workspace` (not just `-p <crate>`) since feature unification changes behaviour.
- If `Cargo.lock` conflicts when rebasing/merging, take either side and let cargo regenerate it.

## Agent skills

### Issue tracker

Issues live in GitHub Issues (`matthewbpt/kiln`, via `gh`). See `docs/agents/issue-tracker.md`.

### Triage labels

Default vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: root `GLOSSARY.md` + `docs/adr/`. See `docs/agents/domain.md`.
