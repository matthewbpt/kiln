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
| FLK2 | kiln-client | Flaky test, failed once in a loaded full run on 2026-12-11 and passed alone: `thread_search::searches_messages_as_the_real_server_does`. Cause not found; FLK4 fixed the other test this row named (`recovery::a_restart_does_not_read_delegations_that_were_already_delivered`). Not reproduced: 96/96 parallel runs passed with the old 150 ms sleep removed. Found on 2026-12-17: that sleep waited for nothing on our server, as its run (stub provider `/usr/bin/false`) takes ~1.4 s to fail, so searches ran while the first run was `starting` and later messages were queued behind it; every state seen (unsettled, settled) gave the fixture's answers. The seed (`tests/support/search.rs`) now waits for each message's run to end, and the real-T3 capture stubs its providers the same way: unstubbed, T3's failed runs post an assistant message that changes the answers' `hits`, and the committed fixture was taken before those landed. Ranking ties fall back to `HashMap` order (`kiln-server` `thread_search.rs`, `best.into_values()`), a candidate if it recurs. Close if it stays green | todo |
| USE2 | kiln-server | Codex usage totals can overcount: `usage/transcripts.rs` does not de-duplicate repeated or forked token snapshots as T3 does | todo |
| REL1 | scripts, assets, docs | A signed, notarised macOS release (`.dmg`). The final signing run needs the owner's Developer ID certificate and notary profile. Built and rehearsed on `matthewbpt/you-are-a-kiln-implementor-4`, **not merged** (owner's request); no real signing or notarisation yet. Spec: [`REL1`](specs/REL1-macos-signed-release.md) | wip |
| DFT1 | kiln-app | Moving a new-thread draft to another machine drops its attachments (`set_draft_machine`, `model/draft.rs`: text, branch name and mode move, attachments do not). Also: if re-reading worktrees fails for a restored draft, sending stays blocked and the error does not say that reopening the picker retries (`model/draft/worktrees.rs`) | todo |
| USE3 | kiln-client | Unverified: Settings → Usage may stay on "Scanning…" if a read never answers, as the requests have no timeout (`kiln-client/src/usage/mod.rs`) | todo |
| IMG1 | kiln-app | View sent image attachments by clicking them. Spec: [`IMG1`](specs/IMG1-image-viewer.md) | todo |
| ORC7 | kiln-mcp, kiln-server, kiln-domain | MCP tool `t3_queue`: list, read, edit, cancel, reorder and promote_to_steer a thread's queued messages. The domain rejects `queued-run.reorder` and `queued-message.promote-to-steer` as unsupported: implement both. The desktop queue row's steer button already sends the latter, so it fails today (from the code, not reproduced). After ORC8 (per-call access seam). Spec: [`ORC7`](specs/ORC7-t3-queue.md) | todo |
| ORC8 | kiln-mcp | MCP tool `t3_pending_request`: list a thread's pending user questions (approvals are not listed), read one by `requestId`, respond with `answers` (cannot approve permission requests); `threadId` defaults to the caller's thread. The domain already decides `runtime-request.respond`, but must also normalise `{answers: [...]}` values as T3 does. Spec: [`ORC8`](specs/ORC8-t3-pending-request.md) | todo |
| ORC9 | kiln-mcp, kiln-server, kiln-protocol, kiln-providers | MCP tool `t3_thread_configure`: read a thread's provider, model and modes, or set its model and options with `modelSelection` (permission modes cannot be changed). Provider changes get a clear refusal until ORC12. Includes a fix for a bug found by reading the code, not reproduced: a model change does not reach an open session, as `session_for` (`kiln-server/src/effects.rs`) reuses it whatever its model; the app's model picker is affected too. Spec (phase 1): [`ORC9`](specs/ORC9-t3-thread-configure.md) | todo |
| ORC10 | kiln-mcp, kiln-server, kiln-domain, kiln-store, kiln-providers, kiln-app | MCP tool `t3_thread_transfer`, actions `fork` and `status`: `thread.fork` creates a thread with the source's setup and a `pending` context transfer; its first message copies the context (native fork for Claude and Codex, else the transcript ahead of the prompt). `merge_back` is refused until ORC11. After ORC8 and ORC12 (the transcript goes through its handoff builder and delivery). Settle Claude's CLI fork flags with the live test first. Spec: [`ORC10`](specs/ORC10-t3-thread-transfer.md) | todo |
| ORC11 | kiln-domain, kiln-server | `thread.merge_back` and `t3_thread_transfer` action `merge_back`: record a `pending` merge-back transfer on the parent of a fork, and give the parent's next message the fork's own turns ahead of its text (`fork_delta_context`). After ORC12 and ORC10. Spec: [`ORC11`](specs/ORC11-t3-thread-merge-back.md) | todo |
| ORC12 | kiln-domain, kiln-server, kiln-providers, kiln-app | Switch an existing thread to another provider, as T3 does: `provider.switch`, `thread.model-selection.set` and `message.dispatch` with another instance emit `thread.provider-switched`; the next run gets the earlier conversation as a `ContextHandoff` (`full_thread_summary`, or `delta_since_target_last_seen` when the thread returns to a provider). Refused during a turn or background work. Then drop the provider refusal in `t3_thread_configure`. Two phases: A, switching an idle thread; B, queued runs, rollback guards and the app. After ORC9; ORC10 and ORC11 reuse its handoff builder and delivery. Spec: [`ORC12`](specs/ORC12-t3-provider-switch.md) | todo |
| ORC13 | kiln-app | "Merge back" button on a forked thread: dispatches `thread.merge_back` to the parent for the fork's latest `waiting` or `completed` run, unless a later run is active, then opens the parent. After ORC11. Rules: "Out of Scope" in [`ORC11`](specs/ORC11-t3-thread-merge-back.md) | todo |
| FLK3 | kiln-app | Intermittent hang: `cargo test --workspace --no-fail-fast` sat ~17 min in `tests/client_backend.rs` `a_remote_terminal_streams_a_servers_shell_into_the_vt_and_takes_input` (seen once on 2026-12-15, MSI3 branch). Cause not found. The output wait has had a 20 s deadline since `d59fd7e` (2026-11-30), so the hang was elsewhere: in a step that had none (launching the app, starting the remote server, the first update, stopping either server; each has a 30 s deadline naming it now, so a recurrence fails saying which; the pane's sends go to an unbounded channel and cannot block), or in a synchronous call on the test's current-thread runtime, which no tokio timeout can interrupt. Not reproduced on 2026-12-17: 72/72 parallel runs (up to 14 s each) and a full workspace run beside a release build of `kiln-app` passed. The same run's `http_orchestration` timestamp failure is fixed (FLK4) | todo |
| QTE1 | kiln-app, kiln-terminal, kiln-server | Add selected terminal output to the composer and deliver the excerpt to the provider. Spec: [`QTE1`](specs/QTE1-terminal-quotes.md) | todo |
| QTE2 | kiln-app, kiln-server | Cite selected assistant output with an optional comment and a link back to its source. Builds on QTE1. Spec: [`QTE2`](specs/QTE2-assistant-citations.md) | todo |
| QTE3 | kiln-app | Add a file or folder from the Files tree to the current composer. Spec: [`QTE3`](specs/QTE3-file-tree-mentions.md) | todo |
| QTE4 | kiln-app, kiln-server | Add a diff line range and review comment to the current composer. Builds on QTE1. Spec: [`QTE4`](specs/QTE4-diff-review-context.md) | todo |
| SUB4 | kiln-providers, kiln-domain, kiln-server | Antigravity's own subagents (`invoke_subagent`, `start_subagent`, `swarm add`) as read-only child threads, filled from agy's local session files; adds the generic ACP flavour hook for subagents. Needs a real agy recording first. Spec: [`SUB4`](specs/SUB4-antigravity-native-subagent-threads.md) | todo |

## Backlog

Updated 2026-12-10.


**Native subagents, not planned:** Mistral Vibe (T3 has no subagent support for it; revisit if Vibe gains a subagent tool) and `orchestration.getNativeChildWork` with T3's "Subagent work" dialog on Antigravity children (SUB4 out of scope).

**Dogfooding gaps, nice to have** (MCP tools T3 has and Kiln lacks; checked 2026-12-03):

- Pull-request tools: `pull_request_create` / `read` / `review` / `respond` / `merge` / `update`, `write_pull_request_guides`, `ci_logs`, `ci_rerun`.
- Scheduled-task tools (F10 left them out): `schedule_task`, `list_scheduled_tasks`, `run_scheduled_task_now`, `delete_scheduled_task`; webhook triggers.
- More thread and orchestration tools (ORC7–ORC12 cover `t3_queue`, `t3_pending_request`, `t3_thread_configure`, `t3_thread_transfer`): `t3_thread_send_attachments`, `t3_environment_preferences_update`, `t3_workflow_stop`, `t3_attachment_*`, `t3_theme_read` / `t3_theme_set`.
- Visual tools: the browser `preview_*` tools and `device_*` (`html_preview` / `html_render`: HTML1).

**Deferred from finished tickets** (details in their rows in `DONE.md`):

- F4: Codex/ACP rewind (`orchestration.md` §5.3a).
- F10: webhook triggers and the schedule MCP tools (`scheduled-tasks.md` §6).
- MAC1: T3's cached shell environment and background re-probes, Nushell, the Linux D-Bus fallback; no notarisation.
- USE1: fast/ultrafast pricing, provider-reported cost, separate Claude advisor iterations; `modelFilter`, `awaitRefresh`, `provisional`, `maxStaleMs` and `accessRequests` are not served; `model/usage_page.rs` wants splitting.
- ICON1: `gtk-update-icon-cache` / `update-desktop-database` are not run by the installer.

**Later:**

- Pull requests:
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
