# ORC10: MCP tool `t3_thread_transfer` (`fork` and `status`)

Status: ready for an agent, after ORC8 (it adds the per-call access seam) and
[`ORC12`](ORC12-t3-provider-switch.md) (handoff builder and delivery). Crates: `kiln-mcp`,
`kiln-server`, `kiln-domain`, `kiln-store`, `kiln-providers`, `kiln-app`, plus one id helper in
`kiln-protocol`. The wire types already exist. `merge_back` is specified here at the tool level and
split into a follow-up ticket, **ORC11** ([`ORC11`](ORC11-t3-thread-merge-back.md)).
Background: `docs/reference/orchestration.md` §1.4, §1.9, §2.2, §2.6, `docs/reference/providers.md`
§2.5 (Claude resume and fork) and §3 (Codex), `docs/reference/mcp-and-peers.md` §2.5, and
[`ORC8`](ORC8-t3-pending-request.md).

T3 references are to `/Users/matthew/Projects/reference/t3code` (at `1068d8a6`). Under
`apps/server/src/mcp/`: `tools.ts` = `toolkits/thread/tools.ts`, `handlers.ts` =
`toolkits/thread/handlers.ts`, `core.test.ts` = `toolkits/core.test.ts`, `access.ts` =
`McpToolAccess.ts`, `threadAccess.ts`. Under `apps/server/src/orchestration-v2/`: `Orchestrator.ts`,
`ThreadForkService.ts`, `ProjectionStore.ts`, `CommandPolicy.ts`, `ProviderTurnStartService.ts`,
`ContextHandoffService.ts`, `ContextHandoffDelivery.ts`, `Adapters/*`.
**[oracle]** marks a fact seen on an isolated `t3 serve` v0.1.14, including a real Claude fork.

## Problem Statement

An agent can't branch a conversation. To try a second approach with the same context it has to
start an empty thread and retell the story. Kiln rejects `thread.fork` from every client, so the T3
mobile app can't fork on a Kiln server either.

What Kiln has today:

- `Command::ThreadFork`, `ForkSourcePoint`, `ContextTransfer`, `ContextHandoff` and `ForkItem`
  exist (`crates/kiln-protocol/src/orchestration/command.rs:507`, `:697`, `records.rs:446`,
  `turn_item.rs:493`).
- The decider refuses `thread.fork` and `thread.merge_back` because `target` does not name them
  (`crates/kiln-domain/src/decide/mod.rs:46`).
- The store writes a transfer only under its event's thread (`kiln-store/src/projection.rs:447`),
  and `visibleTurnItems` holds local rows only (`kiln-domain/src/projection.rs:266`).
- No adapter can fork. All three set `can_fork_thread: false`.
- The client reducer already keeps inherited and synthetic rows in place
  (`kiln-client/src/reducer.rs:165`), but the app does not draw a `fork` row.

## Solution

`fork` creates a thread with the source's setup and a `pending` context transfer. It calls no
provider. The fork's timeline shows the source's history up to the fork point, then a "Forked from
conversation" marker. The context is copied when the fork's **first message** starts a run: Claude
and Codex fork their native session, and other cases get the transcript ahead of the prompt.
`status` lists the transfers a thread sent or received.

## Implementation Decisions

### Definition (`definitions.json`)

Captured from `tools/list` [oracle]; source `tools.ts:169-195`. No `title`, no `outputSchema`.
T3's order is `t3_thread_search`, `t3_thread_configure`, `t3_thread_transfer`,
`t3_thread_organize` (`tools.ts:259-268`), so insert it just before `t3_thread_organize`.

```json
{"name": "t3_thread_transfer", "description": "Move context between threads. Omit `threadId` for this thread. fork: copy it from `sourcePoint` (default latest stable run) into a new thread with the same setup; no turn runs yet. merge_back: merge it from `sourcePoint` into a related `targetThreadId` in the same project. status: its context transfers.", "inputSchema": {"type": "object", "properties": {"action": {"type": "string", "enum": ["fork", "merge_back", "status"]}, "environmentId": {"type": "string"}, "threadId": {"type": "string"}, "sourcePoint": {"type": "object", "properties": {"type": {"type": "string", "enum": ["latest_stable", "run", "checkpoint"]}, "runId": {"type": "string"}, "checkpointId": {"type": "string"}}, "required": ["type"]}, "targetThreadId": {"type": "string"}, "title": {"type": "string"}}, "required": ["action"]}, "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true}}
```

The advertised `sourcePoint` is flattened, but T3 still validates the union behind it. Argument
errors are JSON-RPC `-32602`, prefixed `Invalid parameters for tool 't3_thread_transfer': ` [oracle]:

| Arguments | Message after the prefix |
|---|---|
| `{"action":"bogus"}` | `Expected "fork" \| "merge_back" \| "status"\n  at ["action"]` |
| `{"action":"fork","extra":1}` | `Unknown argument "extra". Accepted arguments: action, environmentId, threadId, sourcePoint, targetThreadId, title.` |
| `sourcePoint: {"type":"run"}` | `Missing key\n  at ["sourcePoint"]["runId"]` |
| `sourcePoint: {"type":"nope"}` | `Expected { readonly "type": "latest_stable", ... } \| { readonly "type": "run", ... } \| { readonly "type": "checkpoint", ... }\n  at ["sourcePoint"]` |
| `title: ""` or `"   "` | `Expected a non-blank string\n  at ["title"]` |

`schema_errors` already gives the first two. The rest need a small check like `project_args.rs`
("Runtime checks lost when Effect flattens…"). It must run before the `sourcePoint.type` enum check
or it will report the wrong path. Extra keys inside `sourcePoint` are accepted [oracle].

### Access

`handlers.ts:165-216`. Extend ORC8's `Tool::access_for`: `status` is `Reads`, `fork` and
`merge_back` are `WritesThreads`. The tool is visible to everyone, including outside clients.
Writes run ORC8's steps: read-only client refused, calling thread live, then `within_limits` for
`threadId` **and** `targetThreadId` when each is given, exists and is not the caller's own thread
(`access.ts:223-243`).

T3 also checks the source's modes at dispatch, including for the caller's **own** thread, because
the fork copies them (`Orchestrator.ts:6228`). Its user may have raised them mid-run. Make this
check in the handler just before dispatch. The refusal is ORC8's `…_mode_escalation_denied` "Thread
<id> now runs in <runtime>/<interaction> mode, above this caller's. Its user changed it while this
call ran."

### Actions

The target is `threadId`, else the caller's thread, else `target_required` (ORC8's text). A missing
or deleted thread gives `thread_not_found` "The thread was not found.".

**`status`** replies `{"transfers": [{id, sourceThreadId, targetThreadId, status}]}`, where the
thread is **source or target**, in creation order (`ProjectionStore.ts:4731-4747`). With none it is
`{"transfers": []}`. An update does not move an entry [oracle].

**`fork`** ignores `targetThreadId` apart from the access check. It dispatches:

```json
{"type": "thread.fork", "commandId": "mcp:<uuid>", "sourceThreadId": "<source>", "targetThreadId": "mcp:<uuid>:fork", "sourcePoint": {"type": "latest_stable"}, "title": "<if given>", "createdBy": "agent", "creationSource": "mcp"}
```

- `targetThreadId` is `<commandId>:fork`.
- `title` is the first non-blank line, trimmed (`firstLineTitle.ts`). `mcp_manage.rs:19`
  `first_line` takes the first line even when it is blank, so it needs that fix.
- The reply is `{"sequence": <n>, "targetThreadId": "<new id>"}`, where `sequence` is that of the
  last event.

**`merge_back`** resolves the source first, then requires `targetThreadId` ("This action needs
`targetThreadId`."), then resolves the target. All three errors were seen in that order [oracle].
It then dispatches `thread.merge_back` (see [`ORC11`](ORC11-t3-thread-merge-back.md)). Until ORC11
the domain refuses it and the tool returns `orchestration_error` "thread.merge_back is not supported
yet.". The definition still advertises it.

Domain rejections become `orchestration_error` with their own text, as in ORC8.

### Domain: `thread.fork`

Handle it before `target` in `decide`, as `delegated_task.request` is: the projection passed in is
the **source**. New module `decide/transfer.rs`. Checks in T3's order (`Orchestrator.ts:6198-6283`):

1. Source missing or deleted: existing rejections (T3 says "Thread <id> was deleted.").
2. `sideChat: true`: `Unsupported("side chats")`. The tool never sends it.
3. Target exists: `ThreadAlreadyExists`. The server checks this, since the decider sees one thread.
4. Resolve the run (`:1303-1335`). `latest_stable` is the highest-ordinal `completed` run **with a
   `checkpointId`**. `run` matches the id. `checkpoint` uses the checkpoint's `runId`. None gives
   "No stable source run was found for fork source <latest_stable|run|checkpoint>."
5. Status must be `completed`, `waiting`, `failed`, `interrupted` or `cancelled`
   (`ThreadForkService.ts:45`). Otherwise "Fork source run <id> is <status>; in-progress and
   rolled-back runs cannot be forked."

It emits exactly two events, both on the target thread, and no effect [oracle]:

1. `thread.created`: the source's `AppThread` copied (project, provider, model, modes, `branch`,
   `worktreePath`, tags, issues, `historyOrigin`, `linkOrigin`), then changed as in
   `ThreadForkService.ts:103-157`:
   - `title` is the command's, or `"<source title> fork"`. `titleRegeneration: null`,
     `titleRenamed: false`.
   - `lineage: {parentThreadId: <source>, relationshipToParent: "fork", rootThreadId: <source's root>}`
     and `forkedFrom: {type: "run", threadId, runId}`.
   - `createdBy`, `creationSource`, `createdAt` and `updatedAt` come from the command.
   - `delegatedFrom` and `workflowRun` are dropped. Each pull request link loses `watch`.
   - `activeProviderThreadId`, `archivedAt`, `settledOverride`, `settledAt`, `snoozedUntil`,
     `snoozedAt`, `lastSnoozeWakeAt`, `pinnedAt`, `pinOrderKey`, `activeOrderKey`,
     `autoSettleDisabledAt`, `guestShare`, `lastVisitedAt`, `opens` and `deletedAt` become `null`.
2. `context-transfer.created`:
   - `id`: `context-transfer:type:fork:source-thread:<enc>:target-thread:<enc>:<uuid>`. Add
     `ids::context_transfer`.
   - `sourcePoint`: `{threadId, runId, checkpointId?, providerThreadRef?, providerTurnRef?}`
     (`Orchestrator.ts:1418-1438`); the last two are the native refs of the run's provider thread
     and of its latest provider turn.
   - `basePoint`, `targetProviderInstanceId`, `targetRunId`, `resolution` and `consumedAt` are
     `null`. `sourceProviderInstanceId` is the run's. `status` is `pending`.
   - `sourceTokenUsage`: the turn's usage, only for a `completed` or `waiting` run whose native ref
     is `strong`.
   - `error`: `null`, or "Source provider thread does not expose a strong native thread ref."

The `fork` turn item is **not** an event. It is built when the projection is read (below).
"Source locked" means a dispatch lock, not a state: the source stays usable.

### Server dispatch (`orchestrator/mod.rs:521`)

- For `thread.fork`, load the projection by `sourceThreadId`. The receipt's `aggregateId` is the
  **target** thread (`Orchestrator.ts:726`) [oracle], also for a rejected command.
- Lock the source, then the target (`:17018-17031`).
- For `latest_stable`, first wait for the source's newest finished run to get its checkpoint,
  outside the locks (`:16993-16998`, `:3604`). Otherwise a fork just after a turn uses the turn
  before. Give up when the `checkpoint.capture` effect settles, whatever its outcome.
- An agent forking its own thread mid-turn gets the last **finished** turn. In its first turn it
  gets the "No stable source run" error.

### Projection and store

- **Transfers belong to both threads.** Upsert a transfer row under `source_thread_id` and
  `target_thread_id`. The source's snapshot `contextTransfers` then carries it, as T3's does.
- **`visibleTurnItems` of a fork** = inherited rows, the marker, local rows, numbered from 0
  (`ProjectionStore.ts:1649-1840`):
  - Inherited: the source's own inherited and marker rows (a fork of a fork), then its local rows
    in member runs up to the fork run. `visibility: "inherited"`, item and `sourceThreadId`
    unchanged. Rows without a run count only when `historyOrigin` is `v1_import`.
  - Member runs: ordinal ≤ the fork run's, except runs rolled back **before** the fork was created.
    Compute this on read, as T3's fallback does (`:7119-7134`), so no migration is needed. A
    rollback after the fork must not hide its history.
  - Marker: `visibility: "synthetic"`, id `turn-item:fork:<fork thread id>`, `type: "fork"`,
    `title: "Forked from conversation"`, `ordinal: 0`, `status: "completed"`,
    `source: {type: "run", threadId, runId}`, `targetThreadId`; `startedAt: null`, the other
    timestamps are the fork's `createdAt`.
- `kiln-domain` owns the composition as a pure function of (fork, source). `kiln-store`'s
  `load_projection` supplies the source and guards against cycles. A missing source leaves the
  marker and local rows.
- `refresh_visible_turn_items` must keep existing inherited and marker rows and rebuild only the
  local ones.
- The shell's `visibleItemCount` equals the snapshot's `visibleTurnItems.length`
  (`testkit/ThreadFork.integration.test.ts:446`). `kiln-store/src/shell.rs:245` counts local items.

`t3_thread_read` reads `visible_turn_items`, so it returns the inherited rows. It hard-codes
`"visibility": "local"` and the item's thread (`kiln-server/src/mcp_api.rs:651`); it must report each
row's own `visibility` and `sourceThreadId` [oracle].

### The first message: how context reaches the provider

`message.dispatch` on a thread with a `pending` transfer of type `fork` targeting it:

- The first event is `context-transfer.updated`, still `pending`, now with `targetRunId` and
  `targetProviderInstanceId`. The new `provider-thread.updated` has `forkedFrom:
  {providerThreadId, providerTurnId?}` when the fork will be native [oracle]. The decider can't see
  the source, so the server passes that pair, or none, in `Caps`, as it does for
  `checkpoint_restore_isolated`.
- With `freshContext`, the transfer becomes `superseded` and no context is copied. If the message
  comes from a scheduled task, reject it: "A fresh session can't start while a fork or merge is
  still being applied." (`Orchestrator.ts:8610-8671`, `ThreadFork.execution.test.ts:940`).

`turn_start` / `session_for` (`kiln-server/src/effects.rs:577`, `:736`) then picks the path. It is
native when all of these hold (`CommandPolicy.ts:438-461`), else portable:

- the source run is `completed` or `waiting`;
- source and fork use the same provider instance, and the source's native ref is `strong`;
- the adapter has `can_fork_thread` and `can_fork_from_turn`;
- the run's provider turn has a native ref. T3 is laxer when the boundary turn is the newest
  one. Kiln records a ref on every finished Claude and Codex turn, so a missing one goes portable.

**Provider seam:** add `NativeThread::Fork { source: String, through: String, id: String }` to
`kiln-providers/src/provider.rs:184`. `id` is the new session id we propose; the session's
`native_thread_id()` stays the truth.

| Adapter | Native fork |
|---|---|
| Claude | T3 uses the SDK's `forkSession(sessionId, {upToMessageId})` (`ClaudeAdapterV2.ts:16130`). The CLI equivalent is `--resume <source> --fork-session --resume-session-at <through> --session-id <id>`. `through` is the turn's `nativeTurnRef` (an assistant message uuid). Set `can_fork_thread`, `can_fork_from_turn` |
| Codex | `thread/fork {threadId, excludeTurns: true, lastTurnId: <through>, …thread_params}` (`CodexAdapterV2.ts:9734`); the new id is `thread.id` of the response. `lastTurnId` is inclusive and its turn must be finished (Codex 0.177.4 schema). If the error says the session is archived, send `thread/unarchive {threadId}` and retry once. Set both flags |
| ACP (Antigravity, Vibe) | None; always portable. T3's ACP base is also `false` unless the agent offers `session/fork` (`packages/provider-acp/src/server/adapter.ts:966`, `:1113`). Vibe does offer it, but its turn boundary is unknown |

When the native session opens, ingest one new input that emits `context-transfer.updated` with
`status: "consumed"`, `resolution: {strategy: "native_fork", providerThreadRef}`, `error: null` and
`consumedAt`. The run's `provider-thread.updated` carries the new native ref [oracle].

**Portable path.** Put the history in front of the user's text, as T3 does
(`ContextHandoffDelivery.ts:28`, `:89`), not in the system prompt:

```
Context handoff (full_thread_summary):
<earlier conversation>

User message:
<text>
```

That is the frame; the history between is built, budgeted and delivered by
[`ORC12`](ORC12-t3-provider-switch.md)'s builder and `deliver_handoffs`, over the messages behind the
fork's inherited rows. The prompt becomes part of the native history, so it survives a restart. Only
the provider sees this text; the stored message is unchanged. A slash command goes alone and the
handoff goes with the next turn. Do not also set `import/transcript.rs::preamble`.

When `turn_start` picks this path, write in one step: `context-handoff.updated` (`strategy:
"full_thread_summary"`, `status: "ready"`, `transferId`, `threadId: <source>`, `targetRunId`, `history`,
`summaryText`), a `handoff` turn item titled "Fork context" (`Orchestrator.ts:9797-9834`), and the
transfer as `consumed` with `resolution: {strategy: "portable_context", contextHandoffId}`. The private
fields are stripped on the wire (ORC12). T3 does this at dispatch; Kiln does it here because the path
is only chosen here. From then on the **handoff** carries the state: a refused prompt leaves it `ready`
and ORC12's rules resend it with the next message. Leaving the transfer `pending` instead would build a
second handoff on the retry.

**Native fork fails** (for example, the source session is gone): return the error so the effect
worker retries. On the last attempt take the portable path in a new session, with the provider
thread's `forkedFrom` set to `null` and the transfer `resolved_portable`. Add a `system_notice`
titled "Native fork failed": "Could not fork the source conversation natively (<reason>). Started a
fresh session with its history." (`ProviderTurnStartService.ts:1833-1965`).

### Kiln app

- **Sidebar:** a fork keeps its own row, as today (`model/sidebar/tests.rs:1079`).
- **Transcript:** inherited rows render like local ones. Map `TurnItemBody::Fork` to a divider
  "Forked from conversation" with a button "Open source conversation", which selects
  `source.threadId` (T3: `V2LifecycleRow.tsx:108`). Give the button that accessible name and a Click
  action. If the client doesn't have the source thread, show the divider with no button.
- **Inherited rows offer no actions on this thread's runs.** Rewind, retry and turn diffs must skip
  them (T3: `session-logic.ts:1146`).
- Lookups in `projection.messages`, `runs` or `checkpoints` find nothing for an inherited row. Use
  the item's own fields.
- A "Fork" button in the app is out of scope. The timeline already names this tool
  (`model/timeline/tools.rs:543`).

### `T3Api` seam

```rust
/// `t3_thread_transfer` after access and argument checks. Returns `{transfers}` or
/// `{sequence, targetThreadId}`.
async fn thread_transfer(&self, caller: &CallerContext, input: ThreadTransferInput) -> ToolResult;
```

`ThreadTransferInput { action, thread_id, source_point: Option<ForkSourcePoint>, target_thread_id,
title }`. The required-field check for `targetThreadId` lives in the server handler, because the
source lookup comes first. Mirror the method in `FakeT3Api`.

## Testing Decisions

- **Seam 1, tool layer (`kiln-mcp`, `FakeT3Api`):**
  - The definition and its position; the argument errors above, word for word.
  - A read-only client can call `status` but not `fork` or `merge_back` (`capability_denied`).
  - Linked environments off gives the existing refusal for every action.
- **Seam 2, decider (`kiln-domain/tests`, cases from `ThreadForkService.test.ts`):**
  - `:137`: pin, snooze, settle and delegation state reset; `linkOrigin`, tags, modes, model,
    branch and worktree kept; lineage and `forkedFrom` as given.
  - `:194` title regeneration, `:212` pull request watches, `:283` `running` and `rolled_back`
    rejected with the exact text.
  - `latest_stable` skips a completed run with no checkpoint; `checkpoint` resolves to its run
    (`ThreadFork.execution.test.ts:885`); each "No stable source run…" text.
  - The two events equal a fixture trimmed from the oracle capture, ids included.
  - First message: transfer updated first; `freshContext` supersedes; scheduled one rejected.
- **Seam 3, store (`kiln-store/tests/projection.rs`):**
  - The transfer appears in both threads' projections, and an update keeps its place.
  - Timeline: inherited, marker, local; positions contiguous; `visibleItemCount` matches.
  - Turn two is absent from a fork at turn one. A fork of a fork shows both markers.
  - A source rollback after the fork changes nothing; one before the fork hides that run.
- **Seam 4, adapters (`kiln-providers/tests`):**
  - `claude_args.rs`: the exact fork arguments. `codex_replay.rs`: the fork frames from T3's
    `testkit/fixtures/thread_fork_native_prior_turn/codex_transcript.ndjson`, with `lastTurnId`.
  - Claude's recorded fork frames are SDK calls with no CLI form, so they can't be replayed. Add an
    ignored live test: two turns with different code words, fork at the first, and check that only
    the first is known, the session id is new, and the source still resumes.
- **Seam 5, server end to end (`kiln-server/tests`, MCP over HTTP, fake provider):**
  - `fork` replies as above, and the provider receives **nothing**. `status` on both threads gives
    `pending`. After the first message it gives `consumed`.
  - The fake provider is opened with `NativeThread::Fork` and the right boundary. With
    `can_fork_thread: false` its first prompt contains the source text and the second does not.
  - Native fork always failing: portable, one notice, `resolved_portable`. Failing once: `consumed`
    with `native_fork` (`ThreadFork.execution.test.ts:2058`, `:2074`).
  - No `threadId`: own thread for an agent, `target_required` for an outside client
    (`core.test.ts:811`). Unknown thread and `merge_back` errors in the stated order.
  - A fork requested before the last run's checkpoint lands starts from that run.
  - A source above the caller's modes is refused, including the caller's own raised thread.
- **Seam 6, app (`client/map/tests.rs`, `tests/ui.rs`):** the divider and its button, no rewind on
  inherited rows. Then the `agent-desktop` check from `CLAUDE.md`.

T3 has no test of a successful `t3_thread_transfer` call, so seam 5's replies come from the oracle.

## Out of Scope

- `thread.merge_back` in the domain and its delivery: [`ORC11`](ORC11-t3-thread-merge-back.md).
- Side chats (`sideChat: true`), including their digest and close rules.
- Fork and merge buttons in the app, and T3's relationships panel.
- Changing a fork's provider before its first message: that is
  [`ORC12`](ORC12-t3-provider-switch.md).
- The handoff history builder, budget and delivery: ORC12 builds them, and this ticket needs them.
- Native forks for ACP agents.
- A separate worktree for the fork. It shares the source's, as in T3.

## Follow-up ticket: ORC11

`thread.merge_back`, its delivery with the parent's next message, and the tool's `merge_back` action
are specified in [`ORC11`](ORC11-t3-thread-merge-back.md). It needs this ticket's transfers in both
threads, `ids::context_transfer`, the source-run resolver and the `Caps` seam. It is separate because
the target already has a native session, so the context always goes in the prompt (never a native
fork), and it consumes the transfer when the run is created, as T3 does.

What this ticket leaves for it, so nothing is built twice:

- The decider keeps refusing `thread.merge_back`; the tool returns the "not supported yet" refusal.
- The `Caps` seam it extends, the id helper it reuses, and the run resolver it shares are written here.
- It adds the merge side of ORC12's handoff delivery.

The rules that used to be listed here (checks and their texts, events, consumption, `freshContext`
refusal, tests) were corrected against T3's source and now live in ORC11. In particular the checks
start with a mode check on the source thread, `basePoint` is recorded but not used, and the prompt
body is the budgeted history, not the handoff's summary text.

## Further Notes

### Facts not settled

1. **Claude's CLI flags.** `--fork-session` and `--session-id` are listed by `claude --help`
   2.1.348. `--resume-session-at` is hidden. Whether all three work with `--resume` in one command,
   and match the SDK's `forkSession`, is untested. The live test above must settle it **first**. If
   `--session-id` is refused, drop it and take the id from the `system/init` message; that arrives
   only once a turn starts, so `native_thread_id()` would have to change later.
2. **How Claude fails when the source session is gone.** It may fail after `open_session` returns.
   If so, check the transcript exists first, as `import::sessions::transcript_exists` does.
3. **T3's order of events in a portable fork** was read from source, not captured.

### Open questions

The spec assumes the recommended answer to each.

1. **Advertise `merge_back` before ORC11?** Recommended: yes, with the clear refusal, so the
   definition matches T3. If ORC11 follows straight away this hardly matters.
2. **Is a shared worktree acceptable?** Recommended: yes, as T3 does it. Two agents can then edit
   the same files. A caller who wants isolation can use `t3_worktree_handoff` in the fork.
