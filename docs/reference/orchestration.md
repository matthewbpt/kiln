# T3 Code orchestration (v2): reference for the Rust reimplementation

This is what Kiln has to reproduce to be wire-compatible with the T3 mobile app and to read
or replace T3 Code's state: the orchestration domain model, its commands and events, the SQLite
event log and projections, the shell and thread streams, worktrees and checkpoints.

**Source.** Read-only clone at `~/projects/reference/t3code`, commit
`1068d8a6c6902353630c825fb45878b9c0ac43f1` (2026-11-28). Every `path:line` below is relative to
that clone. The live SQLite schema was checked against a scratch copy of
`~/.t3/userdata/statev2.sqlite` (migration head 119, `WorkflowRunSubject`).

**How sure this is.** Anything marked **UNVERIFIED** comes from reading around the code rather
than tracing it end to end. The upstream `Orchestrator.ts` alone is 17,860 lines. This document
covers its structure and the rules that change behaviour; it does not cover every edge case.

---

## 0. The architecture in one page

```
client (web / mobile / desktop)
   │  WS RPC "orchestration.dispatchCommand" (OrchestrationV2Command)
   ▼
OrchestratorV2.dispatch ── per-thread lock ──► receipt check (idempotency)
   │                                             │ existing → replay stored events
   ▼                                             ▼
dispatchOnce(command) → plan { events[], effects[], cancelUnsettledEffects? }
   │
   ▼  ONE SQLite transaction (EventSink.commitCommand)
   ├─ INSERT receipt (reserve)        orchestration_command_receipts
   ├─ INSERT events                   orchestration_events (application_event_version = 2)
   ├─ apply events → projections      orchestration_v2_projection_* (upsert full entity rows)
   ├─ enqueue effects                 orchestration_v2_effect_outbox
   └─ UPSERT receipt(result_sequence)
   │  after commit (serialized "publish lane")
   ▼
PubSub of stored events ─► subscribeThread / subscribeShell streams
EffectWorker  ◄── claims outbox rows (per-thread FIFO) ─► provider adapters, git, cleanup
provider events ─► ProviderEventIngestor ─► EventSink.write (events + projections, no receipt)
```

Things to carry over into the Rust design:

- **Every event carries the whole entity.** `run.updated` holds the full `Run`, `turn-item.updated`
  the full `TurnItem`, and so on. A projection is an upsert by id, never a field patch
  (`apps/server/src/orchestration-v2/ProjectionStore.ts:1114`, SQL upsert at `:2662`). That keeps
  projection code simple and makes events last-writer-wins snapshots.
- **IDs are derived deterministically wherever a retry could repeat them.** A run's id is
  `run:thread:<threadId>:ordinal:<n>`, its root node `node:run:<runId>:root`, a user message's turn
  item `turn-item:message:<messageId>`, and so on (`packages/provider-core/src/server/IdAllocator.ts:286`).
  Event ids and most other ids are `<prefix>:...:<uuidv4>`. Parts are joined with `:` after
  `encodeURIComponent` (`IdAllocator.ts:199-202`).
- **Side effects go through a transactional outbox.** A command never calls a provider directly.
  It enqueues a typed effect row in the same transaction, and a worker runs it.
- **Clients resume streams by global sequence.** The sequence is the `orchestration_events.sequence`
  AUTOINCREMENT, shared by threads and projects. A cursor the server can't replay cheaply gets a
  fresh snapshot instead.

---

## 1. Domain model

All schemas are in `packages/contracts/src/orchestrationV2.ts` unless another file is named. The
wire format is JSON. `DateTimeUtc` fields go over the wire as ISO-8601 strings; the `*Json`
variants of each schema (from `orchestrationV2.ts:2651`) do the conversion. Nested timestamps in
workflow agents are epoch milliseconds (`:960`).

Fields with `Schema.withDecodingDefault` (`settledOverride`, `settledAt`, `lastVisitedAt`,
`pendingBackgroundTasks`, `contextUsage`, `extensionStatuses`, `runtimePolicy`, …) are absent
from some stored payloads, not just null or empty: the server encodes whatever object it built.
`kiln-protocol` keeps absent and null apart (`Option<Option<T>>`, `Option<Vec<T>>`) so a
decode and re-encode is lossless.

### 1.1 Common enums

| Name | Values | Ref |
|---|---|---|
| `Actor` (`createdBy`) | `user`, `agent`, `system` | `orchestrationV2.ts:100` |
| `CreationSource` | `web`, `mobile`, `mcp`, `provider`, `server` | `:103` |
| `ThreadHistoryOrigin` | `native`, `v1_import` | `:112` |
| `RuntimeMode` | `approval-required`, `auto-accept-edits`, `auto`, `full-access` (default `full-access`; ranked in that order) | `packages/contracts/src/providerPolicy.ts:25-43` |
| `ProviderInteractionMode` | `default`, `plan` (default `default`) | `providerPolicy.ts:45-47` |
| `ProviderRequestKind` | `command`, `file-read`, `file-change`, `mcp-elicitation`, `permission` | `providerPolicy.ts:49` |
| `ProviderApprovalDecision` | `accept`, `acceptForSession`, `acceptAlways`, `decline`, `cancel` | `providerPolicy.ts:58` |
| `ThreadEnvMode` (project default) | `local`, `worktree` | `packages/contracts/src/environment.ts:56` |
| `ProviderRef` | `{driver, nativeId: string\|null, strength: strong\|weak\|none, fingerprint?, ordinal?}` | `:180` |

### 1.2 Environment

An environment is one server install, identified by `~/.t3/userdata/environment-id`. The
orchestration schemas don't model it; they only name *other* environments through
`EnvironmentId` in the linked-environment fields (`delegatedFrom`, `linkedSender`, `remoteChild`,
`workflowRun.environmentId`). Links to peers live in the `peer_environment_links` table
(migrations 070–071). That is out of scope for an MVP.

### 1.3 Project

The wire shape is `OrchestrationProjectShell` (`packages/contracts/src/orchestrationProject.ts:8`):
`id`, `title`, `hasCustomTitle?`, `workspaceRoot`, `repositoryIdentity?`, `defaultModelSelection|null`,
`defaultThreadEnvMode?`, `autoPull?`, `faviconPath?`, `projectIcon?`, `scripts: ProjectScript[]`,
`trackedFolders?` (multi-repository projects, at most 128), `pinnedAt?`, `archivedAt?`,
`createdAt`, `updatedAt`.

Projects are **not** v2 thread events. They are their own aggregate (`aggregate_kind='project'`)
in the same `orchestration_events` log, with three event types: `project.created`,
`project.meta-updated` (a sparse patch: absent means unchanged, `null` means cleared) and
`project.deleted` (`packages/contracts/src/applicationEvent.ts:110`). They are mutated through
the separate `projects.mutate` RPC with `ProjectMutation = project.create | project.update |
project.delete` (`packages/contracts/src/project.ts:242`). The read model is the
`projection_projects` table (§3.3).

### 1.4 Thread (`OrchestrationV2AppThread`, `orchestrationV2.ts:501-589`)

These are the fields the MVP needs; the rest are optional and can be passed through.

- Identity and ownership: `id`, `projectId`, `title`, `createdBy`, `creationSource`, `createdAt`,
  `updatedAt`, `deletedAt|null` (soft delete followed by a purge).
- Provider: `providerInstanceId`, `modelSelection`, `activeProviderThreadId|null`.
- Modes: `runtimeMode`, `interactionMode`.
- Worktree binding: `branch: GitRefName|null` and `worktreePath|null`. A `null` worktree means
  the thread works in the project's `workspaceRoot`. Clients mostly change these through
  `thread.metadata.update`, with optimistic `expectedWorktreePath`/`expectedBranch`.
- Lineage (`:189`): `{parentThreadId|null, relationshipToParent: "fork"|"subagent"|null,
  rootThreadId, sideChat?, workflowStep?}`. Thread lists show only "listed" lineages: not
  subagents, side chats or workflow steps (`isListedThreadLineage`, `:203`).
- `forkedFrom|null`: `{type:"run",threadId,runId}`, `{type:"node",nodeId}` or
  `{type:"provider_thread",providerThreadId,providerTurnId?}`.
- `linkOrigin?` (`:126`): `{sessionId, label, access?}`. It names the MCP client session of the
  linked environment whose agent created the thread. It is set at creation, never changed, and
  inherited by work derived from the thread. A link below `full-access` is "fenced": it may only
  change work from the same link (`linkOriginIsFenced`, `:139`). Only the server sets it;
  `thread.create` from a client never carries it (`:3346`).
- `delegatedFrom?` (`:146`): `{environmentId, threadId, title}`, set when a thread in a linked
  environment delegated this one.
- `workflowRun?` (`:169`): `{environmentId, runId, workflow, step}`.
- Settlement and archive: `archivedAt|null`, `settledOverride: "settled"|"active"|null`,
  `settledAt|null`, `unsettledAt?`, `snoozedUntil?`, `snoozedAt?`, `lastSnoozeWakeAt?`,
  `autoSettleDisabledAt?`.
- Ordering: `pinnedAt?`, `pinOrderKey?`, `activeOrderKey?`. These are fractional-index style order
  keys; the client generates them (**UNVERIFIED**).
- Read state: `lastVisitedAt|null` and `opens?` (`{openedAt, score, picks[]}`, used for search
  ranking, `:480`).
- Other fields: `tags?`, `linkedPullRequest?`, `pullRequests?`, `branchPullRequest?`, `issues?`,
  `limitRecovery?`, `guestShare?`, `titleRegeneration?`, `lastTitleRegeneration?`, `titleRenamed?`,
  `rollbackRequestId?`, `rollbackFailure?`, `rollbackUnrestored?`, `historyOrigin?`.

There are two kinds of delegated thread (`:610-622`):
- `isDelegatedAppThread`: `relationshipToParent === "subagent"` or `delegatedFrom != null`.
- `isProviderNativeSubagentThread`: a subagent with `creationSource === "provider"`, a child the
  provider spawned itself. It is read-only: it cannot receive messages. T3 `delegate_task` children
  (`app_owned`) can. Their thread id is derived as `thread:delegated-task:<commandId>`
  (`IdAllocator.ts:291-294`).

### 1.4a Where delegated children show (and where they do not)

Verified against t3code (`R` = `packages/contracts/src/orchestrationV2.ts`, `TS` =
`packages/client-runtime/src/state/threadShell.ts`):

- **A `delegate_task` child is a thread with `lineage.relationshipToParent: "subagent"`**,
  `lineage.parentThreadId` = the parent and `forkedFrom: {type:"node", nodeId}`
  (`makeSubagentChildThread`, `packages/provider-core/src/server/subagentProjection.ts:60-90`).
  Provider-native subagents (Claude's Task tool, Codex agents) go through the same function, so
  they are also `subagent` threads, told apart only by `creationSource: "provider"` (`R:618`) and
  the `origin` of their `subagents` row (`provider_native` vs `app_owned`).
- **Thread lists never show them.** `isListedThreadLineage` (`R:203`) is false for
  `relationshipToParent === "subagent"`, `sideChat === true` and `workflowStep === true`
  ("Subagents and side chats live inside their parent's view … never in thread lists",
  `R:199-202`). The web sidebar filters with it through `isShownUnderParent`
  (`TS:65-71` → `Sidebar.logic.ts:600-620`, the Working/Settled/pinned groups and delete-fallback
  at `:1385-1400`), the command palette does too (`CommandPalette.logic.ts:470-480`), as do the
  mobile list (`threadListV2.ts:386,772`), the background announcer and idle compaction.
  Nothing else is needed: the shell stream still *sends* these threads
  (`ShellStream.ts:239-262` may omit idle subagent shells from a trimmed snapshot, which is why the client must not assume every child is present).
- **Remote delegation is the one exception.** A task a *linked environment* delegated here has
  `delegatedFrom` set (`R:146`, listed state `isDelegatedAppThread` `R:611`), but its lineage is
  a plain, listed thread on that machine. `delegatedUnderParentAtom` (`TS:763-790`) hides it from
  lists **only when the delegating parent's environment is also connected in this client and the
  parent is not archived**; otherwise it keeps its own row so the work is never out of reach
  (`TS:57-64`).
- **A child's approval is answered from the parent.** The web and mobile apps list every pending
  approval of the open thread's descendants above its composer (`createChildThreadApprovalsAtom`,
  `ChildThreadApprovals.tsx`) and respond on the child's thread. Which children ask is
  `subagentRequest`/`sideChatRequest` (`TS`): a subagent with a live run, or a side chat.
  Provider-native subagents are skipped, as their requests are recorded on the parent. T3 shows no
  card for a subagent's *question* (its coordinator answers it); Kiln desktop also shows the
  blocking ones, so the user can answer (#169, `model/child_requests.rs`).
- **Where they are shown instead:** inside the parent. The thread's projection lists
  `subagents` rows (`OrchestrationV2Subagent`, `R:1038`) and the details panel's lineage section
  (`ThreadRelationshipsControl.tsx:552-610`) joins them to child threads by `childThreadId`. A
  subagent thread opens in the right panel by default, in the main view with Cmd/Ctrl-click
  (`docs/user/subagents.md`, "Side panel vs. main view"; setting "Open subagents and side chats in",
  `settingsSearch.ts:854`). An open child is represented in the sidebar by its nearest listed
  ancestor (`resolveListedAncestorThreadRef`, `TS:73-100`) and shows the parent through
  `lineage.parentThreadId` (`ChatView.tsx:919-929`). Provider-native children are read-only
  (`R:617`); delegated ones have a composer.
- **Explicit new threads stay in the list.** `t3_thread_launch` / `create_threads` make plain
  top-level threads (no lineage; `delegate_task` is the only tool that sets
  `relationshipToParent: "subagent"`), so they are listed.
- Note: T3 hides *every* `subagent` thread, including
  provider-native ones, not just `delegate_task` ones (and side chats / workflow steps too); and
  T3's own surface for them is the thread-details "Agents/lineage" section plus subagent cards in
  the transcript and the right-panel Subagents tab. The sidebar shows a running-subagent count.

**Our client (UI12, SUB2).** `crates/kiln-app` reads the same wire fields: `ThreadShell.lineage`
(`parentThreadId`, `relationshipToParent`, `sideChat`, `workflowStep`) and `delegatedFrom`;
`Lineage::is_listed` is `isListedThreadLineage`, `AppState::is_listed` adds the
`delegatedUnderParent` rule (parent thread known, in the delegating environment, not archived).
The sidebar, keyboard navigation and palette use it. The right panel's **Subagents** tab
joins the selected thread's `subagents` and `runs` projection rows to the shell list. Follow-up
rows collapse by child thread, and remote rows by environment and thread. The tree nests
provider-native agents by launcher node and follows shell lineage for deeper descendants.
It excludes rolled-back agents and shells referenced only by rolled-back rows. A branch with
active work sorts first, and the footer counts the whole tree.

The tree depends on a full shell subscription. Kiln leaves `omitIdleSubagents` unset when
connecting to Kiln or T3 servers, so it can build the family from the shell stream and the
selected projection without calling `orchestration.getThreadFamily`.

Selecting a child opens its thread in the main view. The header goes back to its immediate
lineage parent, while the sidebar highlights the nearest listed ancestor. Remote agents use
the linked read path below, and a threadless native agent opens its detail pane in the tab.
The sidebar bot badge reads `runningSubagentCount` from the listed thread's shell.

![A Subagents tree with a nested child](img/subagents-tree.png)

**Claude's own subagents (SUB1).** Kiln makes T3's provider-native child threads for Claude's
`Agent` tool. The Claude adapter (`kiln-providers`
`claude/subagents.rs`) routes every frame with a `parent_tool_use_id` to its subagent and keeps it
out of the parent turn (frames arriving before their `task_started` are held, 64 owners × 256
frames); it emits `subagent.updated` (`NativeSubagent`: task id, owner task, title, prompt, model,
status, progress, result, ordinal) and `subagent_item.updated` (the child's prompt, thinking,
tool calls, replies and a `task:<id>:result` item when the result is not its last reply). The
`Agent` `tool_use` itself makes no parent tool item. The domain (`kiln-domain`
`native_subagent.rs`, `ProviderInput::NativeSubagent`) writes, under the parent's and child's
locks: the child `thread.created` (id `subagent_thread`: `thread:subagent:` + the first 16 hex of
sha256 of the legacy provider-thread id, T3's), lineage `subagent`, `creationSource: provider`,
no runs; a runless `root_turn` node on the child; the parent's `subagent` node, `subagents` row
(`provider_native`, `childThreadId`) and `subagent` item; and on the child the prompt as a user
message (ordinal 100) and every later item with its own ordinal, tool calls with `tool_call`
nodes. A stop ends the run's subagents (and nested ones) `interrupted`, with their open tool calls;
a provider exit ends them `failed` (`cancelled` after a stop); a server restart ends open
`provider_native` rows `cancelled` (`effects.rs` `cancel_orphaned_subagents`). Background
subagents settle only on `task_notification`; their wake reports only tasks known in the
background roster that are not nested. `message.dispatch` and a pull-request watch on such a child
are refused with T3's text ("This subagent is run by its provider and cannot take messages.
Message the parent thread instead."). The app (`model/subagent_bar.rs`, `ui/linked.rs`) shows
T3's `ProviderSubagentBar` instead of the composer for any `subagent` + `creationSource:
provider` thread, from our server or a real T3 one: provider mark, model label (catalog name),
raw effort when the selection has one, the status from the child's last runless `root_turn`
(Starting / Working {elapsed} / Waiting / Completed in {elapsed} / Interrupted / Failed /
Cancelled / Idle, ticking each second while live), "Runs on its own", and "Open parent"; a
`Status` node reads "{model} subagent: {status}". The parent's card is a button named
`Open <title>`. Rows and cards with a `childThreadId` open the child in the main view; F8's
detail pane stays for rows without one. Not done: the wake notice's `childThreadId`, a parent
tool item still made by a permission request for a subagent's tool, model aliases resolved
through the catalog, effort in the child's `modelSelection`, resuming a finished subagent
(SendMessage), workflows, the Stop-subagent button, the right-panel tab, the restart sweep
for a subagent left running across a rollback (only threads with `runningSubagentCount` are
visited), and ending subagents when the interrupt request itself fails.

**Opening a task (F8).** What T3 does for a click on a task row (`ThreadRelationshipsControl.tsx`
`RemoteSubagentRow`, `V2LifecycleRow.tsx` `SubagentTimelineLink`, `useLinkedThreadOpener` in
`apps/web/src/state/linkedThreadView.ts`, `LinkedThreadPane.tsx`):

- A subagent with a `childThreadId` opens that thread (read-only for `creationSource: "provider"`).
- A task with `remoteChild` (it runs on a linked machine) opens by `resolveLinkedThreadOpen`: this
  client's own connection to that machine wins and opens the thread in place; otherwise it is *read*
  through the machine that holds the link: `peerLinks.subscribeThread {environmentId, threadId}`
  streams the owner's thread items (a bounded snapshot, then events; no completion marker),
  `peerLinks.threadHistoryPage {…, cursor}` loads the turns before the window, `peerLinks.threadItem`
  an item in full. The page is read-only ("Read-only · On {label} via {via} · Working"), shows
  `linkedThreadFailure` text when the read fails (only `unreachable` is asked again by itself, after
  15 s; "Try again" for it and for an untyped failure) and keeps what was read through a failure.
  "Connect to interact" pairs this client with the machine over a full-access link (`peerLinks.pairClient`).
- Claude's own subagents (its `Agent` tool) **do** have a `childThreadId` in T3's orchestrator v2
  (since 2026-10-02): `system/task_started` creates a hidden, read-only child thread with no runs
  that mirrors the subagent's prompt, tool calls and replies, and the card opens it (corrected
  2026-12-20; earlier versions of this note said otherwise; `exposesSubagentThreadIds: false` is read
  by nothing). Kiln's server does the same (SUB1, above).
- A subagent row with neither (from older servers or other providers) is not clickable in T3: its
  transcript card shows title, status, elapsed and a detail line, and a hover card shows model,
  status, elapsed, workspace and `subagentDetailPreview` (280 characters of the progress while
  going, of the result when finished).

Ours: Tasks view rows open the child thread, a *read* of the remote thread (`model/linked.rs`: a
hidden stand-in thread, `linked:<via>:<env>:<thread>`, a child of the delegating thread, drawn by the
ordinary transcript list; `ui/linked.rs` the header, failure alert, "Load earlier turns" and the
read-only bar; client side `kiln_client::linked`), or, for a task with neither, a detail pane
(`ui/tasks_panel.rs`) with T3's hover-card fields plus the full prompt, progress and result. A read is
opened even when this client has not seen a link to the machine (T3 leaves such a row unclickable);
the relay's refusal says why. Deferred: "Connect to interact", `peerLinks.threadItem` for deferred item
bodies, opening a remote read in a side panel (T3's default; ours is the main view), partial-timeline
event handling for a bounded window.

The `delegatedUnderParent` rule (a remote child is hidden only when the delegating parent's
environment is enabled in this client and the parent is not archived) holds by construction: this
client has no per-environment disable switch, so every registered environment counts as enabled, and
`AppState::is_listed` already requires the parent thread to be known in that environment.

**Codex's own subagents (SUB3).** A Codex child has its own provider thread and a
provider turn for each native turn, with `runAttemptId: null` and a runless
`root_turn` node. Its provider thread becomes the child's `activeProviderThreadId`
and records the launching provider thread and turn in `forkedFrom`. The parent's
card belongs to the spawning turn and references the child's provider thread.
Nested cards live on the thread that launched them. Their `runId` is null, and
`lineage.rootThreadId` still names the top-level thread. The shell can derive the
child's activity from its runless roots. A restart cancels open child turns and
clears the orphaned background roster.

Children reuse the read-only transcript and subagent bar from SUB1. Approvals and
questions are projected on the root thread under the top-level subagent node, with
the root run and provider turn. The reply returns through the child turn in the
shared Codex session.

### 1.5 Run (one user turn) and RunAttempt

`OrchestrationV2Run` (`:822-868`):
`id`, `threadId`, `ordinal` (1-based per thread, unique `(thread_id, ordinal)`), `providerInstanceId`,
`modelSelection`, `providerThreadId|null`, `userMessageId`, `rootNodeId|null`, `activeAttemptId|null`,
`status`, `queuePosition?`, `queueHeld?`, `explicitQueue?`, `steerWhenReadyRunId?`, `requestedAt`,
`startedAt|null`, `completedAt|null`, `checkpointId|null`, `contextHandoffId|null`, continuation
links (`restartContinuationOfRunId?`, `manualContinuationOfRunId?`, `usageLimitContinuationOfRunId?`),
`delegatedTaskId?`, `workStartedAt?`, `sourcePlanRef?`, `delegatedCompletion?`,
`workspacePreparation?` (the worktree strategy that still has to be prepared), `freshContext?`,
`outputSchema?` and `output?`.

`RunStatus` (`:719`): `preparing`, `queued`, `starting`, `running`, `waiting`, `completed`,
`interrupted`, `failed`, `cancelled`, `rolled_back`.

`OrchestrationV2RunAttempt` (`:883`) is one try at executing a run: `attemptOrdinal`,
`rootNodeId`, `providerThreadId`, `providerTurnId|null`, `reason` (`initial`, `steering_restart`,
`retry`, `provider_recovery`), `status` (`pending`, `running`, `completed`, `interrupted`, `failed`,
`cancelled`, `superseded`) and `startedModes` (the runtime and interaction modes the turn started
with; changing a mode only affects the next turn).

### 1.6 Execution nodes, turn items, messages, plans

- **ExecutionNode** (`:912`) is the tree of work inside a run. `kind` is one of `root_turn`,
  `assistant_message`, `reasoning`, `plan`, `todo_list`, `tool_call`, `approval_request`,
  `user_input_request`, `subagent`, `hook` or `system`. `status` is one of `idle`, `pending`,
  `running`, `waiting`, `completed`, `interrupted`, `failed`, `cancelled` or `rolled_back`. A
  node is active while it is `pending`, `running` or `waiting` (`isOrchestrationV2WorkActive`, `:1082`).
- **ConversationMessage** (`:1532`): `id`, `threadId`, `runId`, `nodeId`, `role`
  (`user`/`assistant`/`system`), `text`, `context?`, `attachments[]`, `streaming`, timestamps,
  `notification?` (a server-generated wake), `delegatedCompletion?`, `followsThreadSelection?`,
  `scheduledTaskId?`, `senderThreadId?`, `linkedSender?`, `idleCompaction?`, `workflowScript?`.
  When an agent sends a message, the provider sees an attribution note prepended to the text
  (`withMessageSenderNote`, `:651`).
- **TurnItem** (`:1914-2151`) is the **timeline row clients render**. The union is
  discriminated on `type`. Every member has these base fields (`:1789`): `id`, `threadId`, `runId`,
  `nodeId`, `providerThreadId`, `providerTurnId`, `nativeItemRef`, `parentItemId`, `ordinal`,
  `status` (`idle`, `pending`, `running`, `waiting`, `completed`, `failed`, `cancelled`,
  `interrupted`), `title`, `startedAt`, `completedAt`, `updatedAt`, plus optional tool display
  hints and a wire-only `deferredWork` cursor. The `type` values:

  | `type` | Key fields |
  |---|---|
  | `user_message` | `messageId`, `text`, `attachments`, `inputIntent` (`turn_start`, `queued_turn`, `steer`, `promoted_queued_to_steer`), `context?`, `modelSwitch?`, `freshContext?` |
  | `assistant_message` | `messageId`, `text`, `streaming`, `phase?` (`commentary`, `partial_answer`, `final_answer`), `delivery?: "async"` |
  | `reasoning` | `text`, `streaming` |
  | `proposed_plan` | `planId`, `markdown`, `streaming` |
  | `todo_list` | `planId`, `steps[{id,text,status,...}]`, `explanation?` |
  | `user_input_request` | `requestId`, `questions[]`, `questionAnswer?`, `responseMode?: "message"` |
  | `approval_request` | `requestId`, `requestKind`, `prompt?`, `reason?`, `options?`, `fullAccessOverride?` |
  | `command_execution` | `input`, `output?`, `outputOmitted?`, `exitCode?`, `monitor?`, `completionWake?` |
  | `file_change` | `fileName`, `additions?`, `deletions?`, `diffStr?`, `oldStr?`, `newStr?`, `changes?` |
  | `file_search` / `web_search` | `pattern(s)?`, `results?` |
  | `dynamic_tool` | `toolName`, `input`, `output?`, `outputOmitted?` (MCP tools and similar) |
  | `subagent` | `subagentId`, `origin`, `driver`, `providerInstanceId`, `childThreadId`, `remoteChild?`, `prompt`, `progress?`, `result` |
  | `checkpoint` | `checkpointId`, `scopeId`, `files[]`, `filesTotal?` |
  | `run_interrupt_request` / `run_interrupt_result` | `message`, `unresponsiveAt?` (the client offers Force stop once this is set) |
  | `notification` | the `Notification` fields: `source`, `outcome`, `summary`, `detail?`. It stands in for the `user_message` item of a message that carries a `notification` or `delegatedCompletion` (`notificationTurnItem`; the message keeps the provider's text, see mcp-and-peers.md) |
  | `system_notice` | `message`, `level?`, `mcpSignIn?` |
  | `error` | `failure: {class, message, code, retryable, resetAt?}`, `retry?` |
  | `compaction`, `handoff`, `fork`, `thread_created` | context-management markers |
  | `secret_request`, `link_request`, `feedback_request` | user-only cards; only internal commands can complete them |

  Clients have to tolerate unknown `type` values: they decode to "unknown" and get dropped
  (`ForwardCompatibleUnionArray`, `:2156`).
- **ProjectedTurnItem** (`:2177`): `{position, visibility: local|inherited|synthetic, sourceThreadId,
  sourceItemId, item}`. These make up `visibleTurnItems`, the timeline that also includes rows a
  fork inherited from its source thread.
- **Turn item ordinals**: the table `orchestration_v2_turn_item_positions` allots one ordinal per
  item in the thread. The scheme is `runOrdinal * 1_000_000 + n`
  (`apps/server/src/persistence/Migrations/OrchestrationV2/Foundation.ts:122-148`;
  allocator in `apps/server/src/orchestration-v2/TurnItemPositionStore.ts`, which takes a
  `run_start` or `append` placement).
- **PlanArtifact** (`:1604`): `proposed_plan {markdown}` or `todo_list {steps, explanation?}`.
  `status` is `draft`, `active`, `completed` or `superseded`.

### 1.7 Pending requests (approvals and questions)

`OrchestrationV2RuntimeRequest` (`:1422`): `id`, `nodeId`, `providerTurnId`, `nativeRequestRef`,
`kind` (a `ProviderRequestKind`, or `dynamic_tool_call`, `user_input` or `auth_refresh`),
`status` (`pending`, `resolved`, `expired`, `cancelled`) and `responseCapability`:
- `{type:"live", providerSessionId, supportsFeedback?}`: the answer goes to a live provider callback.
- `{type:"message"}`: the answer is sent as a new message.
- `{type:"not_resumable", reason}`.

It also holds `decision?`, `feedback?` and `answers?` once answered. When a provider raises a
request, the adapter writes a node (`approval_request` or `user_input_request`, status `waiting`),
the runtime request and the matching turn item, for example
`apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts:5132-5150`. The client answers with
`runtime-request.respond`, which enqueues a `runtime-request.respond` effect. For a `user_input`
request the decider first decodes `answers` as `Record<string, string | string[] | {answers:
string[]}>` and stores `{answers: [...]}` values as the bare array; any other value fails the
command (`Orchestrator.ts:733-742`, `:11812-11820`). The `message` capability's checks ("Answer each
question before sending.") follow at `:11829-11904`. The shell summarizes
the oldest pending request as `pendingRuntimeRequest {id, kind, createdAt, blocking?, userOnly?}`
(`:2397`).

### 1.8 Subagents and background work

`OrchestrationV2Subagent` (`:1038`): `id` (a NodeId), `parentNodeId`, `origin`
(`provider_native` or `app_owned`), `driver`, `providerInstanceId`, `providerThreadId`,
`childThreadId|null`, `remoteChild?` (a task delegated to another environment, `:1015`),
`nativeTaskRef`, `prompt`, `title`, `model`, `completionWake?` (`always` or `settled_only`),
`completionDelivery?` (`pending`, `claimed`, `acknowledged`, `delivered`, `disposed`),
`status`, `progress?`, `workflow?`, `result`, timestamps.

The parent hears about a finished task through `run.delegatedCompletion`, a cohort with a
`generation` and a delivery message, and through `notification` messages. This is the most
intricate part of the orchestrator (`Orchestrator.ts:15236-16120`). **An MVP can leave it out.**

`ProviderThread.pendingBackgroundTasks` (`:1204`, kinds `subagent`, `command`, `monitor`,
`background_task`) lists background work that outlived a turn. The shell copies the list so
clients can show "waiting on N tasks".

### 1.9 Provider-side records

These are needed for the projection snapshot shape even if the Rust side only ever has one
provider:

- `ProviderSession` (`:1111`): a process or connection. `status` is `starting`, `ready`, `running`,
  `waiting`, `stopped` or `error`. It also carries `capabilities` (§1.10), `cwd`, `model`,
  `startupPhase?` and `lastError`.
- `ProviderThread` (`:1264`): one native conversation. `status` is `not_loaded`, `idle`, `active`,
  `archived`, `closed` or `error`. Other fields: `nativeThreadRef`, `first/lastRunOrdinal`,
  `handoffIds[]`, `forkedFrom`, `pendingBackgroundTasks`, `contextUsage`, `nativeMetadata`, `goal`.
- `ProviderTurn` (`:1358`): one native turn, with `ordinal` unique per provider thread, `status`,
  `tokenUsage?`, `turnTokenUsage?` and `model?`.
- `ContextHandoff` (`:1314`) and `ContextTransfer` (`:274`): fork, provider switch and merge-back
  context. A thread's `contextTransfers` hold those it is the source **or** the target of
  (`ProjectionStore.ts:4731`). Merge-back: #48.
- Kiln's fork (`decide/transfer.rs`): the first message forks the source's session natively when the
  adapter can and the source turn has native refs, else sends the history. Rewinding the fork to
  before its own first turn keeps the source's conversation either way.
- `CheckpointScope` and `Checkpoint`: see §5.3.

### 1.10 Provider capabilities and steering

`OrchestrationV2ProviderCapabilities` (`:432`) is a matrix grouped into `sessions`, `threads`,
`turns`, `streaming`, `tools`, `approvals`, `planning`, `subagents`, `context`, `checkpointing`,
`identity` and `runtimePolicy`. The orchestrator branches on these flags in `turns` (`:324`):
`supportsActiveSteering`, `supportsSteeringByInterruptRestart`, `supportsQueuedMessages`,
`supportsInterrupt`, `activeSteeringAcceptsAttachments`, `activeSteeringDuringCompaction`. Each
session snapshot carries its capabilities, so clients read them from `providerSessions[]`.

### 1.11 Thread status as clients see it

The shell `status` (`:2391`) is `"idle"` or a `RunStatus`. The server derives it from the
**latest run's stored status** (`ProjectionStore.ts:2183-2203`). `idle` means there is no run;
an unknown value maps to `failed`. Alongside it the shell carries:
- `activeRunId`, `activityRunStatus` (`preparing`, `starting`, `running` or `waiting`) and
  `activityRunStartedAt`.
- `latestRunId`, `latestRun{Requested,Started,Completed}At` and `latestRunStopRequested`.
- `lastError`, `lastErrorClass`, `lastErrorCode` and `usageLimitResetAt`.
- `pendingRuntimeRequest`, `pendingBackgroundTasks`, `hasActionableProposedPlan`, `goal`,
  `itemCount` and `visibleItemCount`.

A subagent child is "live" if any of these holds: it has an activity status; its status is
`queued`, `preparing`, `starting`, `running` or `waiting`; it has a pending request; or it has
background tasks (`isLiveSubagentShell`, `:2519`).

---

## 2. Commands, events and the decide logic

### 2.1 RPC surface (`ORCHESTRATION_V2_WS_METHODS`, `orchestrationV2.ts:4115-4139`; schemas `:4784-4869`)

| Method | Input → Output | MVP? |
|---|---|---|
| `orchestration.dispatchCommand` | `OrchestrationV2Command` → `{sequence}` | **yes** |
| `orchestration.subscribeShell` | `SubscribeShellInput` → stream of `ShellStreamItem` | **yes** |
| `orchestration.subscribeThread` | `SubscribeThreadInput` → stream of `ThreadStreamItem` | **yes** |
| `orchestration.launchThread` | `ThreadLaunchInput` → `{threadId, projection, resumed, sequence?}` | **yes** (new-thread UI and worktrees) |
| `orchestration.getThreadProjection` | `{threadId}` → `ThreadProjection` | yes |
| `orchestration.getTurnItem` | `{threadId, itemId, revision?}` → `{item}` (full output that the wire left out) | yes |
| `orchestration.getTurnDiff` / `getFullThreadDiff` | turn-count range → diff (`packages/contracts/src/checkpointDiff.ts`) | yes (diff view) |
| `orchestration.subscribeCommandOutput` | `{threadId,itemId}` → `{kind: replace\|append, text, truncated, running}` (`:4150`), not persisted | nice-to-have |
| `orchestration.getArchivedShellSnapshot` | `{}` → archived threads and projects | yes |
| `orchestration.getThreadFamily`, `getThreadTitles`, `getThreadLinkMetadata`, `getWorktreeThreadIds`, `getOlderSettledThreads`, `searchThread(Stream)` | reads | later |
| `orchestration.searchThreads` | message search, one best hit per thread (`search.md`) | done (F9) |
| `orchestration.forceStopThread` | `{threadId, runId?}` → `{outcome: killed\|released\|releasing\|shared, sharedWithThreadIds}` (`:4556`) | later |
| `orchestration.stopWorkflow`, `getWorkflowScript`, `getNativeChildWork`, `subscribePromptSuggestion` | workflows and native subagents | defer |

Errors are tagged: `OrchestrationV2DispatchCommandError {commandId, commandType, message, detail?}`
(`:4489`) and so on.

### 2.2 Public commands (`OrchestrationV2Command`, `orchestrationV2.ts:3321-3854`)

Every command has `type`, `commandId` (generated by the client and used as the idempotency key)
and usually `threadId`. The table lists the other payload fields and the events each command
produces. Mapping simple thread mutations to events is mechanical
(`Orchestrator.ts:5727-5760`): every `thread.*` mutation event carries **the full updated
`AppThread`** as its payload.

| Command | Extra payload | Emits / effects |
|---|---|---|
| `thread.create` | `createdBy`, `creationSource`, `projectId`, `title`, `titleRenamed?`, `modelSelection`, `runtimeMode`, `interactionMode`, `branch\|null`, `worktreePath\|null`. Server-only: `linkOrigin?`, `delegatedFrom?`, `workflowRun?`, `importedNativeThread?`, `initialMessage?` (`{messageId, text, attachments, context?, titleSeed?, scheduledTaskId?, senderThreadId?, outputSchema?, workspaceStrategy?}`) | `thread.created`; with `initialMessage` the first run is created in the same commit (§2.5) |
| `thread.archive` / `thread.unarchive` | — | `thread.archived` / `thread.unarchived`; cascades to live side chats |
| `thread.delete` | `onlyIfUnused?` | `thread.deleted`, cancellation of live work, effects `scheduled-tasks.cleanup`, `terminal.cleanup`, `preview.cleanup`, `attachment.cleanup`, `thread-content.purge` (`apps/server/src/orchestration-v2/ThreadDeletion.ts:216-243`); cancels unsettled `provider-runtime.continue` and `thread-title.generate` effects (`Orchestrator.ts:16248-16311`) |
| `thread.settle` | `expectedLatestRunId?`, `settledAt?` | `thread.settled` |
| `thread.auto-settle` | `snapshotAt`, `settledAt?` | `thread.settled`; rejected if the thread changed after `snapshotAt`, has any override, or has a queued run within 2 minutes of the last run ending (`Orchestrator.ts:16201-16246`, `QUEUED_TURN_START_GRACE_MS` `:796`) |
| `thread.unsettle` | `reason:"user"`, `restoreUnsettledAt?` | `thread.unsettled` |
| `thread.snooze` / `thread.unsnooze` | `snoozedUntil` / `reason:"user"` | `thread.snoozed` / `thread.unsnoozed` |
| `thread.auto-settle.set` | `enabled` | `thread.auto-settle-set` |
| `thread.pin` / `thread.unpin` / `thread.pin.reorder` / `thread.active.reorder` | `orderKey?` / — / `orderKey` / `orderKey` | `thread.pinned` / `thread.unpinned` / `thread.pin-reordered` / `thread.active-reordered` |
| `thread.tag.set` | `tag`, `tagged` | `thread.tags-updated` |
| `thread.visit` | `visitedAt`, `opened?`, `searchQuery?` | `thread.visit-recorded` (payload `{lastVisitedAt, opens}` only, `:593`); a stale visit produces no events and still succeeds |
| `thread.mark-unread` | — | `thread.marked-unread` |
| `thread.metadata.update` | `title?`, `regenerateTitle?`, `branch?`, `worktreePath?`, `expectedWorktreePath?`, `expectedBranch?`, `continuation?{messageId,text}`, `expectedEmpty?`, `limitRecovery?`, `linkedPullRequest?` | `thread.metadata-updated`; `continuation` also dispatches a queued message in the same commit |
| `thread.runtime-mode.set` / `thread.interaction-mode.set` / `thread.model-selection.set` | the mode or selection | `thread.runtime-mode-updated` / `thread.interaction-mode-updated` / `thread.model-selection-updated` |
| `provider.switch` | `modelSelection` | `thread.provider-switched` and a detach of the old provider's sessions; rejected while a run is active or the session has background work (`Orchestrator.ts:4906-4995`). `thread.model-selection.set` with another instance does the same (checks at `:4890-5000`). `message.dispatch` with another instance emits `thread.provider-switched` itself and writes the handoff in the same command (`:8628-8655`, `:9880-10100`); during an active run it is queued, not refused. Built: "Changing provider" in §5.4 |
| `thread.title.regeneration.complete` | `requestId`, `title?`, `outcome? {status, message?}` | `thread.metadata-updated` only for the current request. Clears `titleRegeneration`, records `lastTitleRegeneration` for explicit regeneration, and marks a generated title with `titleRenamed: false`. |
| `provider-session.detach` | `providerSessionId`, `reason?` | `provider-session.detached` and a `provider-session.detach` effect |
| `message.dispatch` | see §2.4 | `message.updated`, `turn-item.updated`, `run.created`/`run.updated`, `run-attempt.created`, `node.updated`, `provider-thread.updated`, `checkpoint-scope.created`, and effects such as `provider-turn.start` |
| `prepared-run.release` | `runId` | run `preparing → starting`, root node, checkpoint scope, the workspace-preparation item set to `completed`, effect `provider-turn.start` (`Orchestrator.ts:12970-13060`) |
| `prepared-run.progress` | `runId`, `phase: worktree\|setup` | updates the preparation turn item |
| `prepared-run.fail` / `prepared-run.retry` | `runId`, `failure` / — | run → `failed` / re-prepare |
| `notification.delivery.accept` | `messageId` | delegated-completion bookkeeping |
| `run.interrupt` | `runId`, `reason?`, `holdQueue?` | `turn-item.updated` (`run_interrupt_request`) and effect `provider-turn.interrupt`; the run ends `interrupted` when the provider confirms |
| `thread.stop` | `reason?`, `stopDelegatedTasks?` | interrupts the active run, holds the queue, stops delegated tasks (`delegated-tasks.stop` effect); succeeds even with no events |
| `subagent.stop` | `runId`, `subagentId` | interrupts that subagent |
| `queued-message.promote-to-steer` | `queuedRunId`, `targetRunId` | cancels the queued run and steers its message into the target. A target that is not running its turn yet parks it instead (`steerWhenReadyRunId`); a slash command, or a compacting target, only moves it to the head of the queue, and may interrupt the target (`Orchestrator.ts:12234-12510`). Kiln does not park: it refuses with "The current turn is not running yet. Try again once it is." |
| `queue.resume` | — | clears `queueHeld` and starts the next queued run |
| `queued-run.start` / `queued-run.cancel` / `queued-run.reorder` / `queued-run.edit` | `runId` (+ `beforeRunId\|null` / + `text`, `attachments?`, `modelSelection?`, `context?`) | run status and position updates |
| `runtime-request.respond` | `requestId`, `decision?`, `feedback?`, `answers?`, `attachmentsByQuestionId?` | `runtime-request.updated` (resolved), node and turn item updates, effect `runtime-request.respond` |
| `thread.user-input.dismiss` | `requestId` | cancels a question |
| `checkpoint.rollback` | `scopeId`, `checkpointId`, `restoreFiles?` | `thread.metadata-updated` (`rollbackRequestId`), `checkpoint.rollback-requested`, effect `provider-thread.rollback` (§5.4) |
| `thread.fork` | `createdBy`, `creationSource`, `sourceThreadId`, `targetThreadId`, `sourcePoint` (`latest_stable`, `{run,runId}` or `{checkpoint,checkpointId}`), `title?`, `sideChat?`, `createdAt?` | on the target: `thread.created` (lineage fork), `context-transfer.created` (`pending`). No effect, and no `fork` turn item event: that row is synthesized in `visibleTurnItems` on read (`ProjectionStore.ts:1649`). The context is copied by the fork's first message |
| `thread.merge_back` | like fork, without `title` and `sideChat` | on the target, which must be the source's direct parent: `context-transfer.updated` (`superseded`) for earlier pending merges of the same fork, then `context-transfer.created` (`pending`). Applied by the target's next message, which consumes it (#48) |
| `delegated_task.request` | `parentThreadId`, `parentRunId`, `parentNodeId`, `task`, `title?`, `modelSelection`, `runtimeMode`, `interactionMode`, `workspaceStrategy?`, `completionWake?`, `createdAt?` | child `thread.created` plus its first run, `subagent.updated` and a subagent turn item on the parent (defer) |
| `delegated_task.wake-policy` / `.completion-delivery.acknowledge` / `.completion-delivery.dispose`, `thread.created.record` | — | delegation bookkeeping (defer) |
| `thread.pull-request.*`, `thread.issue.*`, `thread.guest-share.close`, `thread.guest-message.dismiss` | — | integrations (defer) |

The **server-only internal commands** (`OrchestrationV2InternalCommand`, `:3858-4110`) are
rejected from `dispatchCommand`: `run.output.submit`, `thread.guest-share.open/redeem`,
`thread.guest-message.submit`, `thread.project.adopt-folder`, `thread.pull-request-watch.*`,
`delegated_task.remote.*`, `checkpoint.rollback.fail`, `runtime-request.delivery.fail`,
`thread.interrupt.unresponsive`, `thread.background-work.settle`, `secret_request.record`,
`feedback_request.record` and `link_request.record`. Effects also write receipts under
synthetic command types; the live database has `checkpoint.capture` rows, for example.

### 2.3 Domain events (`OrchestrationV2DomainEvent`, `orchestrationV2.ts:2186-2352`)

Envelope (`:2186`): `{id: EventId, threadId, runId?, nodeId?, driver?, providerInstanceId?,
rawEventId?, occurredAt, type, payload}`. In storage it is wrapped as
`{sequence, commandId|null, event}` (`OrchestrationV2StoredEvent`, `:2644`).

| `type` | `payload` |
|---|---|
| `thread.created` | `AppThread` |
| `thread.{archived, unarchived, deleted, settled, unsettled, snoozed, unsnoozed, pinned, auto-settle-set, unpinned, pin-reordered, active-reordered, tags-updated, visited, marked-unread, metadata-updated, pull-request-synced, issue-synced, runtime-mode-updated, interaction-mode-updated, model-selection-updated, provider-switched, guest-share-updated}` | `AppThread` (the full thread) |
| `thread.pull-request-link-updated` | `ThreadPullRequestLink` |
| `thread.visit-recorded` | `{lastVisitedAt, opens}` |
| `run.created`, `run.updated` | `Run` |
| `run.background-work-cancelled` | `{runId, restartCancelledBackgroundWork[]}` |
| `run.output-submitted` | `{runId, output}` |
| `run-attempt.created`, `run-attempt.updated` | `RunAttempt` |
| `node.updated` | `ExecutionNode` |
| `subagent.updated` | `Subagent` |
| `provider-session.attached`, `provider-session.updated` | `ProviderSession` |
| `provider-session.detached` | `{providerSessionId, detachedAt, reason?}` |
| `provider-thread.updated` | `ProviderThread` |
| `provider-turn.updated` | `ProviderTurn` |
| `runtime-request.updated` | `RuntimeRequest` |
| `message.updated` | `ConversationMessage` (also used for streaming text updates) |
| `turn-item.updated` | `TurnItem` |
| `plan.updated` | `PlanArtifact` |
| `checkpoint-scope.created` | `CheckpointScope` |
| `checkpoint.captured` | `Checkpoint` |
| `checkpoint.rollback-requested` | `{scopeId, checkpointId, requestedAt}` |
| `context-handoff.updated` | `ContextHandoff` |
| `context-transfer.created`, `context-transfer.updated` | `ContextTransfer` |

Clients must skip unknown event types and still advance their cursor
(`OrchestrationV2UnknownThreadStreamEvent`, `:4430-4461`). The Rust server must never emit a
known `type` whose payload doesn't fully decode.

### 2.4 `message.dispatch` and steering

Payload (`:3619-3667`): `createdBy`, `creationSource`, `messageId`, `text`, `attachments`,
`context?`, `titleSeed?`, `modelSelection?`, `sourcePlanRef?` and **`dispatchMode`**:

- `{type:"start_immediately"}`: start a run now if nothing is active, otherwise queue it.
- `{type:"queue_after_active"}`: queue behind the active run.
- `{type:"steer_active", targetRunId}`: inject the message into the running provider turn.
- `{type:"restart_active", targetRunId}`: interrupt the active turn and restart with the message.
- `{type:"defer_start", workspaceStrategy?}`: create the run as `preparing` while a workspace is
  being set up; `prepared-run.release` starts it.

There is also an optional **`deliveryIntent: "auto" | "steer" | "restart"`**. When it is set, the
server picks the mode itself (`apps/server/src/orchestration-v2/CommandPolicy.ts:206-244`):

1. With no active run (`preparing`, `starting`, `running` or `waiting`): `start_immediately`.
2. With `steer` or `restart`: `steer_active` or `restart_active` against the active run.
3. With `auto`, queue when the active run is `preparing` or `starting`, or when its attempt has no
   `running` provider turn.
4. Otherwise go by the provider's capabilities: `supportsActiveSteering` → steer;
   `supportsQueuedMessages` → queue; `supportsSteeringByInterruptRestart` → restart; else queue.

Then (`CommandPolicy.ts:105-145`) a steer is downgraded to `queue_after_active` in three cases:
the target run is a maintenance command (`/compact` or sign-out); the provider can neither steer
nor restart; or the message is a slash command.

Other flags: `explicitQueue?: true` (the user asked for a separate turn), `freshContext?` (start a
new provider conversation; never steers), `outputSchema?`, `notification?`, `delegatedCompletion?`,
`steerFollowUpOfRunId?`, continuation ids, `scheduledTaskId?`, `senderThreadId?`, `linkedSender?`,
`idleCompaction?` and `guestMessageId?`.

### 2.5 Run lifecycle (the state machine)

```
                         message.dispatch
   ┌───────────────────────────┼─────────────────────────────┐
   │ defer_start               │ start_immediately,          │ start_immediately or
   │ (worktree launch)         │ no active run               │ queue_after_active, active run exists
   ▼                           ▼                             ▼
preparing ──prepared-run.release──► starting ◄──startNextQueuedRun── queued (queuePosition, queueHeld?)
   │                               │  effect provider-turn.start          │
   │ prepared-run.fail             │  ProviderTurnStartService:            ├─ queued-run.cancel ─► cancelled
   ▼                               ▼  run→running, attempt→running,       │
 failed                         running   root node→running               └─ promote-to-steer ─► (absorbed into active run)
                                   │   (approval/question nodes are `waiting`)
           ┌───────────────┬───────┴──────────┬───────────────────┐
           ▼               ▼                  ▼                   ▼
       completed      interrupted          failed           rolled_back
       (turn end)     (run.interrupt /     (provider error,  (checkpoint.rollback of
                       thread.stop)         usage limit)      a later run)
           │               │ (and cancelled)
           └───────┬───────┘
                   ▼  effect checkpoint.capture (RunExecutionService.ts:886-905)
         run.checkpointId set → handleRunUpdate → startNextQueuedRun
```

Code anchors:
- New run, immediate path (`Orchestrator.ts:8795-8990`). The orchestrator writes the
  `provider-thread.updated` placeholder, `run.created` (`status: starting`, or `preparing` for
  `defer_start`, `:8842`), `run-attempt.created` (`pending`, reason `initial`), the root node
  (`pending`), `checkpoint-scope.created` (the root run scope; skipped for `defer_start`), the user
  `message.updated` and the `user_message` turn item (`inputIntent: turn_start`). `defer_start`
  also adds a `command_execution` "workspace preparation" item (`running`).
- New run, queued path (`Orchestrator.ts:8163-8440`). The run is created as `queued`; its
  `queuePosition` is one past the highest position among queued runs. A user message from a
  client (`web` or `mobile`) releases any `queueHeld` runs, while server continuations and
  scheduled tasks leave them held (`:8226-8257`). A message sent while the launch worktree is still
  being prepared and no run exists is **rejected** (`:8177-8190`).
- Starting the next queued run (`Orchestrator.ts:2571`). Nothing starts if the thread is archived
  or deleted, or if any run is active. Otherwise it takes the head of `queuedRunsInDeliveryOrder`
  (`apps/server/src/orchestration-v2/QueuedRunOrder.ts:13`): sort by `queuePosition ?? ordinal`,
  then interleave delegated-completion wakes and user messages by `requestedAt`.
- **Usage limits hold the queue** (`usageLimitHoldsQueue`, `Orchestrator.ts:1108-1132`, called at
  `:2648`). If the latest executed run on the head's provider instance failed with class
  `usage_limit`, nothing starts on its own while that run is still the thread's latest (and, for
  automatic starts, while its `resetAt` is in the future even after a run on another provider; an
  unknown reset is lifted). `queue.resume` / `queued-run.start` are refused with "Continue the
  limited thread before resuming its queue." (`:16520`). A failed run also holds every queued run
  (`queueHeld`), and only a user's own message from a client releases them; that message starts
  at once and the queue follows it. Kiln: `shell::usage_limit_holds_queue`, used by
  `decide::queue::start_next_queued`, `resume` and `start` (ORC5).
- **Usage-limit recovery** (`UsageLimitRecoveryWorker.ts`, `limitRecoveryCommand`). Opt-in by
  two server settings, both off by default (`settings.ts:1510-1511`): `autoResumeLimitedThreads`
  and `snoozeLimitedThreads`. A candidate is a thread whose shell is `failed` with
  `lastErrorClass: usage_limit` and a parseable `usageLimitResetAt` later than the run's
  completion (an already-past reset cannot start a loop), not archived, settled or waiting on a
  request. **An unknown reset is never recovered** (no probe, no backoff: the banner says
  "Reset time unavailable; retry manually"). The sweep first *arms* the thread's
  `limitRecovery {runId, resetAt, autoResume, snooze, requestId}` with
  `thread.metadata.update` (command id `limit-arm:<thread>:<run>:<resetMs>`; `requestId` becomes
  that command's id) when either setting is on, unless the reset is more than 24 h overdue or
  only snooze is on and the reset has passed; a Stop that reached the run arms it disarmed.
  `snooze` sets `snoozedUntil = resetAt`. Once an armed `autoResume`'s reset passes (and no
  later user snooze holds it), it sends `message.dispatch` `text: "Continue where you left off."`,
  `createdBy: agent`, `creationSource: server`, `dispatchMode: start_immediately`,
  `usageLimitContinuationOfRunId: <run>`, `usageLimitRecoveryRequestId: <requestId>`, with
  command and message id `limit-resume:<thread>:<run>:<resetMs>:<requestId>` (so a repeat
  replays). Dispatch re-checks that run is still the latest, still usage-limited, and the
  recovery still armed with that request (else a no-op `thread.metadata-updated`). The resume
  does not release `queueHeld` runs (it is not a client message); the user's Resume does, and the
  limit no longer refuses it once the resumed run succeeded. On a delegated child the
  continuation counts as an owner send (`recordSubagentFollowup`), so its result reaches the
  parent once as a follow-up task. `thread.stop` and `run.interrupt` (`holdStoppedThread`) and
  `thread.settle` disarm `autoResume`; a user `thread.snooze` clears `snooze`. Clients change one
  thread's choice with `thread.metadata.update` `limitRecovery: {runId, resetAt, autoResume?,
  snooze?}` (one flag required; refused when the limit changed, the thread is settled, or a
  snooze's reset passed). The sweep runs on a scheduler tick, skipped until a relevant event, a
  settings change or `getLimitRecoveryWakeAt` (the earliest future armed reset or snooze). Kiln:
  `kiln_domain::limit_recovery_command` / `limit_recovery_wake_at`, swept by
  `kiln-server/src/limit_recovery.rs` (at startup, 0.5 s after a relevant event, on a settings
  change, at the wake time, else every minute). Kiln's dispatch leaves *when* to the sweep: it
  does not re-check the reset or snooze time (ORC6).
- Running (`ProviderTurnStartService.ts:2273-2315`). When the provider turn starts, the run
  becomes `running`, the attempt `running` (stamping `startedModes`), the root node `running`, the
  provider thread `active` and the provider session `updated`.
- **`waiting`.** In current code a run's *stored* status is rarely `waiting`; it reads as a legacy
  value (`CheckpointCaptureService.ts:257` calls it `legacyWaiting`). The orchestrator instead
  *treats* the latest run as `waiting` until its turn-end checkpoint capture commits, so steers
  and queued turns line up behind the capture (`holdRunAwaitingCapture`, `Orchestrator.ts:1934-1946`).
  Pending approvals make **nodes and turn items** `waiting`, not the run. **UNVERIFIED**: whether
  any adapter still stores run status `waiting`. For Rust: accept `waiting` on read, treat it as
  active, and don't produce it.
- **Stop.** `run.interrupt` writes a `run_interrupt_request` turn item and the effect
  `provider-turn.interrupt`. If the provider doesn't confirm in time, the internal
  `thread.interrupt.unresponsive` sets `unresponsiveAt` on that item and the client offers
  `forceStopThread`. `thread.stop` also holds the queue and stops delegated tasks.
  Kiln sets `unresponsiveAt` only for Terminal threads (`ProviderInput::StopUnanswered`), with a notice, and has
  no Force stop.
- **Steering.** `steer_active` writes a `user_message` turn item with `inputIntent: steer` and
  the effect `provider-turn.steer` (`EffectOutbox.ts:74-82`). `restart_active` uses the effect
  `provider-turn.restart`, which supersedes the attempt and starts a new one with reason
  `steering_restart`. A steer the provider never read gets re-queued after the run ends
  (`requeueUnreadSteers`, `Orchestrator.ts:3626`).
- **Settlement interaction.** Any message on a thread with `settledOverride !== null` emits
  `thread.unsettled` first (`settledOverride: null`, `settledAt: null`, `unsettledAt: now`). The
  exception is an `active` override, which keeps its earlier `unsettledAt`
  (`Orchestrator.ts:7611-7635`). Only messages someone actually sent end a snooze; automatic
  wakes don't (`:7636-7641`).

### 2.6 Dispatch pipeline, idempotency and locking

`dispatchWithReceipt` (`Orchestrator.ts:16990-17069`) takes these keyed locks:
- `threadDispatch.withLock(commandThreadId)` for every command.
- `thread.fork` and `thread.merge_back` lock the **target** (`commandThreadId`, `Orchestrator.ts:726`),
  which is also the receipt's aggregate. `thread.fork` takes the source's dispatch lock first; the
  source thread itself does not change. Merge-back reads the fork under the target's lock.
  Before taking any lock, a `latest_stable` merge waits for the fork's outstanding checkpoint.
- `thread.delete`, `thread.archive` and `thread.unarchive` also lock each live side chat;
  `thread.delete` additionally takes a global deletion lock.
- `message.dispatch` goes through a per-thread `messageIntake` lock first, to keep send order.
- A follow-up to an app-owned subagent locks its parent first. The parent lock always comes
  before the child lock, to avoid lock-order inversions.

`dispatchWithReceiptEffect` (`:16698-16978`) then:
1. Looks up the receipt by `commandId`. If one exists, `replayCommandReceipt` (`:16649`) answers
   instead: a rejected receipt fails again with `CommandPreviouslyRejected`; a receipt for a
   different thread fails with `CommandIdConflict`; otherwise it returns
   `{sequence: receipt.resultSequence, storedEvents: <events with that command_id>, replayed: true}`.
2. Calls `dispatchOnce` (`:16155`) for a plan `{events, effects, cancelUnsettledEffects?}`. A plan
   with no events is an error, except for an allow-list: `thread.visit`, `thread.stop`,
   `subagent.stop`, `thread.delete{onlyIfUnused}`, and a few others.
3. On failure, records a **rejected receipt** (`commitRejectedCommand`), so retrying the same
   `commandId` fails the same way. Mode-ceiling refusals are not recorded, because the user can
   fix them and retry.
4. On success, calls `EventSink.commitCommand` (`EventSink.ts:788-897`). In one transaction it
   reserves the receipt (`insertIfAbsent` with `result_sequence 0`), appends the events, applies
   them to the projections, enqueues the effects, upserts the receipt with the last sequence, and
   cancels any matching unsettled effects. After the commit it notifies the outbox and publishes
   the events. Commits and publishes share one semaphore, the "publish lane"
   (`EventSink.ts:328-352`), so subscribers never see sequences out of order.
5. Returns `{sequence}` to the client. Clients use that sequence to know when their own
   subscription has caught up with the command.

---

## 3. Persistence: event log, projections, receipts, outbox

The database is `~/.t3/userdata/statev2.sqlite` (`apps/server/src/config.ts:154`), in WAL mode.
There are 119 migrations (`apps/server/src/persistence/Migrations.ts:80-200`). Migration 055 created
the whole v2 schema (`Migrations/055_OrchestrationV2.ts`), and the ones after it add indexes and
columns. The DDL below is the **live schema** as dumped from a scratch copy at migration 119. A
Rust server that shares a database with T3 Code would also have to honour the
`effect_sql_migrations` table and the rule that a migration id is never skipped
(`Migrations.ts:236-262`). **Recommendation:** use your own database file, and reuse this schema
only as a guide.

### 3.1 Event log (shared with projects)

```sql
CREATE TABLE orchestration_events (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,   -- the global cursor clients see
  event_id TEXT NOT NULL UNIQUE,
  aggregate_kind TEXT NOT NULL,                 -- 'thread' | 'project'
  stream_id TEXT NOT NULL,                      -- thread id or project id
  stream_version INTEGER NOT NULL,              -- MAX(stream_version)+1 per stream, from 0
  event_type TEXT NOT NULL,
  occurred_at TEXT NOT NULL,
  command_id TEXT,
  causation_event_id TEXT,
  correlation_id TEXT,                          -- = command_id for v2 events
  actor_kind TEXT NOT NULL,                     -- 'server' | 'provider' (provider when rawEventId set)
  payload_json TEXT NOT NULL,                   -- event.payload, JSON encoded
  metadata_json TEXT NOT NULL,                  -- {runId?, nodeId?, driver?, providerInstanceId?, rawEventId?}
  application_event_version INTEGER NOT NULL DEFAULT 1   -- 2 = orchestration v2
);
CREATE UNIQUE INDEX idx_orch_events_stream_version ON orchestration_events(aggregate_kind, stream_id, stream_version);
-- plus partial indexes on (sequence) and (stream_id, sequence) WHERE application_event_version = 2 AND aggregate_kind = 'thread'
```

v2 events are written by `appendAgentEvents`
(`apps/server/src/persistence/OrchestrationEventStore.ts:457-556`, metadata at `:201-211`). An
optimisation reuses repeated subagent prompts: a payload can store `prompt: ""` plus
`promptSequence: <seq>`, pointing at an earlier row that holds the full prompt (`:463-482`).
Readers must reverse this; Rust can simply not do it. The old `orchestration_v2_events` table still
exists but is empty, because migration 055 moved its rows into `orchestration_events`
(`Migrations/OrchestrationV2/ApplicationEventSource.ts:36-123`).

**Retention and pruning** (`apps/server/src/orchestration-v2/ProjectionMaintenance.ts`):
- At least one day of events is always kept (`RETAINED_EVENT_HISTORY`, `:55`). Each pass records
  a mark (`event-log-prune-mark` = head sequence). Once a mark is a day old, the next pass prunes
  through `min(mark, projected)` (`:536-575`).
- Before deleting anything, the pass publishes `event-log-pruned-through` in
  `orchestration_v2_projection_metadata`, so a client resuming below that point is sent a
  snapshot instead (`:566-570`).
- Some rows are never pruned (`:157-176`): v1 events, `thread.created`, `run.updated` rows with
  `status = running`, the newest row of each stream (it keeps `stream_version` and the high-water
  mark), and rows a later row borrows a prompt from.
- Deleted threads are purged: their content tables are emptied and the thread row becomes a
  "Deleted thread" tombstone (`:294-528`).
- Receipts are kept for idempotency (`:537`).

### 3.2 Command receipts

```sql
CREATE TABLE orchestration_command_receipts (
  command_id TEXT PRIMARY KEY,
  aggregate_kind TEXT NOT NULL,        -- 'thread' | 'project'
  aggregate_id TEXT NOT NULL,          -- thread id / project id
  accepted_at TEXT NOT NULL,
  result_sequence INTEGER NOT NULL,    -- last sequence of the command's events (or thread head if none)
  status TEXT NOT NULL,                -- 'accepted' | 'rejected'
  error TEXT,
  command_type TEXT NOT NULL DEFAULT 'legacy'
);
```

The v2 store wraps this table (`apps/server/src/orchestration-v2/CommandReceiptStore.ts:40-200`).
`orchestration_v2_command_receipts` is legacy and empty.

### 3.3 Projections (read models)

Every table has `payload_json`, the full entity JSON, which is what reads decode. The other
columns exist only for indexing and filtering. Writes are `INSERT … ON CONFLICT(pk) DO UPDATE`.

```sql
CREATE TABLE orchestration_v2_projection_threads (
  thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
  default_provider TEXT NOT NULL, runtime_mode TEXT NOT NULL, interaction_mode TEXT NOT NULL,
  active_provider_thread_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL,
  provider_instance_id TEXT, fork_run_ids_json TEXT);
CREATE TABLE orchestration_v2_projection_runs (
  run_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL, provider TEXT NOT NULL,
  provider_thread_id TEXT, status TEXT NOT NULL, requested_at TEXT NOT NULL, completed_at TEXT,
  payload_json TEXT NOT NULL, provider_instance_id TEXT);
  -- UNIQUE (thread_id, ordinal); recovery idx WHERE status IN ('queued','preparing','starting','running','waiting')
CREATE TABLE orchestration_v2_projection_run_attempts (
  attempt_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL, attempt_ordinal INTEGER NOT NULL,
  root_node_id TEXT NOT NULL, provider TEXT NOT NULL, provider_thread_id TEXT NOT NULL, provider_turn_id TEXT,
  status TEXT NOT NULL, payload_json TEXT NOT NULL, provider_instance_id TEXT);  -- UNIQUE (run_id, attempt_ordinal)
CREATE TABLE orchestration_v2_projection_nodes (
  node_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, parent_node_id TEXT, root_node_id TEXT NOT NULL,
  kind TEXT NOT NULL, status TEXT NOT NULL, provider_thread_id TEXT, provider_turn_id TEXT,
  runtime_request_id TEXT, checkpoint_scope_id TEXT, started_at TEXT, completed_at TEXT, payload_json TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_subagents (
  subagent_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, parent_node_id TEXT NOT NULL,
  provider TEXT NOT NULL, provider_thread_id TEXT, child_thread_id TEXT, origin TEXT NOT NULL, status TEXT NOT NULL,
  started_at TEXT, completed_at TEXT, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL,
  driver TEXT, provider_instance_id TEXT, completion_delivery_state TEXT);
CREATE TABLE orchestration_v2_projection_provider_sessions (
  provider_session_id TEXT PRIMARY KEY, thread_id TEXT, provider TEXT NOT NULL, status TEXT NOT NULL,
  model TEXT, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL, driver TEXT, provider_instance_id TEXT);
CREATE TABLE orchestration_v2_projection_provider_session_bindings (   -- a session may serve several threads
  provider_session_id TEXT NOT NULL, thread_id TEXT NOT NULL, PRIMARY KEY (provider_session_id, thread_id));
CREATE TABLE orchestration_v2_projection_provider_threads (
  provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, owner_node_id TEXT, provider TEXT NOT NULL,
  provider_session_id TEXT, status TEXT NOT NULL, first_run_ordinal INTEGER, last_run_ordinal INTEGER,
  updated_at TEXT NOT NULL, payload_json TEXT NOT NULL, driver TEXT, provider_instance_id TEXT);
CREATE TABLE orchestration_v2_projection_provider_turns (
  provider_turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, provider_thread_id TEXT NOT NULL, node_id TEXT NOT NULL,
  run_attempt_id TEXT, ordinal INTEGER NOT NULL, status TEXT NOT NULL, started_at TEXT, completed_at TEXT,
  payload_json TEXT NOT NULL);  -- UNIQUE (provider_thread_id, ordinal)
CREATE TABLE orchestration_v2_projection_runtime_requests (
  runtime_request_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, node_id TEXT NOT NULL, provider_turn_id TEXT,
  kind TEXT NOT NULL, status TEXT NOT NULL, created_at TEXT NOT NULL, resolved_at TEXT, payload_json TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_messages (
  message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, node_id TEXT, role TEXT NOT NULL,
  streaming INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL,
  search_text TEXT);
CREATE TABLE orchestration_v2_projection_plans (
  plan_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, node_id TEXT NOT NULL, kind TEXT NOT NULL,
  status TEXT NOT NULL, payload_json TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_turn_items (
  turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, node_id TEXT, provider_thread_id TEXT,
  provider_turn_id TEXT, parent_item_id TEXT, ordinal INTEGER NOT NULL, type TEXT NOT NULL, status TEXT NOT NULL,
  updated_at TEXT NOT NULL, payload_json TEXT NOT NULL, inline_work_output INTEGER NOT NULL DEFAULT 0);
  -- idx (thread_id, ordinal, turn_item_id); many partial idx by type/status (migrations 060-100)
CREATE TABLE orchestration_v2_turn_item_positions (
  thread_id TEXT NOT NULL, turn_item_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
  PRIMARY KEY (thread_id, turn_item_id), UNIQUE (thread_id, ordinal));
CREATE TABLE orchestration_v2_projection_turn_item_counts (
  thread_id TEXT NOT NULL, run_key TEXT NOT NULL, item_count INTEGER NOT NULL, PRIMARY KEY (thread_id, run_key)) WITHOUT ROWID;
CREATE TABLE orchestration_v2_projection_thread_item_counts (
  thread_id TEXT PRIMARY KEY, item_count INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE orchestration_v2_projection_checkpoint_scopes (
  scope_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, node_id TEXT NOT NULL, parent_scope_id TEXT,
  provider_thread_id TEXT, kind TEXT NOT NULL, ordinal_within_parent INTEGER NOT NULL,
  advances_app_run_count INTEGER NOT NULL, created_at TEXT NOT NULL, payload_json TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_checkpoints (
  checkpoint_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, scope_id TEXT NOT NULL, run_id TEXT, node_id TEXT NOT NULL,
  parent_checkpoint_id TEXT, ordinal_within_scope INTEGER NOT NULL, app_run_ordinal INTEGER, status TEXT NOT NULL,
  captured_at TEXT NOT NULL, payload_json TEXT NOT NULL);  -- UNIQUE (scope_id, ordinal_within_scope)
CREATE TABLE orchestration_v2_projection_context_handoffs (
  context_handoff_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, target_run_id TEXT NOT NULL,
  to_provider_thread_id TEXT NOT NULL, strategy TEXT NOT NULL, status TEXT NOT NULL, updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL);
CREATE TABLE orchestration_v2_projection_context_transfers (
  context_transfer_id TEXT PRIMARY KEY, source_thread_id TEXT NOT NULL, target_thread_id TEXT NOT NULL,
  target_run_id TEXT, type TEXT NOT NULL, status TEXT NOT NULL, source_provider TEXT, target_provider TEXT,
  updated_at TEXT NOT NULL, payload_json TEXT NOT NULL, source_provider_instance_id TEXT, target_provider_instance_id TEXT);
CREATE TABLE orchestration_v2_projection_metadata (   -- rows: 'thread-projections', 'event-log-prune-mark', 'event-log-pruned-through'
  projection_name TEXT PRIMARY KEY, schema_version INTEGER NOT NULL, last_sequence INTEGER NOT NULL, updated_at TEXT NOT NULL);
CREATE VIRTUAL TABLE orchestration_v2_message_search USING fts5(
  text, content = '', contentless_delete = 1, tokenize = 'trigram remove_diacritics 1');  -- migration 069

CREATE TABLE projection_projects (
  project_id TEXT PRIMARY KEY, title TEXT NOT NULL, workspace_root TEXT NOT NULL, scripts_json TEXT NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL, deleted_at TEXT,
  default_model_selection_json TEXT, default_thread_env_mode TEXT, favicon_path TEXT,
  auto_pull INTEGER NOT NULL DEFAULT 0, project_icon_json TEXT, pinned_at TEXT, archived_at TEXT,
  has_custom_title INTEGER NOT NULL DEFAULT 0, tracked_folders_json TEXT NOT NULL DEFAULT '[]');
CREATE TABLE task_folders (   -- multi-repository worktree "task folders" (migration 105)
  root TEXT PRIMARY KEY, real_root TEXT NOT NULL, project_id TEXT NOT NULL, project_root TEXT NOT NULL,
  anchor TEXT NOT NULL, project_path TEXT NOT NULL, project_is_worktree INTEGER NOT NULL,
  repositories_json TEXT NOT NULL DEFAULT '[]', created_at TEXT NOT NULL);
```

Some legacy or unused tables still exist: `orchestration_v2_thread_launch_workflows`
(`Migrations/OrchestrationV2/ThreadLaunchWorkflows.ts:6`; no server code reads it now — **UNVERIFIED** that it
is fully dead), `orchestration_v2_legacy_imports` (the v1-to-v2 import),
`provider_session_runtime`, and the v1 `projection_threads`/`projection_thread_messages`/`projection_thread_sessions`
tables.

The projection schema version sent to clients is `ORCHESTRATION_V2_PROJECTION_SCHEMA_VERSION = 2`
(`ProjectionStore.ts:949`); it appears as `schemaVersion` in shell snapshots.

### 3.4 Effect outbox and worker

```sql
CREATE TABLE orchestration_v2_effect_outbox (
  effect_id TEXT PRIMARY KEY,              -- deterministic, e.g. effect:checkpoint.capture:<runId>
  command_id TEXT NOT NULL, thread_id TEXT NOT NULL, effect_type TEXT NOT NULL, payload_json TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','running','succeeded','failed','cancelled')),
  attempt_count INTEGER NOT NULL DEFAULT 0, available_at TEXT NOT NULL,
  lease_owner TEXT, lease_expires_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  completed_at TEXT, last_error TEXT);
CREATE INDEX orchestration_v2_effect_outbox_claim_idx ON orchestration_v2_effect_outbox(status, available_at, lease_expires_at, created_at);
CREATE INDEX orchestration_v2_effect_outbox_thread_status_idx ON orchestration_v2_effect_outbox(thread_id, status, effect_type);
```

Effect request types (`apps/server/src/orchestration-v2/EffectOutbox.ts:36-148`):
`provider-runtime.continue`, `provider-session.detach`, `provider-session.apply-model-selection`,
`provider-session.apply-thread-title`, `provider-turn.start {runId}`,
`provider-turn.interrupt {providerSessionId, providerThreadId, providerTurnId, subagent?}`,
`provider-turn.steer {…, messageId, modelSelection?}`,
`provider-turn.restart {…, interruptedAttemptId, runId, sessionTransition?}`,
`runtime-request.respond {providerSessionId, requestId, decision?, feedback?, answers?}`,
`provider-thread.rollback {restoreFiles?, providerThreadId, checkpointId, scopeId}`,
`checkpoint.capture {runId, scopeId}`, `scheduled-tasks.cleanup`, `terminal.cleanup`,
`preview.cleanup`, `attachment.cleanup {attachmentIds, skipReferenced?}`,
`thread-content.purge`, `thread-title.generate {kind: initial{messageId} | regenerate}` and
`delegated-tasks.stop {reason?}`.

Worker semantics:
- **Per-thread FIFO lane.** An effect can be claimed only when no older pending effect and no
  running effect exists on the same thread. `thread-title.generate` runs on its own lane, and at
  most `concurrency - 1` title generations run at once (`EffectOutbox.ts:349-399`, claim at
  `:589-640`). Retry backoff blocks the lane deliberately, so a turn cannot overtake a pending
  rollback.
- **Concurrency.** 4 workers by default (`EffectWorker.ts:1093`). A queue wakes them when an
  effect is enqueued, and a liveness poll catches anything missed.
- **Retry.** At most 5 attempts (`EffectWorker.ts:852`). The delay is
  `min(30s, 100ms * 2^(attempt-1))` (`:1035`). After that the effect becomes `failed`.
- **Restart reconciliation.** Some effects are *replay-safe after process loss* and are requeued
  on startup: continue, detach, rollback, capture, cleanups, title and delegated stop. The
  *process-bound* ones are cancelled instead, because their live provider process is gone: model
  or title apply, turn start, interrupt, steer, restart and respond
  (`EffectOutbox.ts:150-171`).
- Settled rows are kept for 7 days and pruned hourly (`EffectOutbox.ts:184`, `:811`).

---

## 4. Client streams: shell snapshot vs thread detail

### 4.1 Shell (`orchestration.subscribeShell`): the sidebar and thread list

Input (`orchestrationV2.ts:4229`): `afterSequence?`, `httpSnapshotFallback?: true`,
`knownProjectIdentities?`, `requestCompletionMarker?`, `omitIdleSubagents?` and `omitOlderSettled?`.

Stream items (`ShellStreamItem`, `:2603`):
- `{kind:"snapshot", snapshot: {schemaVersion, snapshotSequence, threads: ThreadShell[],
  archivedThreads: ThreadShell[], projects: ProjectShell[], olderSettled?}, resolvedRepositoryIdentityRoots?}`.
  A second, "enrichment" snapshot can follow. It has empty thread lists and only the projects
  whose repository identity has since resolved (`ShellStream.ts:714-740`).
- `{kind:"synchronized"}`: sent once after the initial items, when `requestCompletionMarker` is set.
- `{kind:"snapshot-required"}`: sent instead of a socket snapshot when `httpSnapshotFallback` is set
  and the cursor can't be replayed. The client then fetches the gzip HTTP snapshot, which has a
  `resumeFrom` query (`apps/server/src/orchestration-v2/http.ts:112-117`) and can answer
  `{resumable:true}` (`:2598`).
- `{kind:"project.updated", sequence, project}` and `{kind:"project.removed", sequence, projectId}`.
- `{kind:"thread.updated", sequence, location:"active", thread}` and
  `{kind:"thread.removed", sequence, location:"active", threadId}`.

How the server builds deltas (`apps/server/src/ws.ts:1167-1360`; helpers in `ShellStream.ts`):
- It tails the shared committed-event PubSub, keeping only the thread id and sequence of each
  event (`toShellApplicationEvent`, `:564`).
- It groups events in windows of 512 items or 50 ms and coalesces them per aggregate.
- For each touched thread it **re-reads the whole `ThreadShell`** from the projection and emits
  `thread.updated`. If the thread is now archived or gone, it emits `thread.removed`
  (`shellStreamItemFromThreadShell`, `:791-821`).
- It drops an unchanged shell sent within the last 5 s, so a skipped delta can't leave a resume
  cursor stuck behind (`:751-789`).
- Transcript events of subagent children (`node.updated`, `turn-item.updated`,
  `provider-turn.updated`, `message.updated`) are filtered out of the shell stream, except for
  turn items that change whether the user is waiting (`:534-562`).
- Resume from `afterSequence` replays when all of these hold: the gap is at most 1,000 events, the
  cursor is at or above `prunedThrough`, and the stored payloads are at most 8 MiB
  (`canResumeShellFrom`, `ShellStream.ts:45-80`). Otherwise the server sends a snapshot. A cursor
  equal to the head always resumes.
- `omitOlderSettled` leaves out settled top-level threads beyond the newest 25 and counts them
  per project in `olderSettled` (`:199`; `isOlderSettledThreadShell`, `orchestrationV2.ts:2538`).
  `omitIdleSubagents` leaves out idle subagent children. Clients fetch either set on demand with
  `getOlderSettledThreads` or `getThreadFamily`.

### 4.2 Thread detail (`orchestration.subscribeThread`): an open thread

Input (`orchestrationV2.ts:4350`): `threadId`, `afterSequence?`, `requestCompletionMarker?`, and
the opt-in wire compressions `acceptBoundedSnapshot`, `acceptDeferredWork`,
`acceptCompactTurnItems`, `acceptDedupedBodies` and `acceptCompactIds`.

Stream items (`ThreadStreamItem`, `:4463`):
- `{kind:"snapshot", snapshotSequence, projection: ThreadProjection, historyCursor?, hasMoreHistory?,
  latestLocalTurnOrdinal?, turnItemsOmitLocalVisible?, idTable?}`.
  `ThreadProjection` (`:2355`) is `{thread, runs, attempts, nodes, subagents, providerSessions,
  providerThreads, providerTurns, runtimeRequests, messages, plans, turnItems, checkpointScopes,
  checkpoints, contextHandoffs, contextTransfers, visibleTurnItems, updatedAt}`.
- `{kind:"synchronized"}`.
- `{kind:"event", sequence, event: DomainEvent}`: the client applies it with the same upsert
  reducer the server's projection uses. The server's in-memory reducer is `applyToProjection`
  (`ProjectionStore.ts:1052`)
  (**UNVERIFIED**: whether the client imports it from `packages/shared`).

The server logic (`ws.ts:930-1165`; budgets in `apps/server/src/orchestration-v2/ThreadStream.ts`):
1. Without `afterSequence`: send a snapshot, then live events from `snapshotSequence`.
2. With `afterSequence`:
   - If the cursor is past the thread's high-water mark, or is below it and below
     `prunedThrough`: send a snapshot.
   - Otherwise measure the replay. More than 128 events or more than 1 MiB of raw payload means a
     snapshot (`ThreadStream.ts:18-23`). So does a replay containing `thread.created` for a thread
     that still exists (it was recreated).
   - Otherwise load events `(afterSequence, highWater]`, check `prunedThrough` again (a prune may
     have run during the read), start at the last `thread.deleted` if there is one, coalesce
     consecutive `*.updated` events of the same entity, and apply the byte budget again
     (`decideThreadResume`, `ThreadStream.ts:100`).
   - Then send the replay events, the `synchronized` marker, and live events from `highWater`.
3. The server subscribes **before** reading persisted events, so the live tail can overlap the
   replay. **Clients drop duplicate sequences.**

**Wire slimming.** `projectThreadProjectionForWire` and `projectDomainEventForWire`
(`apps/server/src/orchestration-v2/WireProjection.ts`) leave large command and tool output out,
setting `outputOmitted: true`; clients fetch it with `getTurnItem`. Checkpoint file lists are
capped on the wire, with `filesTotal` giving the real totals. Three more compressions are opt-in:
- Bounded snapshots: a window of recent user turns plus `historyCursor` for paging
  (`threadHistoryPaging.ts`).
- `*Omitted` body dedupe (`DedupedBodyMarker`, `orchestrationV2.ts:1002-1008`).
- An id table: `id`/`*Id`/`*Ids` values are replaced by indexes into a per-response `ids` array
  (`packages/contracts/src/orchestrationV2IdTable.ts:4-8`).

**MVP:** support none of the opt-ins and send full snapshots. Every opt-in is
client-advertised, so a server that ignores them stays compatible.
**UNVERIFIED:** that the mobile app copes with a non-bounded snapshot on very long threads.

---

## 5. Worktrees and checkpoints

### 5.1 Getting a worktree: `orchestration.launchThread`

The input (`orchestrationV2.ts:4186`) takes `workspaceStrategy` (`:785`):
- `{type:"root", branch?}`: work in the project checkout, optionally switching to `branch`.
- `{type:"existing_worktree", worktreePath, branch?}`.
- `{type:"worktree", baseRef, branch?, startFromOrigin?, repositories?}`: create a new worktree.

Kiln checks an explicit new-worktree branch before creating the thread or workspace, including
launches without an initial message. Accepted command replays, reused threads and scratch projects
bypass this check. Git validates the literal local branch name. An existing local branch or a
parent/child ref conflict is refused with the T3 project and branch message in
`OrchestrationV2ThreadLaunchError {commandId, projectId, message}`. When `core.ignorecase` is
enabled, the comparison ignores case. Temporary-looking names still skip the nesting check,
so provisioning can flatten them. If Git cannot inspect the repository, provisioning reports the
failure. A branch won by a concurrent creator can still fail workspace preparation.

Kiln's desktop draft offers **Branch name (auto)** for a new worktree in a Git project. It trims
ASCII whitespace and replaces each internal run with a dash before sending the optional `branch`.
The explicit branch supplies the worktree folder name (or the worktrunk template input) and keeps
the chosen base, including **Start from origin**. Names that match the temporary naming convention
can still be renamed from the first message.

The flow in `apps/server/src/orchestration-v2/ThreadLaunchService.ts`:
1. Dispatch `thread.create` with `initialMessage.workspaceStrategy` (`:1462`). The first run is
   created as **`preparing`**, with a running "workspace preparation" turn item; the
   `defer_start` path is in §2.5.
2. Choose a branch (`:703-723`). If none was requested, generate a temporary `t3/<8 hex>`
   (`buildTemporaryWorktreeBranchName`, `packages/shared/src/git.ts:110-118`; prefix `t3`, `:14`).
   With the `static` naming setting it becomes `<prefix>/<hex>` (`formatGeneratedBranchName`, `:40`).
   An LLM branch name is generated in parallel from the first message, and the temporary branch is
   renamed once the worktree exists (`:1016-1070`; temporary names are recognised by
   `isTemporaryWorktreeBranch`, `git.ts:128`). In the default `static` mode the model returns only
   a 2-6 word fragment and `formatGeneratedBranchName` makes it `<prefix>/<sanitizeBranchFragment>`
   (fragment at most 64 chars, `update` if empty), so `t3/fix-login-bug`; `renameBranch`
   (`GitVcsDriverCore.ts:7516`) then takes a free variant (`-1`…`-100`, flattened to `t3-…` when a
   plain `t3` branch exists). `delegate_task` with `isolation:"worktree"` passes only a `baseRef`,
   so its child gets the same temporary branch, named from the task prompt (not the title).
   **Kiln:** the prefix is ours, `kiln/<8 hex>`, or `worktreeBranchPrefix` from
   `<home>/settings.json` (`kiln-server/src/server_settings.rs`; never sent to clients). T3's
   `t3/<hex>`, `t3-<hex>` and `t3code…` names stay recognised as temporary whatever the prefix.
   **Kiln:** the branch is named by the title model (`textGenerationModelSelection`, same
   fallbacks; `kiln-server/src/branch_names.rs`), with T3's `static` prompt and cleaning. The
   request starts with preparation and is given 20 s; on failure or timeout the fragment is the
   message's first five words. Interrupting the run stops the request. The worktree folder keeps
   the temporary name. Not ported: the branch naming settings, and T3's renaming of a temporary
   branch when launching into an existing worktree.
   **Kiln:** with `"worktreeManager": "worktrunk"` in `<home>/settings.json`, step 3's
   `git branch` + `git worktree add` becomes `wt switch --create <branch> --base <startRef> --no-cd
   --format json` (`kiln-git/src/worktrunk.rs`): worktrunk's `worktree-path` template picks the
   path (not `worktreesDir`) and its `pre-start` hooks run before the call returns; a failing hook
   fails the step, and the worktree and branch it left are removed. Branch naming, the
   `startFromOrigin` fetch and the base-branch record are unchanged. `vcs.createWorktree` with an
   existing branch uses `wt switch <branch>`; every removal (`vcs.removeWorktree` and the cleanup
   of abandoned worktrees) uses `wt remove --foreground --no-delete-branch [--force]` while the
   folder exists, git's prune when it does not. `--yes` is never passed, so unapproved project hooks
   fail with worktrunk's message. For a thread (launch, deferred preparation, `t3_worktree_handoff`
   and the cleanup of their worktrees), `wt` runs in the thread's terminal `worktrunk`
   (`kiln-server/src/worktrunk_terminal.rs`): the user's shell, started as any terminal (its rc
   files load, so hooks get `nvm`, registry tokens and the like that a GUI-started server lacks),
   with `command wt … > <tmp> < /dev/null; exit $?` typed in. The JSON result comes from the file,
   the exit code from the terminal's exit, and a failure reports the terminal's last lines; the
   terminal stays on the thread. `vcs.createWorktree` / `vcs.removeWorktree` have no thread and run
   `wt` as a child of the server. Unlike `worktreeBranchPrefix`, `worktreeManager` is reported in
   `config.settings` and patchable with `server.updateSettings` (`"git"` / `"worktrunk"` only), so
   Kiln's Settings → Threads → Worktrees can switch it.
3. Dispatch `prepared-run.progress {phase:"worktree"}`. With `startFromOrigin`, fetch the base from
   its remote first. Then create the worktree (`:886`):
   - First `git branch <newRef> <startRef>`, then `git worktree add [--lock --reason t3-create-<uuid>] -- <path> <newRef>`
     (`apps/server/src/vcs/GitVcsDriverCore.ts:6600-6760`). `t3.json` can also request sparse
     checkout and submodule initialisation.
   - **Path:** `<worktreesDir>/<repoName>/<branch with "/"→"-", at most 23 bytes>-<sha256(gitCommonDir + "\0" + branch)[0:16] hex>`,
     with `-2`, `-3`, … appended if the folder exists (`GitVcsDriverCore.ts:6635-6668`).
     `worktreesDir` defaults to `~/.t3/worktrees` (`apps/server/src/config.ts:166`) and can be
     overridden in settings (`apps/server/src/worktreesDirectory.ts:12`). This worktree is an
     example: `~/.t3/worktrees/t3-rust/t3-0e8b3946-0a0948fb629ddc05`.
   - Multi-repository projects use "task folders" instead (`workspace/TaskFolders.ts`, the
     `task_folders` table). **Defer.**
4. Dispatch `thread.metadata.update {branch, worktreePath}` (`:967`). This binds the worktree.
5. Dispatch `prepared-run.progress {phase:"setup"}`, then run the **setup script**: the first
   project script with `runOnWorktreeCreate` (`packages/shared/src/projectScripts.ts:55`).
   - It runs in a managed terminal with id `setup-<scriptId>`, cwd = the worktree, and env
     `T3CODE_PROJECT_ROOT`, `T3CODE_WORKTREE_PATH` (`projectScripts.ts:40-53`;
     `apps/server/src/project/ProjectSetupScriptRunner.ts:495-560`).
   - With `async` (the default) the agent starts while the script runs. With `async:false` the
     launch waits, and a non-zero exit fails it (`ThreadLaunchService.ts:1111-1190`).
   - It is skipped when the project's command policy is `agent-below-full-access`.
6. Dispatch `prepared-run.release` (`:1196`): the run moves to `starting` and the effect
   `provider-turn.start` is enqueued. On error, dispatch `prepared-run.fail` (`:1323`) and remove
   any worktree that was created (`:1238`).

`WorktreeSetupTracker` (`apps/server/src/project/WorktreeSetupTracker.ts`) streams the setup
stages (`fetch`, `checkout`, `submodules`, `setup-script`, `agent`) to clients, outside the event
log.

**`t3.json`** sits at the repository root (`packages/contracts/src/t3ProjectFile.ts:8`, schema
`:79`). Its fields are `iconPath`, `defaultThreadEnvMode`, `worktreeSubmodules`
(`recursive`, `top-level` or `none`), `ignoreRepositories`, `worktreeLayout {create, remove?}`
(custom commands to create and remove worktrees), `worktreeSparsePatternsPath`, and `scripts[]`
(the same flags as `ProjectScript`). Settings that are backed by the project file resolve in this
order: project override, then environment setting, then `t3.json`, then the built-in default
(`:158-175`). The loader never fails; an invalid file is logged and treated as absent
(`apps/server/src/project/T3ProjectFileLoader.ts:51-88`).

### 5.2 Handoff and cleanup

- **Handoff:** the MCP tool `t3_worktree_handoff` moves the *current* thread into a new worktree
  on a new branch. It runs the setup script by default, ends the live provider session, and can
  queue a `continuationPrompt`. It fails if the thread already has a worktree
  (`apps/server/src/mcp/toolkits/worktree/tools.ts:28-43`). Underneath it uses
  `thread.metadata.update` with `expectedWorktreePath: null` and a `continuation` (**UNVERIFIED**:
  traced through the schema, not through `WorktreeMcpService`).
- **Cleanup:** deleting a thread never removes its worktree directly; a failed delete effect is
  even kept so the worktree can be recovered (`EffectOutbox.ts:183`). A background storage-cleanup
  pass removes worktrees according to `WorktreeCleanupRules {worktreeAfterDays,
  worktreeSettledAfterDays, worktreeOnMerge, worktreeOnDelete, worktreeUnchanged}`
  (`packages/contracts/src/settings.ts:1189`; `apps/server/src/storageCleanup.ts:129-330`), using
  `git worktree remove` (`vcs/worktreeRemoval.ts`). A worktree shared by a chain of subagents or
  side chats belongs to the root of that chain.
- **Removal and build output.** T3 removes a linked worktree itself
  (`vcs/worktreeRemoval.ts` `removeLinkedWorktree`): it mirrors Git's checks (registered worktree,
  lock file, and without `force` no submodules and an empty
  `git -c status.showUntrackedFiles=normal status --porcelain --ignore-submodules=none`), deletes
  every entry but `.git`, then `.git`, then runs `git --git-dir=<common> worktree remove [--force]`
  to drop the metadata. Git's status omits ignored files, so an ignored `target/` never blocks a
  plain removal and is deleted with the folder; an untracked one needs `--force`. Storage cleanup
  (`storageCleanup.ts:965-977`) only keeps a worktree for ignored files when
  `worktreeKeepWhen` is `any-local-files` (`node_modules/` excepted). **Kiln:** `remove_worktree`
  runs `git worktree remove [--force]` directly, with the same outcome for `target/`
  (`kiln-git/tests/worktree.rs`); Kiln has no storage-cleanup pass yet.
- **Settle scripts:** a project script with `runOnSettle` runs when a thread settles (by hand,
  auto-settle or settle-on-merge: all `thread.settled`). Settling first closes the thread's
  terminals opened with `stopOnSettle` (`terminals.closeOnSettle`, `terminal/Manager.ts:4244`;
  a session's flag defaults to `false` and a later open that names it replaces it). The script
  gets a terminal id `settle-<scriptId>-<8 hex>` (`ProjectSetupScriptRunner.ts:505-509`: the
  *script's* id, fresh per settle). It runs only in the thread's own worktree
  (`ThreadSettlementService.ts` `runSettleScript` / `cleanUpSettledThread`): a thread with
  `worktreePath: null` (the main checkout) skips it, as does a child (subagent, fork, side chat)
  whose parent has the same `worktreePath`, a thread no longer settled or deleted by the time its
  turn comes, a worktree that no longer exists (logged when the project has a settle script), and
  a settlement whose script already ran (keyed on `settledAt`: a repeated `thread.settled` with
  the same `settledAt` does not run it again). One settle script runs at a time server-wide
  (`Semaphore(1)`); the wait for one is bounded by `SETTLE_SCRIPT_SLOT_TIMEOUT` (5 minutes,
  `ThreadSettlementService.ts:59`), after which the script keeps running but the next may start.
  This is where a project puts its own build cleanup (this repository's `t3.json`: `cargo
  clean`). **Kiln:** `kiln-server/src/settle_scripts.rs` (SETTLE1). Scripts run as Kiln's setup
  scripts do, as a child process (`kiln_git::scripts::run_project_script`) in the worktree with
  `T3CODE_PROJECT_ROOT` / `T3CODE_WORKTREE_PATH`, not in a PTY terminal; the terminal id only
  labels the run in logs. The scripts are the project's own, else `t3.json`'s (Kiln ids them `t3-json-<n>`). A script that could not start (T3: `runForThread` failed) does not count as the settlement's run, so a re-emitted `thread.settled` with the same `settledAt` tries again. The slot is a FIFO
  queue with one runner, so scripts run in settlement order. A thread whose `worktreePath`
  changed between settling and its turn is skipped (T3 reads the path only once the slot is held and would run in the new one; the ticket asked for the skip). The terminal manager keeps `stopOnSettle`
  per session and closes those on settle. Not yet: T3's `closeIdle` on settle (closing idle
  shells, needs a subprocess inspector) and `PendingSettleScripts` (storage cleanup keeping a
  queued script's worktree; Kiln has no storage cleanup).

### 5.3 Checkpoints: hidden git refs

- **Scopes** (`OrchestrationV2CheckpointScope`, `orchestrationV2.ts:1088`). Each run gets a
  `root_run` scope with `cwd` = the worktree or project root (`checkpointService.prepareRootRunScope`,
  `Orchestrator.ts:8810-8827`). Other kinds are `subagent`, `tool`, `provider_thread` and `manual`.
  A tracked extra repository gets a `manual` scope with `repositoryPath`.
- **Ref naming:**
  `refs/t3/orchestration-v2/checkpoints/<base64url(hex(sha256(scopeId))[0:32])>/ordinal/<ordinalWithinScope>`
  (`apps/server/src/orchestration-v2/CheckpointService.ts:37`, `:287-299`). Ordinal `n-1` is the
  **baseline** taken before run `n`; ordinal `n` is captured after the turn. The baseline must
  finish within a short budget, or the turn starts without one (`CheckpointService.ts:39`).
- **Capture** (`apps/server/src/vcs/GitVcsDriver.ts:1275-2110`) never touches the user's index or
  HEAD:
  1. Use a scratch index file (`GIT_INDEX_FILE`), with `core.fsmonitor=false`,
     `core.splitIndex=false`, and so on.
  2. `read-tree HEAD`, then `add -A` (with exclusions for nested scopes), then `write-tree`.
  3. `commit-tree <tree> -p HEAD [-p <turnStart>] -m …`, authored as `t3code@users.noreply.github.com`
     (`:1214`).
  4. `update-ref <checkpointRef> <commit>` (`:2105`).

  When the folder is clean at HEAD, the cheaper path snapshots straight from HEAD
  (`resolveCleanHead`, `:2174`). Once the capture is recorded, the server emits
  `checkpoint.captured` (`Checkpoint {ref, status: ready|missing|error|stale, files[{path, kind,
  additions, deletions}], filesTotal?, appRunOrdinal, ordinalWithinScope, parentCheckpointId}`,
  `orchestrationV2.ts:1636`), a `checkpoint` turn item, and `run.updated` with `checkpointId`.
  Capture runs as the effect `checkpoint.capture`, enqueued at run end for `completed`,
  `interrupted` and `cancelled` runs (`RunExecutionService.ts:886-905`).
- **Diff:** `git diff --patch|--numstat -z --no-color --no-ext-diff --no-textconv --submodule=short
  [--ignore-all-space] <from>^{commit} <to>^{commit}` (`GitVcsDriver.ts:2530-2560`). `getTurnDiff`
  and `getFullThreadDiff` take turn-count ranges (`fromTurnCount`/`toTurnCount`) and return the
  patch, with one entry per tracked repository (`packages/contracts/src/checkpointDiff.ts:10-66`;
  `apps/server/src/checkpointing/CheckpointDiffQuery.ts`).
- **Revert** (`checkpoint.rollback`):
  1. The decide step (`Orchestrator.ts:14924-15160`) validates the request. The checkpoint must be
     `ready`, except that `error` or `missing` is allowed when `restoreFiles:false`. The workspace
     must not be shared with another live thread (`CheckpointRestoreSafety.ts`). The target turn
     must exist on the active provider thread.
  2. It then emits `thread.metadata-updated` with `rollbackRequestId` and
     `checkpoint.rollback-requested`, and enqueues `provider-thread.rollback`.
  3. The effect (`CheckpointRollbackService.ts`) rolls the provider conversation back natively and,
     unless `restoreFiles:false`, restores the files:
     `git restore --source <commit> --worktree --staged -- <scope>` then `git clean -fd -- <scope>`
     (`GitVcsDriver.ts:2327`, `:2415`).
  4. Every later run is marked `rolled_back`, with its root node too (`ProviderEventIngestor.ts:449-460`).
     Repository snapshots at the reused ordinals are discarded.
  5. On failure, the internal `checkpoint.rollback.fail` sets `thread.rollbackFailure`.

  The checkpoint a tracked repository restores to is `repositoryRewindCheckpoint`
  (`orchestrationV2.ts:1659`).

### 5.3a Checkpoints and revert as implemented (F4)

Checked against a real T3 server (`crates/kiln-server/tests/checkpoints_oracle.rs`, ignored; frames
in `fixtures/ws/oracle/checkpoints.json`). Screenshots: `img/checkpoints-*.png`.

**What the real server does** (and we now match):

- **Ids:** checkpoint id is `checkpoint:scope:<scope>:name:<ordinalWithinScope>` (`name:0`, `name:1`,
  not `ordinal-1`).
- **Baseline checkpoint:** before a run, if no *ready* checkpoint stands at ordinal `n-1`, a
  `checkpoint.captured` records one: `runId: null`, `appRunOrdinal: null`, `parentCheckpointId: null`,
  `files: []`, `nodeId` = the run's root node. The first run's is ordinal 0 (the thread start); after a
  rollback the run's baseline replaces the stale record at ordinal `n-1` (same id). Later runs reuse
  the previous run's own checkpoint as baseline. A folder that is not a repository records `missing`.
- **Turn counts are run ordinals** (`appRunOrdinal == run.ordinal`), so after a rewind they have gaps
  (turns 1, 3). `getTurnDiff(from,to)` uses the ready checkpoint at `ordinalWithinScope == to-1` as the
  baseline when `from == to-1`, else the ready checkpoint whose `appRunOrdinal == from`; `from == 0` uses
  ref ordinal 0. `ignoreWhitespace` defaults to **true**. Only `completed` runs with a `ready` or
  `missing` checkpoint count; `missing` gives an empty patch.
- **Diff errors** are `{_tag: "OrchestrationGetTurnDiffError" | "OrchestrationGetFullThreadDiffError",
  message: "Failed to load turn diff" | "Failed to load full thread diff", cause: {name, message}}`;
  `cause.name` is `CheckpointTurnRangeUnavailableError` (`... Turn diff range exceeds current turn
  count: requested 9, current 2.`) or `CheckpointRefUnavailableError` (`... Checkpoint ref is
  unavailable for turn 2.`). `from == to` is an empty diff.
- **`checkpoint.rollback`** emits `thread.metadata-updated` (`rollbackRequestId`, `rollbackFailure:
  null`, `rollbackUnrestored: null`) then `checkpoint.rollback-requested`. Dispatch errors are
  `OrchestrationV2DispatchCommandError {commandId, commandType, message, detail, cause}` with
  `Checkpoint <id> was not found.` and, if `restoreFiles != false` and the checkout is not isolated,
  `File restore requires an isolated worktree. This workspace may contain changes from another
  thread or a side chat. ...`. Once the effect lands: `provider-thread.updated`
  (`lastRunOrdinal` = target, `null` at 0; Claude's `nativeConversationHeadRef` = the kept turn's last
  assistant uuid, weak), later checkpoints `status: "stale"`, later runs and their root nodes
  `rolled_back`. Rolled-back runs' items leave `visibleTurnItems`. The next run gets the next ordinal.
- **File restore isolation:** the server resolves symlinks and requires the scope's checkout to
  match the thread's worktree. It checks for equal or nested paths in either direction against other
  non-deleted threads, including archived threads. The paths include their worktree (or project root),
  checkpoint scopes and non-stopped dedicated provider sessions. Idle side chats with no command,
  file or tool items and settled subagents in the restoring thread's lineage can be exempt.
  The server supplies the isolation decision to the domain and checks again immediately before
  restoring files. If the checkout has become shared, the effect records `rollbackFailure` and
  leaves files and conversation in place. `restoreFiles: false` still permits conversation rewind.
- **"Edit from here" (web):** each user message of a settled run offers a rewind to the checkpoint of
  the previous *visible* run (the thread-start baseline for the first). The confirmation has *Revert
  files too* (needs a ready checkpoint and a worktree), *Revert and keep changes* and *Cancel*; the
  message goes back to the composer. Hidden while a turn runs or the provider has
  `supportsConversationRollback: false`.

**What we do differently / not yet:**

- Claude is the only provider that advertises `canRollbackThread`: its rollback is `--resume <id>
  --resume-session-at <uuid>`, where the uuid is the last main-thread `assistant` frame's `uuid` of the
  kept turn (recorded as the provider turn's `nativeTurnRef`, and on every turn end as the thread's
  head). Verified with the real CLI (`live_claude.rs`). Turns recorded before this change have no
  cursor and cannot be rewound to. Codex and ACP/Antigravity report `false` (T3's ACP replays the kept
  history into a fresh session).
- File restore uses `kiln_git::checkpoint::restore_checkpoint` (`git restore --source` + `git clean -fd`)
  in the isolated checkout described above. Tracked repositories (`rollbackUnrestored`), task
  folders and the per-thread workspace lease remain deferred.
- Failures set `rollbackFailure {requestId, message}` immediately (no retries) with T3's generic
  message for git errors.
- Diffs are not truncated at `CHECKPOINT_DIFF_MAX_OUTPUT_BYTES` and git-imported files are not filtered.
- The store derives `visibleTurnItems` with the domain's rule (`kiln_domain::refresh_visible_turn_items`),
  and updates `thread.activeProviderThreadId` when a provider thread appears.

**Client (`kiln-app`):** `client::map::checkpoints` derives the turns with diffs and each user message's
rewind point; `ItemKind::TurnChanges` is the transcript card for a `checkpoint` turn item (files,
`+/-`, *View diff* opens the Changes panel on that turn); the diff panel's scope menu lists the
turns that exist. `Command::RevertToTurn` is `checkpoint.rollback`.

### 5.4 Changing provider (#49)

T3: `Orchestrator.ts` (`provider.switch`, `message.dispatch`), `ContextHandoffService.ts`,
`handoffBudget.ts`, `ContextHandoffDelivery.ts`, `ProviderTurnStartService.ts`. Kiln:
`kiln-domain/src/decide/switch.rs` (what is allowed and what is committed), `kiln-domain/src/handoff.rs`
(which runs, their text, the budget), `kiln-server/src/sessions.rs` (delivery), `kiln-server/src/wire.rs`
(what clients see). Real frames: `fixtures/ws/oracle/provider-switch.json`.

- **When.** `provider.switch` and `thread.model-selection.set` are refused while a run is active
  (`Thread <id> has an active turn. …`) or the old session still runs background work. A
  `message.dispatch` naming another instance switches by itself; during an active run it queues, and
  the queue holds while background work runs.
- **What is committed** (message path): `thread.provider-switched`, the target's
  `provider-thread.updated`, `context-transfer.created` (`provider_handoff`, `consumed`),
  `context-handoff.updated` (`ready`), the run and its nodes, the `handoff` turn item, the message,
  then `provider-session.detached` with a `provider-session.detach` effect.
- **What is handed over.** The runs the target has not seen: all of them
  (`full_thread_summary`) when it has no native conversation here, else those after its last delivered
  run (`delta_since_target_last_seen`). An imported conversation, whose rows belong to no run, comes
  before the first with the whole history. Items are kept whole or left out, never cut.
- **Delivery.** The text goes ahead of the next prompt (`<context>\n\nUser message:\n<text>`); the
  stored message is unchanged. A slash command goes alone and the following prompt carries the
  handoff. A refused prompt leaves the handoff owed. A handoff stays `ready` once delivered; the
  private `delivery` field says how far it got.
- **Private.** `history`, `delivery` and the summary text are stored but stripped from everything a
  client, a peer or an agent reads.
- **"Context handoff pending"** is a client computation, not a status: the picked instance differs
  from the last started run's, and the two do not share a `continuation.groupKey`
  (`client-runtime/src/handoff.ts`).
- **Different here:** one session per thread, so a busy old session holds the queue instead of living
  on beside the new one; the context window comes from the target's last reported token usage, else
  128,000; T3's `restart_and_resume` between instances that share a home, and Codex
  `thread/inject_items`, are not built.

---

## 6. Server-owned project scripts, settings and keybindings

- **Project scripts:** `ProjectScript {id, name, command, icon: play|test|lint|configure|build|debug,
  runOnWorktreeCreate, runOnSettle?, stopOnSettle?, async?, previewUrl?, autoOpenPreview?}`
  (`packages/contracts/src/project.ts:26-47`). They are stored in `projection_projects.scripts_json`
  and merged with the scripts from `t3.json`. Clients run them in terminals with the env from
  §5.1. Keybindings can target a script with the command `script.<id>.run`
  (`packages/contracts/src/keybindings.ts:123`).
- **Settings:** `~/.t3/userdata/settings.json` (`config.ts:163`), schema `ServerSettings` in
  `packages/contracts/src/settings.ts`. Read and written with the RPCs `server.getSettings` and
  `server.updateSettings` (`packages/contracts/src/rpc.ts:618-619`); changes reach clients through
  `subscribeServerConfig` (`rpc.ts:748`). Settings the orchestration code reads include
  `defaultThreadEnvMode`, `defaultModelSelection`, `worktreesDirectory`, branch naming, the
  `sidebarAutoSettle*` group (auto-settle after N days, on merge, keep pull requests;
  `ThreadSettlementService.ts:240-283`), `storageCleanup` and worktree cleanup, `idleCompaction`,
  and `projectSettingsOverrides[projectId]`.
- **Keybindings:** `~/.t3/userdata/keybindings.json` (`config.ts:162`), an array of
  `{key, command, when?}` with at most 256 entries (`keybindings.ts:8`, `:147-164`). The server
  owns the file and resolves the `when` expressions. Clients change it with
  `server.upsertKeybinding` and `server.removeKeybinding` (`rpc.ts:602-603`) and receive the
  resolved config through `subscribeServerConfig`. The GPUI client could read this file directly,
  but should go through the server for parity.
- **Auto-settle sweep** (`ThreadSettlementService.ts`): it dispatches `thread.auto-settle` with a
  `snapshotAt` (`:402`, `:428`). It never settles threads that are pinned or have auto-settle
  disabled (`:189`). It settles when a linked pull request closes, or merges with `autoSettleOnMerge`
  set, or after `autoSettleAfterDays` of inactivity.

---

## 7. Recommended Rust module design

A tokio server with SQLite through `rusqlite`/`sqlx`, one writer connection plus a reader pool.

```
t3-core (no I/O)
  ids.rs            typed ids + deterministic derive (run:thread:<t>:ordinal:<n>, …), uuid allocate
  model/            serde structs for AppThread, Run, RunAttempt, ExecutionNode, TurnItem (enum, #[serde(tag="type")] + Unknown),
                    ConversationMessage, RuntimeRequest, Checkpoint(Scope), ProviderSession/Thread/Turn, ThreadShell, ProjectShell
  command.rs        OrchestrationV2Command enum (#[serde(tag="type")]), InternalCommand
  event.rs          DomainEvent enum + envelope; StoredEvent{sequence, command_id, event}
  projection.rs     pure reducer: fn apply(&mut ThreadProjection, &DomainEvent) (upsert-by-id), used by server AND client
  decide/           pure fn decide(cmd, &ThreadProjection, &Caps, now, ids) -> Result<Plan{events, effects}, Reject>
     message.rs     dispatch-mode resolution (CommandPolicy port), run creation/queueing
     thread.rs      metadata/settle/archive/pin/visit/delete mutations
     run.rs         interrupt/stop/queue ops/prepared-run/runtime-request respond
  shell.rs          derive ThreadShell from projection (status = latest run status, pendingRuntimeRequest, …)

kiln-store (sqlite)
  migrations        own schema mirroring §3 (events, receipts, projection tables w/ payload_json, outbox, positions, metadata)
  event_store.rs    append (in tx), read_range(thread?, after, through), head sequence, pruned_through
  projections.rs    persist reducer output; load ThreadProjection; list shells
  receipts.rs       insert_if_absent / upsert / get
  outbox.rs         enqueue (in tx), claim_next (per-thread FIFO), succeed/retry/fail/cancel, startup reconcile

t3-orchestrator (tokio)
  dispatcher.rs     per-thread keyed Mutex; receipt check → decide → commit tx → broadcast (single publish lane)
  bus.rs            tokio::broadcast<Arc<StoredEvent>> + sequence
  effects/worker.rs N workers, Notify + poll, backoff min(30s, 100ms·2^(n-1)), max 5
  effects/*.rs      provider_turn_start/steer/interrupt/restart, runtime_request_respond, checkpoint_capture, rollback, cleanup
  ingest.rs         provider adapter events → DomainEvents → store.write(events) (no receipt) → bus
  queue.rs          start_next_queued_run on run end / queue.resume
  recovery.rs       on boot: reconcile outbox, mark orphaned starting/running runs interrupted (or continue)

t3-workspace
  worktree.rs       branch naming (kiln/<hex>, rename), path hashing (§5.1), git worktree add/remove
  t3json.rs         load t3.json (never fail), merge scripts/settings
  setup_script.rs   run runOnWorktreeCreate in a libghostty/PTY terminal with T3CODE_* env
  checkpoint.rs     scratch-index capture → hidden ref, diff, restore/clean

t3-rpc (ws)
  dispatchCommand, launchThread, getThreadProjection, getTurnItem, getTurnDiff/getFullThreadDiff,
  subscribeShell (snapshot → synchronized → coalesced thread.updated/removed), subscribeThread (snapshot|replay → synchronized → events)
```

**Essential for an MVP that the mobile app can drive:**
1. The domain structs with exact serde names, including `#[serde(other)]`/untagged fallbacks for
   unknown `type`s, and ISO-8601 timestamps. Model optional fields as `Option` with
   `skip_serializing_if`, so the JSON matches upstream's optional and nullable distinction
   (`Schema.optional` means the key may be absent; `NullOr` means the key is present and may be
   `null`).
2. The event log, receipts and projections in one transaction, the publish lane, and the global
   sequence.
3. These commands: `thread.create`, `message.dispatch` (`start_immediately`, `queue_after_active`;
   `steer_active` only if the provider supports it; `deliveryIntent`), `run.interrupt`,
   `thread.stop`, `runtime-request.respond`, `thread.metadata.update` (title, branch, worktree),
   `thread.archive`/`unarchive`/`delete`, `thread.settle`/`unsettle`, `thread.pin`/`unpin`,
   `thread.visit`, `thread.runtime-mode.set`, `thread.interaction-mode.set`,
   `thread.model-selection.set`, `queued-run.cancel`/`start`/`edit`, `queue.resume`, and the
   prepared-run commands.
4. The run state machine: `preparing`, `queued`, `starting`, `running`, then a terminal status;
   the queue; checkpoint capture at run end.
5. `subscribeShell` and `subscribeThread` with a full snapshot, the `synchronized` marker, live
   events, and a simple resume (replay when the gap is small, otherwise snapshot). Ignore every
   `accept*` opt-in.
6. The outbox with these effects: `provider-turn.start`, `provider-turn.interrupt`,
   `provider-turn.steer`, `runtime-request.respond`, `checkpoint.capture`, plus a stub for
   `thread-title.generate`.
7. Worktree launch (`launchThread` with `root` and `worktree` strategies), the setup script, and
   `t3.json` scripts.
8. Checkpoint capture and diff (`getTurnDiff`). Rollback can come in phase 2.

**Can be deferred:** delegated tasks, subagents and the completion-delivery machinery, remote and linked environments
(`linkOrigin` fencing: store and echo the field, enforce nothing), workflows, guest share,
pull-request and issue sync and watches, scheduled tasks, snooze and limit recovery, title
regeneration, message search (FTS5), event-log pruning, bounded snapshots, deduped bodies and the
id table, older-settled trimming, task folders (multi-repository), `restart_active` steering,
`forceStopThread`, and v1 import.

**Design tips:**
- Keep `decide` pure, taking the projection and the clock. Most of the upstream file's size is
  guards against races between concurrent writers (`writeIfRunCurrent`,
  `writeIfProviderThreadOwner`, …; `EventSink.ts:136-205`). A single-writer actor per thread
  avoids most of them.
- Share the reducer between the server and the GPUI client, so a client applies `event` items
  exactly the way the server projects them.
- Derive ids exactly like upstream for runs, attempts, root nodes and user turn items. Clients
  sometimes predict them. **UNVERIFIED** which ones the mobile app predicts; at least
  `turn-item:message:<messageId>` is likely, because the client generates `messageId`.

---

## 8. As built in `kiln-server` (SV2)

What runs today, and where it differs from upstream.

- **Orchestrator** (`crates/kiln-server/src/orchestrator/`): per-thread tokio lock → receipt replay
  (`Store::replay_command`) → `kiln_domain::decide` → `Store::commit` → publish on a `broadcast`
  lane (commit and send happen under one mutex) → wake the effect workers. Rejections are recorded
  as rejected receipts. Projects lock on `project:<id>` and are their own aggregate
  (`projects.mutate`). Provider reports take the same path without a receipt (`Orchestrator::ingest`).
- **Streams**: shell and thread streams subscribe to the bus *before* reading the store; a lagging
  subscriber re-reads the log, never skips. Shell updates are coalesced over 50 ms / 512 events and
  re-read each touched thread's `ThreadShell`. Resume uses `Store::shell_resume` / `thread_resume`.
  No `accept*` opt-in is honoured; snapshots are always full.
- **Effects** (`effects.rs`): `EffectWorker` is a generic loop over the store's outbox
  (`EffectHandler` trait; tested with an injectable clock). While an effect handler runs, the
  worker renews its 120-second lease every 40 seconds. Renewal and settlement require the recorded
  owner and attempt number. Passing the deadline makes the claim eligible for release, and the
  owner can still renew or settle until the claim is released. The lease measures worker liveness,
  so every effect type uses the same duration. Title generation uses a separate per-thread lane,
  with at least one worker reserved for other effects. A single-worker configuration keeps its
  ordinary effects serialized and gets a dedicated title worker. Titles can run alongside starts, steering,
  interrupts, and approval responses. Initial title generation retries transient failures after
  2 and 4 seconds. Explicit regeneration runs once and records a failed or unchanged outcome for
  the client when appropriate. `provider-turn.start` returns once the
  provider has the prompt, so the thread's lane stays free for an interrupt; the turn's events
  arrive on the session's pump. A turn whose session cannot be opened is retried with the store's
  backoff and, once exhausted, ends the run `failed`. A final failure or lost lease leaves a
  failed row on the thread's lane until the worker acknowledges its idempotent settlement.
  `checkpoint.capture` always lands a checkpoint (`error` status if git fails). The baseline for
  run *n* is ref ordinal *n-1*, taken before the turn (10 s budget). Turn counts in `getTurnDiff`
  are those ordinals.
- **Sessions** (`sessions.rs`): one live provider session per thread, reopened when the working
  directory or instance changes, resumed (`NativeThread::Resume`) from the stored native thread
  after a restart. The T3 MCP token is minted per session and passed as `McpServerConfig`. A turn
  starts through `sessions::run_turn`, which also runs the session's event pump. Everything else
  asked of a live session (steer, interrupt, answer, awaited background work, MCP sign-in) goes
  through the module by thread. Rollback and shutdown ask it to end one session or all of them, and
  the detach effect to end the one of a provider the thread left. Every ending (those three,
  replacement, and the provider ending by itself) is one routine: drop the session if it is still
  the thread's, record its end, stop the pump and then close the provider. A detached session's MCP
  token is revoked at once and its record removed, after the close.
  Before a new session is the thread's, what the last one left is cleared as recovery does it: its
  background roster is emptied and its unfinished native subagents end `cancelled`, as an ended
  provider reports neither. The new session lists what it runs itself.
  A provider that ended by itself is not closed. With no open runs its record says `stopped`, as
  for the other endings; otherwise the record says `error` and those runs fail.
- **Ingestion mapping** (`orchestrator/ingest_map.rs`): provider item ids become
  `turn-item:provider:<driver>:native-item:<id>`; assistant items also write the
  `ConversationMessage`; a runtime request opens once both its record and its approval item have
  arrived; the provider's own `user_message` items are dropped.
- **Recovery** (`effects::recover`): reconcile the outbox. Lost final attempts and unacknowledged
  exhaustion are delivered before workers start. Replay-safe running effects with attempts left go
  back to `pending`, including title generation. A deleted thread cancels its pending and running
  title effects. Other process-bound rows are cancelled whether running or pending, as upstream
  does for interrupt, steer, respond, turn start/restart and apply-model/title. Then interrupt any
  provider run left over from the old process and replay delegation settlement
  (`settle_delegations_after_restart`: `child_settled` / `wake_settled` for every thread with a
  delegation lineage; both are idempotent, so a result recorded before the crash is not recorded
  twice). Effects that act on a provider turn (`interrupt`, `steer`, `respond`) resolve the turn
  to its own run first and do nothing once that run is over, and a live session only takes
  an interrupt or steer for a turn it still owns, so a stale or retried effect can never end a
  newer run.
- **Launch**: a launch with a message into a `worktree` strategy creates the thread bound to a
  temporary `kiln/<hex>` branch (the prefix is a setting, see §5) and dispatches the message `defer_start`: the run is `preparing`
  (a `workspace-preparation:<run>` command-execution row shows it) and `orchestrator/prepare.rs`
  prepares it in the background (`after_commit` sees the `run.created`): `prepared-run.progress`
  (`worktree`) → `kiln_git::worktree::create_worktree` → `thread.metadata.update` (branch, worktree
  path) → the branch is renamed from the first message to `<prefix>/<slug>`
  (`generated_branch_name` + `rename_branch`; the slug is the message's first five words, not an
  LLM) → `progress` (`setup`) → the setup script (project script with
  `runOnWorktreeCreate`, else `t3.json`'s) run to completion with `T3CODE_PROJECT_ROOT` /
  `T3CODE_WORKTREE_PATH` → `prepared-run.release` (which creates the checkpoint scope and the
  `provider-turn.start` effect). A failure ends the run `failed` with `workspace_preparation_failed`
  (`TurnCompleted(Failed)`) and removes a worktree no thread was told about. Launches without a
  message, and `root`/`existing_worktree` strategies, still bind the workspace before
  `thread.create`. A retried launch re-sends its first message (its own idempotency key).
  `prepared-run.retry` is not implemented; no async setup tracking (`subscribeWorktreeSetup`).
- **Managed folders** (`orchestrator/managed.rs`): `projects.ensureScratch` (a "No project" project
  at `<home>/scratch`, created once, lucide icon), `projects.createNew` (a git repository under
  `<home>/projects/<slug>` with README, `assets/icon.svg` and an "Initial commit"; contents match a
  real T3 server byte for byte), `projects.createFromThread` (`thread.project.adopt-folder`).
  A launch into the scratch project gets a folder per thread (`<date>-<words>-<id8>`); a `worktree`
  strategy there becomes that folder. A launch that fails before its thread exists removes the
  (still empty) folder it claimed. `server.getConfig` carries `scratchWorkspaceRoot` and
  `newProjectsRoot`; the descriptor advertises `threadProjectFromScratch` and `vcsBranchStatus`.
- **Workspace and VCS RPCs** (`workspace.rs`, `vcs_rpc.rs`, `kiln-git::repo`): `filesystem.browse` /
  `getMetadata`, `projects.listEntries` / `searchEntries` / `readFile` / `writeFile`, `vcs.listRefs` /
  `refreshStatus` / `refreshBranch` / `createRef` / `switchRef` / `createWorktree` /
  `removeWorktree` / `init` / `pull`, and the `subscribeVcsBranch` / `subscribeVcsStatus` streams
  (polled every 2 s). Checked against a real server in `docs/reference/fixtures/ws/oracle/`. Reads
  are not gated by workspace (the scope covers the account); writes need the folder to be a project,
  tracked folder, managed worktree or thread worktree. Search ranking is simpler than T3's fuzzy
  scorer; `branchChanges` is always zero and `pr` null.
- **Provider sessions**: the session record is attached on the first turn and updated from the
  adapter's own `provider_session.updated` events (status, `startupPhase`, `lastError`) and when the
  session ends or is replaced (`stopped`, or `error` if a turn was open). Provider usage windows
  (`usage_limits.updated`) merge by id into `server.getConfig` providers' `usageLimits` and are
  pushed on `subscribeServerConfig` as `providerStatuses`.
- **HTTP snapshots**: `/api/orchestration/shell`, `/threads/:id`, `/threads/:id/bounded` and
  `/threads/:id/history` need `orchestration:read` and `x-t3-orchestration-protocol: 2`; bounded
  answers are whole projections with `hasMoreHistory: false`; history pages are empty; a missing
  thread is the structured 404. `/transcript` is `{threadId, title, updatedAt, items}` with the
  projection's `visibleTurnItems`; an export larger than 50 MiB (header line plus one JSON line
  per item) is a 400 `thread_transcript_too_large`.
- **MCP** (`mcp_api.rs`): `T3Api` over the orchestrator, including delegation. After any commit
  that touches a run, `settle_delegation` calls `child_settled` (child → parent) and
  `wake_settled` (a finished wake run).
- **Providers** (`providers.rs`): `Detect` enables `claudeAgent`, `codex`, `antigravity` when
  `claude` / `codex` / `agy` are on `PATH` (or `providers.<driver>.binaryPath` in
  `<home>/settings.json`; `enabled: false` turns one off). Models start from a static list and are
  replaced by the provider's own list after a background probe at startup (or `server.refreshProviders`).

- **Projects** (`projects.rs`): one live project per workspace root, `project.delete` deletes its
  threads first and a replay answers with the deleted project, a repeated pin or archive keeps
  its first time. Rejections are not recorded as receipts (so a retry after the cause is fixed works).
- **Thread locks** (`orchestrator/locks.rs`) are dropped when idle.

**Deferred**: `prepared-run.retry`, steer-restart,
`projects.listIgnoredFiles`, `workspace.*` task folders,
`subscribeWorktreeSetup`, settled-row pruning of the outbox, and re-running a `preparing` run's workspace preparation after a restart (recovery interrupts
it).

## Sidebar read state, settle and repository identity (UI6)

What the desktop sidebar (`crates/kiln-app/src/model/sidebar.rs`) takes from the shell, after
`apps/web/src/components/Sidebar.logic.ts` and `packages/client-runtime/src/state/{threadInbox,threadSort}.ts`:

- **Working** = a run is going or the thread has unfinished subagent work, and the thread has no
  request for the user. The sidebar reads the shell's `runningSubagentCount`, with child shells
  and the open thread's task projection as a fallback when the field is absent (older servers,
  and any server once nothing is running). An idle provider-created child does not count there:
  it never has a run, so idle says nothing about whether it is still going. The tally counts
  open `subagent` items, so a parent's run ending must leave its delegated tasks' items open (as
  T3's `cascadeTerminalizeRunOwnedSubagents` does); they end when the task's result lands. The
  thread stays in Working for 2 s when work ends to cover short gaps before a continuation.
- **Settled** = `settledOverride == "settled"`; ordered by `settledAt` desc. `thread.settle` (refused while a
  run is going, a request is pending or a message is queued) and `thread.unsettle {reason:"user"}` are the
  user's commands. The *server* settles on its own (`ThreadSettlementService`): after
  `sidebarAutoSettleAfterDays` (default 7) of inactivity or when the thread's pull request merges/closes;
  `thread.auto-settle` is its command. Our server does not auto-settle yet. A new user message clears the override.
- **Done** = latest run completed (not interrupted/cancelled) after `lastVisitedAt`, and the row shows no
  other status. The client clears it by sending `thread.visit {visitedAt, opened}` when the user opens the
  thread (and when a run finishes on the open thread in the front window); `visitedAt` is raised to the
  run's `completedAt` so clock skew cannot leave it unread. `thread.mark-unread` rewinds the watermark.
- **List order** = `max(createdAt, unsettledAt, latestRunRequestedAt, latestRunCompletedAt)` desc, so a
  finished run moves its thread to the top.
- **Repository identity**: `ProjectShell.repositoryIdentity` (`canonicalKey`, `origin?`); clients group by
  `origin.canonicalKey ?? canonicalKey`. Our server resolves it from the folder's git remotes (30 s cache)
  into the initial snapshot, HTTP snapshot and `project.updated` items, and advertises
  `capabilities.repositoryIdentity`. It does not send T3's second "enrichment" snapshot.
