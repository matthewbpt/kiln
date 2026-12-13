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
| FLK1 | kiln-server | Flaky test: `a_worktree_task_on_a_linked_kiln_runs_in_a_new_worktree_from_origin_and_wakes_the_parent_once` (`tests/remote_worktree_tasks.rs`) times out in `support/peers.rs` about one run in four (6/25 on `b222836`, before REW1/NT1/NT2; 6/25 on `e881509`). Find out whether the test or the server loses the wake-up | todo |
| FLK2 | kiln-client, kiln-server | Flaky tests, each failed once in a loaded full run on 2026-12-11 and passed alone: `thread_search::searches_messages_as_the_real_server_does`, `recovery::a_restart_does_not_read_delegations_that_were_already_delivered` | todo |
| USE2 | kiln-server | Codex usage totals can overcount: `usage/transcripts.rs` does not de-duplicate repeated or forked token snapshots as T3 does | todo |
| REL1 | scripts, assets, docs | A signed, notarised macOS release (`.dmg`). The final signing run needs the owner's Developer ID certificate and notary profile. Built and rehearsed on `matthewbpt/you-are-a-kiln-implementor-4`, **not merged** (owner's request); no real signing or notarisation yet. Spec: [`REL1`](specs/REL1-macos-signed-release.md) | wip |
| RUN1 | kiln-server, kiln-providers, kiln-app | Quitting Kiln can leave provider processes running. Seen on 2026-12-11 after a restart: a Claude CLI with parent PID 1 and `--permission-mode bypassPermissions` still alive, and a REL1 session that kept editing and committing in its worktree next to the resumed one. End provider process trees on shutdown, and clear survivors of an unclean exit before resuming a thread | todo |
| DFT1 | kiln-app | Moving a new-thread draft to another machine drops its attachments (`set_draft_machine`, `model/draft.rs`: text, branch name and mode move, attachments do not). Also: if re-reading worktrees fails for a restored draft, sending stays blocked and the error does not say that reopening the picker retries (`model/draft/worktrees.rs`) | todo |
| USE3 | kiln-client | Unverified: Settings → Usage may stay on "Scanning…" if a read never answers, as the requests have no timeout (`kiln-client/src/usage/mod.rs`) | todo |
| TTL1 | kiln-server, kiln-providers, kiln-app | Model-generated thread titles, model picked in settings. Spec: [`TTL1`](specs/TTL1-generated-thread-titles.md) | todo |
| OPEN1 | kiln-server, kiln-app | Open the worktree or checkout in VS Code or Zed. Spec: [`OPEN1`](specs/OPEN1-open-in-editor.md) | todo |
| IMG1 | kiln-app | View sent image attachments by clicking them. Spec: [`IMG1`](specs/IMG1-image-viewer.md) | todo |
| VIB1 | kiln-providers, kiln-server | Mistral Vibe as a provider. Skeleton up in [\#4](https://github.com/matthewbpt/kiln/pull/4) (`crates/kiln-providers/src/vibe/`: a flavour of the generic ACP adapter, as Antigravity is, plus the registration). The spike against a live `vibe-acp` must settle the SPIKEs marked in the code: per-thread MCP injection (likely a generated per-session `VIBE_HOME` config; until it works `supports_mcp_tools` stays off and Vibe threads get no orchestration tools), the session-mode ids `policy.rs` assumes (ask / accept-edits / smart-approve / auto-approve) and whether `session/set_mode` applies them live, `session/load` vs `session/resume` for resume, whether the handshake reports `models.availableModels` (the default model list is a placeholder), sign-in without terminal-auth, and how a real T3 client renders the unknown `"vibe"` driver kind (compatibility oracle). Then replay fixtures through the `acp::replay` harness and a `docs/reference/providers.md` section. Tests: replay fixtures from a live vibe-acp; a probe lists its models; runtime modes map onto the session modes vibe-acp reports | wip |

## Backlog

Updated 2026-12-10.

**Next, in this order** (found while dogfooding): EFF1, EFF2.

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
- A CI job building the Linux packages (PKG1) on an old distribution.
