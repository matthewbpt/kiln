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
| EFF1  | kiln-store, kiln-server | An effect whose lease runs out on its last attempt ends silently. `claim_next_effect` (`kiln-store/src/outbox.rs`) marks a `running` effect whose lease expired with `attempt_count >= MAX_ATTEMPTS` as `failed` ("lease expired") inside the claim transaction, but nothing calls `EffectHandler::exhausted` (`kiln-server/src/effects.rs`) for it; only a handler error on the last attempt does. For a turn start or checkpoint capture that means the run is never ended and no error checkpoint lands, so the thread can stay "working" forever. Fix: report the effects the claim path fails so the worker calls `exhausted` for each (once, also across restarts: `effects::recover` / `reconcile_outbox` retire running effects at startup, check they get the same treatment). Found by the review of `kiln/effect-worker-idle-poll` (not fixed there: out of scope). Tests: a handler that never finishes (or a worker that vanishes) on the last attempt → after lease expiry `exhausted` runs once and the run ends | todo |
| EFF2  | kiln-store, kiln-server | A handler that runs longer than its lease can run twice. Leases (`LEASE_SECONDS` = 120, `kiln-server/src/effects.rs`) are never renewed, so when a handler is still working after 120 s another worker re-claims the effect (expired lease → `pending`) and runs it again in parallel. Fix: renew the lease while the handler runs (a heartbeat that extends `lease_expires_at` for the claiming `lease_owner`), and make completion/failure only count for the current lease owner, so a stale worker's late result cannot overwrite the new attempt. Decide whether long effects (e.g. worktree preparation, provider session start) also need a per-effect lease length. Found by the review of `kiln/effect-worker-idle-poll`. Tests: a handler that takes longer than the lease is not run twice (paused tokio time + the test clock); a worker whose lease was taken over cannot complete the effect | todo |
| REW1 | kiln-domain, kiln-server | **Data loss:** rewind with file restore only checks that the thread has a worktree, not that no other thread shares it, so it can wipe another thread's work. Add T3's refusal rule. Spec: the rewind section of [`NT2`](specs/NT2-existing-worktree.md) | todo |
| NT1 | kiln-app, kiln-server | Name the branch/worktree when starting a thread in a new worktree. Spec: [`NT1`](specs/NT1-worktree-branch-name.md) | todo |
| NT2 | kiln-app, kiln-server | Start a new thread in an existing worktree (after REW1). Spec: [`NT2`](specs/NT2-existing-worktree.md) | todo |
| TTL1 | kiln-server, kiln-providers, kiln-app | Model-generated thread titles, model picked in settings. Spec: [`TTL1`](specs/TTL1-generated-thread-titles.md) | todo |
| OPEN1 | kiln-server, kiln-app | Open the worktree or checkout in VS Code or Zed. Spec: [`OPEN1`](specs/OPEN1-open-in-editor.md) | todo |
| IMG1 | kiln-app | View sent image attachments by clicking them. Spec: [`IMG1`](specs/IMG1-image-viewer.md) | todo |
| USE1 | kiln-server, kiln-client, kiln-app | Settings → Usage page (deferred from F7). Spec: [`USE1`](specs/USE1-usage-settings-page.md) | todo |

## Backlog

Updated 2026-12-10.

**Next, in this order** (found while dogfooding): REW1, EFF1, EFF2.

**Dogfooding gaps, nice to have** (MCP tools T3 has and Kiln lacks; checked 2026-12-03):

- Pull-request tools: `pull_request_create` / `read` / `review` / `respond` / `merge` / `update`, `write_pull_request_guides`, `ci_logs`, `ci_rerun`. Watches that wake the agent are under Later.
- Scheduled-task tools (F10 left them out): `schedule_task`, `list_scheduled_tasks`, `run_scheduled_task_now`, `delete_scheduled_task`; webhook triggers.
- More thread and orchestration tools: `t3_thread_configure`, `t3_thread_transfer`, `t3_thread_send_attachments`, `t3_queue`, `t3_pending_request`, `t3_environment_preferences_update`, `t3_workflow_stop`, `t3_attachment_*`, `t3_theme_read` / `t3_theme_set`.
- Visual tools: the browser `preview_*` tools and `device_*` (`html_preview` / `html_render`: HTML1).

**Deferred from finished tickets** (details in their rows in `DONE.md`):

- F4: Codex/ACP rewind and shared-worktree safety checks (`orchestration.md` §5.3a).
- F10: webhook triggers and the schedule MCP tools (`scheduled-tasks.md` §6).
- MAC1: T3's cached shell environment and background re-probes, Nushell, the Linux D-Bus fallback; no notarisation.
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
  - the pin icon is a star.
- Save drafts and the new-thread machine/workspace choice across restarts.
- Auth scope checks for `projects.mutate` scripts and logout.
- A signed, notarised macOS release; a CI job building the Linux packages (PKG1) on an old distribution.
