# Plan

Goal: a native Rust T3 Code (server + GPUI client) that is wire-compatible with the T3 mobile app
and real T3 environments, with parity on thread management, remote machines/peer links,
self-orchestration (delegate tasks, worktree threads) and multi-provider agents (Claude, Codex,
Antigravity).

Specs: `docs/reference/{protocol,orchestration,providers,mcp-and-peers,gpui-libghostty}.md`.

## Milestones

- **M1 – headless server the mobile app can drive** (P*, D*, S*, G1, PR1, SV*).
- **M2 – self-orchestration**: MCP tools, delegation, worktree threads (MCP*).
- **M3 – remote**: peer links, linked-environment threads, our client talking to real T3 (PEER*, CL*).
- **M4 – GPUI desktop app** with libghostty terminals (UI*, TERM*).
- **M5 – Codex + Antigravity adapters, polish, parity sweep.**

## Tickets

Status: `todo` / `wip` / `done` (merged to main).

| Id    | Crate          | Ticket                                                                                         | Status |
| ----- | -------------- | ---------------------------------------------------------------------------------------------- | ------ |
| P1    | t3-protocol    | Orchestration v2 wire types: ids, AppThread/Run/TurnItem/…, commands, events, shell/thread stream items; serde round-trip against TS fixtures | done |
| P2    | t3-protocol    | RPC framing + method catalogue + auth/HTTP types (folded into SV1)                              | done |
| D1    | t3-domain      | Pure decide + reducer: thread lifecycle, message.dispatch, run state machine, queue, interrupt, runtime requests | done |
| S1    | t3-store       | SQLite: event log, receipts, projections, outbox; one-tx commit                                 | done |
| G1    | t3-git         | Worktrees (naming, paths, t3.json, setup scripts) + checkpoints (hidden refs) + diffs          | done |
| PR1   | t3-providers   | Provider traits, NDJSON transport, replay harness; Claude CLI stream-json adapter               | done |
| PR2   | t3-providers   | Codex app-server adapter (replay fixtures; live test on Linux)                                  | done |
| PR3   | t3-providers   | ACP adapter + Antigravity flavour                                                               | done |
| SV1   | t3-server      | axum HTTP + WS, auth/pairing/tickets/DPoP, RPC dispatch, subscriptions                         | done |
| SV2   | t3-server      | Orchestrator service, effect worker, provider ingestion, orchestration RPC, /mcp backed by it, delegation wiring (end-to-end turn with Claude) | done |
| SV3   | t3-server      | Orchestration hardening + mobile parity: SV2 review fixes, project/workspace/vcs RPCs, preparing runs with setup scripts, provider session status, HTTP snapshots, MCP thread management | done |
| SV4   | t3-server, t3-store, t3-providers | Crash safety: delegation settlement replayed on boot, process-bound outbox rows retired on restart, effects bound to their own run/turn, scratch-folder cleanup, `/transcript` export, one JSON-RPC peer for Codex + ACP | done |
| MCP1  | t3-mcp         | /mcp streamable HTTP, per-thread tokens, read tools, thread launch/send/read/wait              | done |
| MCP2  | t3-mcp         | delegate_task / task_status / task_cancel + parent wake-up; worktree tools                     | done |
| PEER1 | t3-server      | Peer links (OAuth client, link codes), forwarded MCP calls, thread relay                       | done |
| CL1   | t3-client      | Connection runtime: connect/pair to any T3 server, shell + thread subscriptions, shared reducer | done |
| TERM1 | t3-terminal    | PTY + libghostty-vt grid model                                                                 | done |
| UI1   | t3-app         | GPUI shell: sidebar (envs/projects/threads), thread view, composer                             | done |
| UI2   | t3-app         | Approvals, tool-call rendering, diff view, terminal pane, settings, command palette            | done |
| TERM2 | t3-server, t3-client, t3-app | Server-side terminals over RPC (T3 wire-compatible) + remote terminals in the app | done (branch `t3/server-side-terminals-rpc`) |


## Paused work (weekly usage limit hit 2026-11-30 ~03:00; resets 2026-12-02 08:00 CET)

In-flight branches were checkpointed as `WIP:` commits and pushed to origin (may not build):

| Ticket | Branch | Notes |
| ------ | ------ | ----- |
| SV3 (review SV2 + mobile parity: projects.createNew/ensureScratch, fs/vcs pickers, worktree setup scripts + branch rename, provider status/usage limits, /api/orchestration HTTP snapshots, remaining delegation tools) | `t3/sv3-orchestration-hardening-parity` | 4 commits + WIP |
| PEER1 (peer links, OAuth /oauth/mcp/*, forwarding, thread relay, oracle compat both ways) | `t3/peer-links-peer1` | 1 commit + WIP |
| Linux e2e verification (build/clippy/test + live codex/claude/agy + app on Wayland) | none yet | rerun on matthew-yoga |

To resume: re-send each agent's thread "continue" (their worktrees still exist), or start a fresh
agent on the branch with the original ticket brief.
