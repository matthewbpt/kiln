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
| UI11  | t3-app | The file tree moves from the sidebar into the right panel beside the changes: the panel (⌘D / the header button) has *Changes* \| *Files* tabs (T3's right panel has Diff / Files tabs), remembers the view last chosen for the session, and keeps its resize handle and close button (capped at 55% of the window so a narrow window never pushes it off screen). ⇧⌘E and a palette entry toggle the files; ⌘D toggles the changes; *Show in file tree* opens the panel on Files. The sidebar is the thread list only (Threads \| Files switch removed). Tree listing happens only while the tree is on screen and follows the selected thread's folder; opening files, active-row highlight and reveal, markdown rendering unchanged. Screenshot example gains `--size WxH` | done |
| GH1   | t3-protocol, t3-domain, t3-store, t3-server, t3-mcp, t3-client, t3-app | Pull request tracking, as T3 does it (spec: `docs/reference/pull-requests.md`): typed `pullRequests` / `linkedPullRequest` / `branchPullRequest` thread fields and `thread.pull-request.{link,unlink,watch,sync}` / `thread.pull-request-link.sync` commands with T3's rules (branch PR kept on the first manual link, stack tombstones, expected-state check on discovery); `thread.pull-request-link-updated` projected in domain, store and client without moving `updatedAt`; server `PullRequestSync` on T3's cadences (active 1 min, quiet 5 min, slow 15 min, final PRs never, failure back-off, per-host rate-limit pause, link reads at once), branch → PR discovery, `gh pr create` from a shell linked as `created`, behind a `SourceControl` seam (`GhCli` reads through `gh`, degrading when it is missing or signed out; `FakeSourceControl` for tests, no network); `pullRequests.invalidate / reportState / linkedThreads / preview`; MCP `link_pull_request(s)`, `unlink_pull_request(s)`, `list_thread_pull_requests`, `watch_pull_request`, `unwatch_pull_request` (definitions captured from a real server) and PR counts on thread list/read; settlement settles on merge (`sidebarAutoSettleOnMerge`) or close and honours `sidebarAutoSettleKeepPullRequests`, with per-project overrides; app: state-coloured badge in sidebar rows (number, `+N`, stack layers), header chip opening the PR, thread menu Pull requests ▸ Open / Unlink. Deferred (see `pull-requests.md` §8): wake reactor for watches, settling threads whose PR is only branch-discovered, `pullRequests.detail`/panel and the other `pull_request_*` tools, link-by-URL dialog, native stack discovery | done |
| UI12  | t3-app | Tasks stay out of the thread list, as in T3 (spec: `orchestration.md` §1.4a): threads with `lineage.relationshipToParent: "subagent"` (every `delegate_task` child and provider-native subagent), side chats and workflow steps are excluded from the sidebar in every list mode, the Working/Settled/pinned/snoozed groups, keyboard navigation and the palette; a task delegated from a linked environment is hidden only when this client has its parent (T3's `delegatedUnderParent`). Right panel gets a third tab, Changes | Files | Tasks (`PanelView::Tasks`, remembered like the others): Tasks lists the selected thread's delegated tasks and native subagents (title, provider/model, Working / Waiting / Done / Failed / Cancelled, machine, result line), rebuilt from the thread projection's `subagents` rows plus children found by lineage; click opens the child thread in the main view with a ← parent button in its header, nested children list the same way, the sidebar keeps the parent's row lit. Thread header gets a Tasks button with the working count, and the tab shows it too. Deferred: opening `remoteChild` tasks (read through the relay in T3), a Tasks keyboard shortcut and palette entry | done |
| UI13  | t3-app | Tab and ⇧Tab reach the shell, not window focus navigation: `gpui_base`'s `Root` binds `tab` / `shift-tab` to focus-next / focus-previous, and a matched binding runs before the terminal pane's `on_key_down`, so Tab moved focus out of the terminal and tab completion never worked. `NoAction` bindings for both keys in the `Terminal` key context (deeper than `Root`, so they win) let the pane send `\t` / `ESC [ Z` to the PTY; the composer, dialogs and settings keep their Tab navigation. UI tests: Tab, ⇧Tab, ctrl-r, ctrl-l, alt-b and Escape reach the PTY byte for byte with focus staying in the terminal, and a real bash completes a command name on Tab. Deferred (since done in UI14): on Linux the app's `ctrl-` shortcuts (ctrl-j / d / k / n / w …) still outrank the shell's chords while the terminal has focus | done |
| UI14  | t3-app | Linux: plain ctrl-<letter> reaches the shell while the terminal has focus. The app's shortcut modifier is Ctrl there, so ctrl-d / w / k / n / f / j / q won over the shell (no EOF, no word delete). The bindings are now one table (`ui/keymap.rs`) resolved per `Platform` (`Mac` / `Linux`), so the Linux table is testable on a Mac. For every lone `secondary-<letter>` chord, Linux adds `NoAction` on `ctrl-<letter>` in the `Terminal` context (the deeper context wins, as in UI13) and rebinds the action to `ctrl-shift-<letter>` there (GNOME Terminal / VS Code / Zed convention), both derived from the same table. macOS unchanged. Tests: table unit tests, and a UI test that binds the Linux table and sees ctrl-d/w/k/n/f/j/q arrive as `04 17 0b 0e 06 0a 11` with the app not acting, while ctrl-shift-d / -k / -j run the app action and send nothing. Where ctrl-shift-<letter> already meant something (ctrl-shift-n NewThreadInCurrentProject, ctrl-shift-j NewTerminal) the terminal override takes it and the displaced action moves to ctrl-alt-shift-<letter> inside the terminal. Shortcut labels unchanged: they appear in the palette and the empty-thread hint, where the terminal isn't focused, so the global `Ctrl+…` is right | done |
| F5    | t3-app | Desktop notifications for background threads, as T3 does them (`ThreadNotificationCoordinator`, `threadNotifications.ts`, `NotificationSettings.tsx`). Pure model `model/notifications.rs`: a port of T3's gate over the sidebar's thread shells (`ThreadActivity` gained the run id, request id, stop/wake flags, background holds and usage-limit flag): alerts for an approval or question (once per request id), a guest request, a failure or usage limit (once per run), and a completed run (once per completion time); never for a thread's first sighting (so launch, reconnect and a machine coming online are silent baselines), archived or snoozed threads (a completion that landed during a snooze stays silent after the wake), a run the user stopped, one a monitor or awaited background work still holds open, or unlisted threads (subagents, side chats, workflow steps, delegated tasks: their approval or question alerts under their listed parent instead, as T3's `pendingSubagentRequest`); a background-wake completion waits 5 s for a follow-up wake. `present` decides the delivery as T3 does: sound whenever the mode has one; a toast when the window is in front on another thread (*In-app notifications*); a system notification only when the window is not in front. Settings → Notifications: *Thread notifications* (Off / Notifications only / Sound only / Notifications with sound; `notificationMode`) and *In-app notifications* (`inAppNotificationsEnabled`), both off by default, kept in `ui-preferences.json`; with both off nothing is watched. `notify.rs` is the platform seam (`Delivery`; Linux freedesktop D-Bus through `notify-rust`, clicking opens the thread; macOS `osascript` + `afplay`, no click-through; `FakeDelivery` for tests). Titles: Thread completed / Approval needed / Input needed / Thread failed / Usage limit reached / Guest request; body: the thread title. A click focuses the window and opens the thread; opening a thread closes its toasts. Deferred: dock/taskbar badge and replacing/closing a thread's delivered notification and closing them on focus, macOS click-through (needs a signed bundle for `UNUserNotificationCenter`), pausing the wake grace while a machine is offline, toasts that expire, T3's bundled sound files (system sounds are used), tasks running on linked machines that have no local child thread | done |

## Backlog

Parity gaps found 2026-12-01 by comparing T3's `apps/web/src/components` with ours.

**Now** (each gets a ticket row above when started):

| Id   | Item |
| ---- | ---- |
| F1   | Composer attachments: paste and drag images and files into a message (`t3_attachment_*`, image parts) |
| F2   | Composer: `@` file mentions, `/` slash commands, queueing and steering while a run is going, editing a queued message |
| F3   | Git actions in the thread header: commit, push, create a pull request; the worktree base-branch picker |
| F4   | Checkpoints: a diff for each turn, and reverting to an earlier turn |
| F5   | Desktop notifications when a background thread finishes or needs approval or an answer |
| F6   | Issue tracking: link GitHub issues to threads, with a chip and a hover card (`link_issue` etc.) |

**Next:**

| Id   | Item |
| ---- | ---- |
| F7   | Usage and limits display |
| F8   | Tasks tab: open tasks running on linked machines (relay read); native subagents that have no child thread |
| F9   | Full-text thread search with highlighted matches |
| F10  | Scheduled tasks UI |
| F11  | File viewer: show images (needs binary `readFile`); open file paths from transcript tool output |

**Later:**

- Pull requests:
  - watches that wake the agent;
  - CI and review MCP tools (`ci_logs`, `ci_rerun`, reviews);
  - a dialog to link a pull request by URL;
  - auto-settling threads whose pull request was found only from the branch;
  - providers other than GitHub.
- Side chats and workflow steps: views for them (they are already hidden from the list).
- Port forwarding and a web preview pane.
- Hover cards for thread and pull-request chips; saved sidebar views; dragging to reorder.
- Custom keybindings from a config file.
- Layout fixes:
  - the header Tasks button is clipped when the right panel is open;
  - Settings may clip on Linux;
  - the pin icon is a star.
- Save drafts and the new-thread machine/workspace choice across restarts.
- Peer links: `peerLinks.answerRequest` and the `environment_link` card.
- Auth scope checks for `projects.mutate` scripts and logout.
