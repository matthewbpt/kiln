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
| SV5   | t3-server, t3-store | Peer-link review fixes: `peerLinks.pairLink` needs the scopes it hands out, restart replay settles parents of remote-only tasks; `peerLinks.answerRequest` deferred | done |
| SV6   | t3-server, t3-providers | Provider items that failed to decode: a `todo_list` step in progress went out as `in_progress` (wire is `running`), so Claude/Codex/ACP todo lists were dropped; the adapters' own `user_message` echo is skipped before decoding (the domain owns it); the drop warning names the item kind. Exhaustive item/request decode tests + opt-in live Claude test | done |
| MCP1  | t3-mcp         | /mcp streamable HTTP, per-thread tokens, read tools, thread launch/send/read/wait              | done |
| MCP2  | t3-mcp         | delegate_task / task_status / task_cancel + parent wake-up; worktree tools                     | done |
| PEER1 | t3-server      | Peer links (OAuth client, link codes), forwarded MCP calls, thread relay                       | done |
| PEER2 | t3-server/app  | Remote delegate_task + follower, history route, client pairing via links, linked environments in Settings | done |
| CL1   | t3-client      | Connection runtime: connect/pair to any T3 server, shell + thread subscriptions, shared reducer | done |
| TERM1 | t3-terminal    | PTY + libghostty-vt grid model                                                                 | done |
| UI1   | t3-app         | GPUI shell: sidebar (envs/projects/threads), thread view, composer                             | done |
| UI2   | t3-app         | Approvals, tool-call rendering, diff view, terminal pane, settings, command palette            | done |
| TERM2 | t3-server, t3-client, t3-app | Server-side terminals over RPC (T3 wire-compatible) + remote terminals in the app | done |
| UI3   | t3-app, t3-protocol, t3-server | Add-project flow: sidebar per-environment + empty state, palette entry, native folder picker (local) / path dialog with `filesystem.browse` completion (remote), new thread with no projects opens it; `~` expansion in `project.create` | done |
| UI4   | t3-app, t3-protocol | Project and thread management: right-click / hover menus to rename, archive/unarchive and remove projects (`project.update`/`project.delete`, destructive confirmation as T3) and rename/archive/unarchive/delete threads; re-adding an archived folder unarchives it; environment removal confirms; installed UI font off macOS (no `.SystemUIFont` warning); empty-state buttons and hints | done |
| UI5   | t3-app         | New-thread draft flow: project chooser palette (⇧⌘O / ⌘N, ⌘1…, ⌥⌘N no project; shift-click / ⇧⌘N = current project), draft page with machine / workspace (current checkout, new worktree, previous worktree) / base-branch / runtime-mode pickers; the thread is created on first send via `orchestration.launchThread` (worktree prepared by the server); "No project" via `projects.ensureScratch` | done |
| UI6   | t3-app, t3-server | Sidebar thread list as in T3: three layouts (merged / by machine / by project, projects matched across machines by repository identity, else title; saved setting), collapsed Working and Settled shelves pinned under the list, a green *Done* tag (latest run completed after `lastVisitedAt`) that clears on `thread.visit` when the thread is opened, finished threads sorted to the top; `thread.settle`/`unsettle` from the thread menu; server fills `repositoryIdentity` in project shells (capability on) | done |
| APP1  | t3-app, t3-server, t3-client, t3-protocol | The desktop app's server as a real environment, as T3 desktop does it: stable port 3774 and the shared `T3R_HOME`; loopback only until "Allow other devices to connect" is on (saved as `serverExposureMode` in `desktop-settings.json`, restarts the server on the same port); a `t3r-server` of the same home already on the port is used instead (else a free port, with a notice); the app keeps its own session between runs. Settings → Network access: addresses (LAN, Tailscale/VPN), pairing link with QR code, pending codes, paired devices with revoke. Server: `subscribeAuthAccess`, `POST /api/auth/{pairing-links,clients}/revoke`, `/clients/revoke-others`, revoked sockets close. Off macOS the terminal and code font is the first installed of a list of monospace families (macOS keeps Menlo). Fixed the `recovery` flake (the test read the wake run done before its delivery was settled) | done |
| UI7   | t3-app, t3-server | Draft page polish: composer fills the page (≤736px) instead of shrinking to its placeholder; projects on several machines are one chooser row matched by `repositoryIdentity` (the same `repositoryIdentity` / `repository_key` as UI6's sidebar), and the machine picker lists each machine with its own folder; base-branch picker with a search box and `vcs.listRefs` paging (100 per page, scroll to load more); the last workspace / base branch picked is remembered per repository and a project's `defaultThreadEnvMode` seeds the first choice; an unsent draft (text and choices) is kept when leaving for another thread and back | done |
| UI8   | t3-app, t3-server, t3-domain, t3-protocol | Sidebar menus and organizing, as in T3: pin/unpin threads (Pinned section above the list) and projects (pinned by-project groups first); snooze with T3's presets, *Custom…* and wake-by-clock / wake-early rules (Snoozed shelf with wake labels); mark unread, regenerate title, per-thread auto-settle opt-out; thread menu rebuilt as T3's (Copy submenu, Project settings, project actions in every list layout); inline title rename (double-click or menu; Enter saves, Esc cancels, blur saves); project settings dialog (name, default model, new-thread workspace, auto pull, scripts) via an extended `project.update`; Settings → Confirmations (T3's unpin/archive/delete toggles and defaults) and Settings → Archive (`getArchivedShellSnapshot`, per project and machine, unarchive/delete); Working shelf holds a thread 2 s after it stops and leaves out plan-mode threads awaiting the user; server `thread.auto-settle` / `thread.auto-settle.set` and a settlement sweep after `sidebarAutoSettleAfterDays` (default 7) idle days (no PR tracking yet, so no settle-on-merge) | done |
| UI9   | t3-app | File viewer: a Threads / Files switch in the sidebar; the Files list is the selected thread's worktree (else its project folder) on its own machine, folders listed lazily through `projects.listEntries` (git-ignored entries dimmed, folders first, kind icons, refresh, reveal-in-tree); files open as tabs beside the chat (per thread, since a thread's files are its worktree's: chat tab first, closable, middle-click and ⌘W close, ⌘⇧[ / ⌘⇧] cycle, context menu, same-name tabs show their folder); contents read through `projects.readFile` (re-read when a tab is activated or a turn ends); markdown renders with `TextView` with a Preview / Source toggle and relative links that open as tabs; other text in gpui-component's read-only code editor (syntect highlighting, line numbers, ⌘F find); binary files show a placeholder with their size (`filesystem.getMetadata`), files past the server's 1 MiB read limit show their start with a notice; diff file headers have an *Open file* button. Images are not drawn (the server has no way to send binary files yet) | done |
