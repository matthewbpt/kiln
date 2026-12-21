# SUB1: Claude's own subagents as read-only child threads

Status: ready for an agent. Crates: `kiln-protocol`, `kiln-providers`, `kiln-domain`, `kiln-server`,
`kiln-client`, `kiln-app`.
Background: `docs/reference/orchestration.md` §1.4a (where delegated children show; corrected by
this ticket), `docs/reference/providers.md` (Claude stream, §7.3 replay), DONE rows UI12, F8, BG1.

Citations: `CA` = `apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts`, `SP` =
`packages/provider-core/src/server/subagentProjection.ts`, `C` = `packages/contracts/src/orchestrationV2.ts`,
`IA` = `packages/provider-core/src/server/IdAllocator.ts`, `ING` =
`apps/server/src/orchestration-v2/ProviderEventIngestor.ts`, `ORC` =
`apps/server/src/orchestration-v2/Orchestrator.ts`, `FX` = `apps/server/src/orchestration-v2/testkit/fixtures`.
Read at t3code `1068d8a6` (2026-11-28).

## Problem Statement

When Claude starts a subagent itself, using its built-in `Agent` tool instead of our `delegate_task`, I
can't see what the subagent is doing. In Kiln today:

- The `Agent` call is a plain `dynamic_tool` item in the parent's transcript, and every tool call the
  subagent makes is projected into the **parent** thread as more `dynamic_tool` items (nested by
  `parentItemId`). A few busy subagents bury the parent's own work.
- No `subagents` row is written, so the Tasks tab (UI12) doesn't list them, the turn has no subagent
  card, and the F8 "detail pane" for native subagents only ever appears when Kiln is a client of a
  real T3 server.
- The subagent's prompt and its own replies are not visible anywhere.

Real T3 (orchestrator v2, since 2026-10-02) turns each one into a **child thread**: a `subagent` row
and timeline card on the parent, and a read-only thread holding the subagent's prompt, its tool calls
and its replies, which opens from the card or the lineage list. Our F8 notes said T3 doesn't make
these clickable; that was wrong.

There is a second gap on the client side: Kiln shows a composer on a provider-native child thread
from a real T3 server, and T3 refuses any message sent to one.

## Solution

Port T3's behaviour. When Claude starts a subagent (`system/task_started`), Kiln:

1. adds a `subagent` row and a `subagent` timeline card to the parent, with title, model, status,
   progress line and result;
2. creates a hidden child thread (`lineage.relationshipToParent: "subagent"`,
   `creationSource: "provider"`) and mirrors the subagent's conversation into it: its prompt as the
   user message, its thinking, tool calls and replies, and its final result;
3. keeps the subagent's own tool calls **out** of the parent thread;
4. ends the child when the subagent ends (completed, failed, cancelled, interrupted), including when
   the parent's run is stopped or the server restarts.

The app opens such a child from the Tasks tab and the timeline card, as it opens `delegate_task`
children today. Instead of a composer it shows T3's subagent bar: model, status, "Runs on its own",
and "Open parent". The server refuses messages to it with T3's error. The same bar and refusal apply
when Kiln is connected to a real T3 server.

## User Stories

1. As a user, I want each subagent Claude starts listed in the parent's Tasks tab, so that I can see what's running.
2. As a user, I want a subagent card in the parent's transcript where Claude started it, with its title, status and elapsed time, so that I can follow the turn.
3. As a user, I want the card to show the subagent's latest progress while it runs and its result when it's done, so that I don't have to open it for the gist.
4. As a user, I want to open a subagent from the card or the Tasks tab and read its prompt, thinking, tool calls and replies, so that I can see how it reached its answer.
5. As a user, I want the subagent's tool calls kept out of the parent's transcript, so that the parent stays readable.
6. As a user, I want a subagent opened while it runs to update live, so that I can watch it.
7. As a user, I want subagents that Claude ran in the background to appear and finish the same way, so that background work isn't invisible.
8. As a user, I want a subagent that a subagent started to show under its own parent subagent in the Tasks tab, so that I can see the tree.
9. As a user, I want the subagent's model shown on its row, card and bar, so that I know what ran it.
10. As a user, I want no composer on a subagent Claude runs, and a bar saying it runs on its own with a way back to the parent, so that I don't try to message something that can't answer.
11. As a user connected to a real T3 server, I want its Claude subagents to show the same bar and no composer, so that Kiln behaves like T3's own client.
12. As an agent or API client, I want a message sent to such a thread refused with a clear reason, so that I message the parent instead.
13. As a user, I want subagents still running when I stop the parent's turn to end as interrupted, so that nothing shows as Working forever.
14. As a user, I want subagents left open by a server restart to end as cancelled, so that the Tasks tab is truthful after a restart.
15. As a user, I want subagent threads kept out of the sidebar, palette and notifications as other subagent threads are (UI12, F5), so that my list holds only my threads.
16. As a T3 mobile user connected to Kiln, I want these threads to look and behave as they do against a real T3 server, so that I can open them on my phone.
17. As a screen-reader user, I want the card, the Tasks rows and the bar's controls named and actionable, so that I can open subagents and go back to the parent.

## Implementation Decisions

**Trigger and frames (Claude CLI stream; frames are the same as T3's SDK recordings, `providers.md` §7.3)**

- `assistant` frames with a `tool_use` named `Agent`: remember a pending launch keyed by the tool_use
  id: `{model?, ownerToolUseId?}`. `model` is the tool input's `model` (`"inherit"` means the parent's
  model for a top-level launch and nothing for a nested one). `ownerToolUseId` is the
  `parent_tool_use_id` of the frame that carries it. This creates nothing (`CA:5895-5925`, `12748`).
  T3 never matches the name `Task`.
- `system/task_started` creates the subagent. Every `task_type` counts except `local_bash` (background
  shells stay as BG1 has them) (`CA:4288-4292`, `4342-4344`, `12451-12589`). Fields read: `task_id`,
  `tool_use_id`, `prompt`, `description` (title), `task_type`, `is_backgrounded`, `spawn_depth`.
  `is_backgrounded` only affects wakes and the background roster, which already exist (BG1, DOG1).
- Frames with a non-null `parent_tool_use_id` belong to the subagent launched by that tool_use id.
  Frames that arrive before its `task_started` are buffered, at most 64 owners × 256 frames, and
  replayed once it registers (`CA:12410-12437`, `13218-13259`).
- `stream_event` frames of subagents are still dropped: only snapshots reach the child (`CA:11881`).
  Kiln already does this.
- Ending a subagent:
  - **Foreground:** the launching `tool_result` settles it, `is_error` → `failed`, else `completed`
    (`CA:12791-12820`).
  - **Background:** the launch's async acknowledgement (`status: "async_launched"` / "Async agent
    launched successfully.") does **not** settle it (`CA:4601-4627`). Only `task_notification` does,
    with `status` mapped `completed` → `completed`, `stopped` → `cancelled`, anything else → `failed`
    (`CA:6928-6929`, `12644-12737`).
- `task_progress`: while running, `progress` = trimmed `description`. Ignored for background tasks
  (`CA:12618-12642`). `task_updated` is not handled.
- CLI exit with subagents open: the buffered `task_notification` outcome if there is one, else
  `cancelled` if the turn was interrupted, else `failed` (`CA:10703-10743`).

**Ids (must match T3 exactly: the mobile app and peers quote them)**

Native task id `<taskId>` = `task_id`. Driver `claudeAgent`. `kiln_protocol::ids` already has the
`node_from_provider_item`, `turn_item_from_provider_item` and `message_from_provider_item` derivations.

| What | Native item id | Derivation |
|---|---|---|
| Subagent node (also the `subagents` row id) | `task:<taskId>` | `node_from_provider_item` |
| Parent's `subagent` turn item | `task:<taskId>:subagent` | `turn_item_from_provider_item` |
| Child root node | `task:<taskId>:thread-root` | `node_from_provider_item` |
| Child prompt message and item | `task:<taskId>:prompt` | message and turn item from provider item |
| Child result message and item | `task:<taskId>:result` | as above |
| Child assistant text | the frame's `uuid` | as above |
| Child thinking | `<uuid>:thinking:<index>` | as above |
| Child tool call (node and item) | the tool_use id | as above |

- **Child thread id:** add `ids::subagent_thread(driver, native_thread_id)` with
  `native_thread_id = "<parent provider thread id>:<taskId>"`. Compute
  `legacy = thread_from_provider_thread(driver, None, native_thread_id)` (exists today), then return
  `thread:subagent:<first 16 hex chars of sha256(legacy)>` (`IA:204-233`; T3 #34877, 2026-11-12).
  The parent provider thread id is the stored `ProviderThreadId`, often the `pending:<runId>` form.
  Pin it with a test vector computed from T3's `IA` (run its function, or compute by hand and
  cross-check against a capture). We have no pre-#34877 data, so the legacy-id fallback is not needed.
- **Child item ordinals:** the prompt is 100, then each further child item takes the next number
  (`CA:8920`, `9081`).

**The child thread (`makeSubagentChildThread`, `SP:53-105`)**

- A copy of the parent thread minus `delegatedFrom`, so project, worktree path, branch, runtime and
  interaction mode are inherited. Set on it:
  - `id`, `createdBy: "agent"`, `creationSource: "provider"`, `createdAt` = `updatedAt` = now;
  - `lineage: {parentThreadId: <parent>, relationshipToParent: "subagent", rootThreadId: <parent's rootThreadId>}`;
  - `forkedFrom: {type: "node", nodeId: <subagent node>}`;
  - `title`, `titleRegeneration: null`, `titleRenamed: false`;
  - `providerInstanceId` and `modelSelection` (below), `activeProviderThreadId: null`;
  - `linkedPullRequest: null`, `pullRequests: []`, no `historyOrigin`;
  - `archivedAt`, `settledOverride`, `settledAt`, `snoozedUntil`, `snoozedAt`, `pinnedAt`,
    `pinOrderKey`, `autoSettleDisabledAt`, `guestShare`, `lastVisitedAt` and `deletedAt` all null.
- **Title** (`subagentThreadTitle`, `SP:33-51`): `description`, else `prompt`, trimmed. If both are
  empty, `"<parent title> subagent <n>"`, where n is the number of subagents this session has seen.
  Anything over 72 characters becomes its first 69 characters plus `...`, without splitting a
  character.
- **Model:** first of the Agent input `model`, the owner subagent's model (nested), and
  `message.model` on the subagent's `assistant` frames (`CA:12384-12407`). T3's last fallback reads
  the CLI transcript (`getSubagentMessages`), an SDK helper; leave it out. `modelSelection` =
  `{instanceId: parent's instance, model}`; add effort only when the model catalog offers it.
- **Nested:** a subagent whose launch came from another subagent (`ownerToolUseId` set) has that
  owner's node as its row's `parentNodeId`. Its child thread's `lineage.parentThreadId` is still the
  **root** app thread, and its row lives on the root thread (`CA:12495-12509`, `8977-8978`).
  `spawn_depth > 1` never wakes the root thread (`CA:11593-11603`).

**Child thread content: no runs**

The child has **no runs, attempts, provider threads or provider turns**. T3's fixture asserts all four
are empty (`FX/subagent/claude_output.ts:86-97`). It has:

- one `root_turn` node with `runId: null`, `parentNodeId: null`, `countsForRun: false`, null
  provider thread and turn, `nativeItemRef` = the task's ref, and status following the subagent
  (`CA:9044-9061`);
- items with `runId: null`, `nodeId` = the child root, null `providerThreadId` and
  `providerTurnId`, and `parentItemId: null`:
  - the prompt: a `user_message` plus its conversation message (`makeSubagentConversationArtifacts`,
    `SP:107-181`): `createdBy: "agent"`, `creationSource: "provider"`, `senderThreadId` = the parent,
    `inputIntent: "turn_start"`, no attachments, `status: "completed"`. The subagent's own echo of
    its prompt (a `user` text frame) is ignored;
  - each `assistant` text block: an `assistant_message`, `streaming: false`, completed
    (`CA:12923-12951`);
  - each thinking block: a `reasoning` item titled "Thinking", completed (`CA:12904-12920`);
  - each tool call: the item Kiln's existing tool classification gives (`dynamic_tool`,
    `command_execution`, …), plus a `tool_call` node under the child root, settled by its
    `tool_result`. Tool calls still open when the subagent ends are ended with it
    (`CA:9289-9349`, `8951-8963`);
  - the result: on a terminal status with a non-empty result, an `assistant_message` at
    `task:<taskId>:result`. It is skipped when it equals the last assistant text after
    normalisation (`CA:9127-9151`). The text is the `task_notification` `summary`, or the foreground
    `tool_result` text with the `<tools-used-before-summary>` block, the `[Subagent hand-back]` header,
    the `<usage>` block and the `agentId:` trailer removed (`CA:4556-4572`). The id is stable, so a
    fuller result later replaces a summary.
- The progress line is **not** repeated in the child (fixture assertion).

**Parent side**

- The `subagents` row (`C:1038-1080`; values at `CA:8855-8895`):
  - `id` = the subagent node, `threadId` = the parent, `runId` = the current run;
  - `parentNodeId` = the owner's node if nested, else the run's root node;
  - `origin: "provider_native"`, `createdBy: "agent"`, `driver: "claudeAgent"`;
  - `providerInstanceId`, `providerThreadId: null`, `childThreadId`;
  - `nativeTaskRef: {driver, nativeId: <taskId>, strength: "strong"}`;
  - `prompt` (`""` until known), `title` = description, `model`, `modelSelection`;
  - `status`, `progress?`, `result`, `startedAt`, `completedAt`, `updatedAt`.
- Events in T3's order (`CA:9007-9120`):
  1. the subagent node's `node.updated` (`kind: "subagent"`, `countsForRun: false`, the launching
     turn's provider thread and turn ids), only when its lifecycle changes;
  2. `subagent.updated`;
  3. the child root's `node.updated`;
  4. the child's items;
  5. the parent's `subagent` turn item (`C:2125-2140`): `subagentId`, `origin`, `driver`,
     `providerInstanceId`, `childThreadId`, `prompt`, `progress?`, `result`, `title`, `status`, and
     the launching turn's `providerTurnId`.
- No `dynamic_tool` item for the `Agent` call, and none for the subagent's own tools, in the parent
  (`FX/subagent/claude_output.ts:37-42`). Today's `parent`-nested items in `turn.rs` go away.
- Claude capabilities (`CA:718-725`): set `emits_subagent_lifecycle: true`; the rest stay as they
  are. `exposesSubagentThreadIds` stays `false`; nothing reads it.

**Adapter → domain seam (the seam to add)**

- `ProviderEvent` gains T3's `app_thread.created {appThread, createOnly?}`, `subagent.updated`,
  `node.updated` and a turn item / message addressed to **another thread with no run**. The domain
  `ProviderInput` gains the matching inputs. Pick the shape; keep it small.
- Ingest as T3's `ING:472-499`, with no command:
  - an unknown child id → `thread.created`;
  - a known one with `createOnly`, or with the same title and model selection → nothing;
  - otherwise → `thread.metadata-updated`.
- The child's items are applied under the child thread's own projection. The parent's lock is taken
  first, as `delegate_task` children do (`orchestration.md` §2.6).
- Kiln's `TurnItem.run_id` is already `Option`. Check the projection, transcript paging and the
  client reducer accept runless items and nodes. Kiln's runs so far all have a `root_turn`.

**Stopping and restarts**

- When the parent's run is stopped or interrupted, or the thread is stopped, every open native
  subagent of that run and its nested ones end `interrupted`, with their child root node and open
  child tool calls (`ORC:13248-13310`, `SP:479-647`).
- On server start, open native subagents and runless child roots end `cancelled`
  (`ProviderRuntimeRecoveryService.ts:905-930`).
- Rollback: T3 leaves child threads alone, and its UI hides subagents of rolled-back runs
  (`threadSubagents.ts:36-41`). Do the same: no server change.

**Read-only (`isProviderNativeSubagentThread`: `relationshipToParent == "subagent" && creationSource == "provider"`, `C:617-622`)**

- **Server:** refuse `message.dispatch` (and a metadata update that would continue the thread) with T3's
  error, word for word: "This subagent is run by its provider and cannot take messages. Message the
  parent thread instead." (`ORC:308-315`, `7362-7381`). Also refuse `thread.pull-request.watch` the
  same way (`ORC:4585-4594`), and through the MCP `t3_thread_send`.
- **App** (for our server and real T3 servers alike): no composer on such a thread. Show T3's
  `ProviderSubagentBar` instead (`apps/web/src/components/chat/ProviderSubagentBar.tsx`):
  - the provider icon, model label, and effort label when there is one;
  - "Runs on its own";
  - an "Open parent" button;
  - the status: one of Starting, Working {elapsed}, Waiting, Completed in {elapsed}, Interrupted,
    Failed, Cancelled or Idle (`threadExecution.ts:404-447`);
  - the screen-reader line "{model} subagent: {status}".

  Status comes from the child's last runless `root_turn` (`threadExecution.ts:302-315`). Reuse the F8
  read-only bar's layout (`ui/linked.rs`).
- Opening: the Tasks tab rows and the parent's `subagent` card open the child in the main view, with
  the existing ← parent header (UI12). T3 opens in the right panel by default; we keep the main view.
  F8's detail pane stays for rows with no `childThreadId` (older or other providers).
- The child thread's sidebar and notification behaviour are already right: it is `subagent` lineage
  (UI12, F5).

**Accessible names**

| Control | Role | Name |
|---|---|---|
| Parent's `subagent` card | Button | `Open <title>` (T3's; `Subagent` when untitled) |
| Bar's parent button | Button | `Open parent` |
| Bar status | Text | `<model> subagent: <status>` |

Each button exposes Click, routed through the same behaviour as pointer and keyboard. The Tasks tab
rows keep their UI12 names.

**Docs**

- `orchestration.md` §1.4a: the F8 note was corrected when this ticket was written. On landing,
  describe Kiln's implementation there. Add the new provider events to `providers.md`. Record the
  ticket in `DONE.md`.

## Testing Decisions

Good tests feed the adapter real Claude frames and check what the projection and the user end up
with. They do not check adapter internals.

- **Main seam: replay of T3's recorded transcripts** through the existing Claude replay
  (`kiln-providers` `claude/replay.rs`; the background-wake fixtures are prior art). Copy these from
  `FX/<name>/claude_transcript.ndjson` and port each `output.ts` / `claude_output.ts` assertion:
  - `subagent`: two foreground Agents, the main case. Parent node kinds `root_turn`, `subagent`;
    parent items `user_message`, `subagent`, `assistant_message` and **no** `dynamic_tool`; two
    completed rows with prompt, progress, result, `provider_native`, `childThreadId`; per child: no
    runs, lineage, root and tool-call nodes, `user_message` / `dynamic_tool` / `assistant_message`,
    result present, progress not repeated.
  - `claude_background_subagent_lifecycle`, `claude_background_subagent_after_root`: settles on
    `task_notification` only.
  - `claude_nested_subagent_model`, `claude_nested_background_subagent_wake`: owner, model
    inheritance, no root wake.
- **Server seam** (`kiln-server` tests with the replayed provider, as DOG1's): the child thread
  reaches the shell stream as hidden subagent lineage and its items reach
  `subscribeThread`; a message to it is refused with T3's text; stopping the parent run ends its
  subagents `interrupted`; a restart ends open ones `cancelled`.
- **Ids:** a test vector for `subagent_thread` next to the existing
  `a_native_subagent_thread_maps_to_an_app_thread` in `kiln-protocol/tests/ids.rs`.
- **Wire check against a real T3 server** (`CLAUDE.md` oracle; opt-in, ignored by default): run
  the same one-subagent prompt on an isolated `t3 serve` and on ours (Haiku). Diff the parent's
  `subagents` row, the `subagent` item, and the child thread's shell and items, ignoring ids that
  embed run ids and timestamps. Also check that T3's client-facing error text for a send matches.
- **App:** headless UI tests for the card opening the child, no composer, and the bar's
  status / "Open parent", including for a provider-native child pushed as if from a real T3 server.
  Also the accessibility check required by `CLAUDE.md` (headless `agent-desktop`, isolated
  `KILN_HOME`, port ≠ 3773).
- One opt-in live test (Haiku, as DOG1's) that a real CLI run makes a child thread, to confirm that
  the CLI stream carries the same `task_*` frames as the SDK recordings.

## Out of Scope

- Claude **workflows** (`task_type: "local_workflow"`, one child thread per member,
  `projectClaudeWorkflowMembers`, `CA:8267-8627`). They are separable; the coordinator alone still
  gets its own row and child.
- The **Stop subagent** button and `interruptTurn {subagentId}` → `stopTask` (`CA:15930-15990`).
- Resuming a finished subagent with `SendMessage` (a reopen with a new prompt and result item,
  `CA:8783-8800`) and rebuilding it from CLI storage after a restart (`recoverResumedClaudeSubagent`;
  fixture `claude_subagent_resume_after_restart`).
- `context: fork` skills, which have no `tool_use_id` (`CA:4346-4357`).
- Opening the child in a right-panel tab (T3's default) and T3's "{live}/{total}" turn pill.
- Thread model and branch resync for children (`ING:350-390`, `843-861`).
- Codex and ACP native subagents: same seam, separate tickets.
- `orchestration.getNativeChildWork`: Antigravity only (`NativeChildWorkQuery.ts:55-62`).
