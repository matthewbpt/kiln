# Plan

Goal: Kiln, a native Rust take on T3 Code (server + GPUI client) that is wire-compatible with the T3 mobile app
and real T3 environments, with parity on thread management, remote machines/peer links,
self-orchestration (delegate tasks, worktree threads) and multi-provider agents (Claude, Codex,
Antigravity).

Specs: `docs/reference/{protocol,orchestration,providers,mcp-and-peers,gpui-libghostty}.md`.

## Tickets

Status: `todo` / `wip`. When a ticket is merged to main, move its row to [`DONE.md`](DONE.md)
(finished work; no need to read it to start a ticket).

| Id    | Crate          | Ticket                                                                                         | Status |
| ----- | -------------- | ---------------------------------------------------------------------------------------------- | ------ |
| CI1 | workspace, scripts | **Linux and macOS CI.** Run workspace tests and build downloadable desktop apps on both platforms. Spec: [`CI1`](specs/CI1-linux-macos-ci.md) | todo |
| FLK2 | kiln-client, kiln-server | Flaky tests, each failed once in a loaded full run on 2026-12-11 and passed alone: `thread_search::searches_messages_as_the_real_server_does`, `recovery::a_restart_does_not_read_delegations_that_were_already_delivered` | todo |
| USE2 | kiln-server | Codex usage totals can overcount: `usage/transcripts.rs` does not de-duplicate repeated or forked token snapshots as T3 does | todo |
| REL1 | scripts, assets, docs | A signed, notarised macOS release (`.dmg`). The final signing run needs the owner's Developer ID certificate and notary profile. Built and rehearsed on `matthewbpt/you-are-a-kiln-implementor-4`, **not merged** (owner's request); no real signing or notarisation yet. Spec: [`REL1`](specs/REL1-macos-signed-release.md) | wip |
| RUN1 | kiln-server, kiln-providers, kiln-app | Quitting Kiln can leave provider processes running. Seen on 2026-12-11 after a restart: a Claude CLI with parent PID 1 and `--permission-mode bypassPermissions` still alive, and a REL1 session that kept editing and committing in its worktree next to the resumed one. End provider process trees on shutdown, and clear survivors of an unclean exit before resuming a thread | todo |
| DFT1 | kiln-app | Moving a new-thread draft to another machine drops its attachments (`set_draft_machine`, `model/draft.rs`: text, branch name and mode move, attachments do not). Also: if re-reading worktrees fails for a restored draft, sending stays blocked and the error does not say that reopening the picker retries (`model/draft/worktrees.rs`) | todo |
| USE3 | kiln-client | Unverified: Settings → Usage may stay on "Scanning…" if a read never answers, as the requests have no timeout (`kiln-client/src/usage/mod.rs`) | todo |
| USE4 | kiln-providers, kiln-protocol, kiln-server, kiln-client, kiln-app | **Antigravity and Mistral Vibe usage.** Show history and account limits in Settings → Usage, and surface current usage on hover and click of the composer context number. Spec: [`USE4`](specs/USE4-antigravity-vibe-usage.md) | todo |
| IMG1 | kiln-app | View sent image attachments by clicking them. Spec: [`IMG1`](specs/IMG1-image-viewer.md) | todo |
| FLK3 | kiln-app | Intermittent hang: `cargo test --workspace --no-fail-fast` sat ~17 min in `tests/client_backend.rs` `a_remote_terminal_streams_a_servers_shell_into_the_vt_and_takes_input` (seen once on 2026-12-15, MSI3 branch; the same run also failed `kiln-server` `http_orchestration::snapshots_over_http_match_the_ts_schemas_and_the_socket` once with a timestamp mismatch, 3/3 green on rerun). Not reproduced: the test alone passes in ~1 s, and the whole `client_backend` binary passed 3/3 on the branch and 3/3 on a clean `main`, so the machine was probably under load from other sessions' builds. Repro to try: run the full workspace tests while another heavy build runs; the test awaits terminal output with no deadline (check `kiln-app/tests/client_backend.rs`), so give it one | todo |

## Backlog

Updated 2026-12-10.


**Dogfooding gaps, nice to have** (MCP tools T3 has and Kiln lacks; checked 2026-12-03):

- Pull-request tools: `pull_request_create` / `read` / `review` / `respond` / `merge` / `update`, `write_pull_request_guides`, `ci_logs`, `ci_rerun`. Watches that wake the agent are under Later.
- Scheduled-task tools (F10 left them out): `schedule_task`, `list_scheduled_tasks`, `run_scheduled_task_now`, `delete_scheduled_task`; webhook triggers.
- More thread and orchestration tools: `t3_thread_configure`, `t3_thread_transfer`, `t3_thread_send_attachments`, `t3_queue`, `t3_pending_request`, `t3_environment_preferences_update`, `t3_workflow_stop`, `t3_attachment_*`, `t3_theme_read` / `t3_theme_set`.
- Visual tools: the browser `preview_*` tools and `device_*` (`html_preview` / `html_render`: HTML1).

**Deferred from finished tickets** (details in their rows in `DONE.md`):

- F4: Codex/ACP rewind (`orchestration.md` §5.3a).
- F10: webhook triggers and the schedule MCP tools (`scheduled-tasks.md` §6).
- MAC1: T3's cached shell environment and background re-probes, Nushell, the Linux D-Bus fallback; no notarisation.
- USE1: fast/ultrafast pricing, provider-reported cost, separate Claude advisor iterations; `modelFilter`, `awaitRefresh`, `provisional`, `maxStaleMs` and `accessRequests` are not served; `model/usage_page.rs` wants splitting.
- ICON1: `gtk-update-icon-cache` / `update-desktop-database` are not run by the installer.

**Later:**

- Pull requests:
  - watches that wake the agent;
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
  - the pin icon is a star;
  - the Keyboard Shortcuts icon in the Settings nav does not render.
- Save drafts and the new-thread machine/workspace choice across restarts.
- Auth scope checks for `projects.mutate` scripts and logout.
