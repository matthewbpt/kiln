# ORC7: MCP tool `t3_queue`

Status: ready for an agent. Crates: `kiln-mcp` (definition, access, argument handling, dispatch),
`kiln-server` (handler), `kiln-domain` (decide `queued-run.reorder` and
`queued-message.promote-to-steer`, plus delivery order and one `edit` check). No protocol change:
both commands already exist in `kiln-protocol/src/orchestration/command.rs:445-462`.
Background: `docs/reference/mcp-and-peers.md` §2.5, `docs/reference/orchestration.md` §2.4 and §4
(the queue), `docs/reference/composer.md` (the desktop queue rows), and the sibling spec
`docs/specs/ORC8-t3-pending-request.md`, which this one builds on.

T3 references are to `/Users/matthew/Projects/reference/t3code` (at `1068d8a6`), abbreviated:
`tools.ts` = `apps/server/src/mcp/toolkits/thread/tools.ts`, `handlers.ts` = `…/thread/handlers.ts`,
`access.ts` = `apps/server/src/mcp/McpToolAccess.ts`, `threadAccess.ts` = `apps/server/src/mcp/threadAccess.ts`,
`Orchestrator.ts` = `apps/server/src/orchestration-v2/Orchestrator.ts`, `QueuedRunOrder.ts` =
`apps/server/src/orchestration-v2/QueuedRunOrder.ts`, `Steering.test.ts` =
`apps/server/src/orchestration-v2/SteeringCompletion.integration.test.ts`.

## Problem Statement

An agent can queue a message into another thread (`t3_thread_send`), but it can't see the queue,
fix a queued message, drop one, reorder them, or push one into the running turn. Only the user can,
from the desktop composer. An outside MCP client can't either, and a Kiln agent linked to a real T3
server can't reach T3's `t3_queue` through us.

What Kiln has today:

- The domain decides `queued-run.edit`, `queued-run.cancel` and `queued-run.start`
  (`crates/kiln-domain/src/decide/queue.rs:262-385`, dispatched from `decide/mod.rs:221-223`).
- It rejects `queued-run.reorder` and `queued-message.promote-to-steer` as `Unsupported`: `target`
  (`decide/mod.rs:249`) doesn't list them, so `decide` stops at line 47. Add both there and to the
  `match`. The desktop app already sends promote-to-steer from
  its queue row's steer button (`crates/kiln-app/src/client/map.rs:1954`), and that button fails today.
- Steering exists only for `message.dispatch` (`decide/message.rs:702-783` `steer`). It builds a
  new message from the dispatch, so it can't take an existing queued message.
- Delivery order (`query.rs:83` `queued_in_delivery_order`) sorts by `queuePosition ?? ordinal`. It
  skips T3's interleaving of automatic completion wakes ("deferred", `query.rs:81`).
- The MCP layer has one access level per tool. ORC8 adds a per-call seam (`Tool::access_for`).

## Solution

Add `t3_queue` as T3 advertises and runs it. `list` and `read` read the target thread's queued
runs. `edit`, `cancel`, `reorder` and `promote_to_steer` each dispatch one command and reply
`{sequence}`. Implement the two missing deciders in `kiln-domain` the way T3 decides them, for
every client. The desktop steer button then works too.

## Implementation Decisions

### Definition (`definitions.json`)

Captured from `t3 serve` v0.1.14 `tools/list` (isolated oracle, full-access OAuth outside client).
It matches `tools.ts:79-109`. There is **no `title`**, and **no `outputSchema`** even though the
tool declares a `success` union. `beforeRunId` is advertised as a plain string, though it decodes
`null` (see below). `limit` has no `maximum`: it is clamped (`clampedPositiveInt(100)`,
`packages/contracts/src/orchestratorMcp.ts:349-358`). Upstream order is `t3_thread_organize`,
`t3_pending_request`, `t3_queue`, `t3_workflow`. Insert it after `t3_pending_request` (or after
`t3_thread_organize` if ORC8 has not landed), and add it to the registry-order test in `tools.rs`.

```json
{"name": "t3_queue", "description": "Manage a thread's queued messages. Omit `threadId` for this thread. list: send order, paged by `cursor` and `limit`. read: up to 16,000 chars of one. edit: replace its `text`; attachments stay. cancel. reorder: before `beforeRunId`, or to the end with null. promote_to_steer: send it now as steering to active `targetRunId`. Writes fail once the run is no longer queued.", "inputSchema": {"type": "object", "properties": {"action": {"type": "string", "enum": ["list", "read", "edit", "cancel", "reorder", "promote_to_steer"]}, "environmentId": {"type": "string"}, "threadId": {"type": "string"}, "queuedRunId": {"type": "string"}, "text": {"type": "string", "maxLength": 100000}, "beforeRunId": {"type": "string"}, "targetRunId": {"type": "string"}, "cursor": {"type": "integer", "minimum": 0}, "limit": {"type": "integer", "minimum": 1}}, "required": ["action"]}, "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true}}
```

### Argument errors (`-32602`, from the oracle)

| Arguments | Error message (after `Invalid parameters for tool 't3_queue': `) |
|---|---|
| `{"action":"bogus"}` | `Expected "list" \| "read" \| "edit" \| "cancel" \| "reorder" \| "promote_to_steer"\n  at ["action"]` |
| `{"action":"list","extra":1}` | `Unknown argument "extra". Accepted arguments: action, environmentId, threadId, queuedRunId, text, beforeRunId, targetRunId, cursor, limit.` |
| `{"action":"list","cursor":-1}` | `Expected a value greater than or equal to 0\n  at ["cursor"]` |
| `{"action":"list","limit":0}` | `Expected a value greater than or equal to 1\n  at ["limit"]` |
| `{"action":"list","limit":1.5}` | `Expected an integer\n  at ["limit"]` |
| `{"action":"edit","text":5}` | `Expected string \| null\n  at ["text"]` |
| `{"action":"reorder","beforeRunId":5}` | `Expected string \| null \| null\n  at ["beforeRunId"]` |

`{"action":"list","limit":500}` is accepted and clamped to 100. It is not an error
(`McpHttpServer.test.ts:817-822`).

Three `schema_errors.rs` changes are needed. The first two are shared and also fix the same wording
for `t3_thread_list`, `t3_thread_read` and `t3_project_list`, which have minimum-only integers too:

1. A `Minimum` violation with no `maximum` on the node gives `Expected a value greater than or equal to {minimum}`.
   Today it falls through to the `jsonschema` text.
2. A `Type` violation where the node is `integer` and the value is a non-integer number gives
   `Expected an integer`.
3. **Explicit `null` (T3 `decodeAsAdvertised`, `McpHttpServer.ts:659-671`).** T3 decodes `null` on
   an optional field as absent. The oracle shows `queuedRunId: null` gives "This action needs
   \`queuedRunId\`", and `threadId: null` gives `target_required`. `beforeRunId` is
   `optional(NullOr(RunId))`, so `null` there is a value ("to the end"). Its type error lists `null`
   twice. Kiln validates against the raw advertised schema, so today `null` fails as
   `Expected string | null`. For `t3_queue`: before validation, drop top-level `null` values,
   except `beforeRunId`. Keep `beforeRunId: null` through validation by checking that one field
   against `["string","null"]`, and give its type error the T3 text above. Keep the list of
   nullable fields per tool (`ToolId::Queue => &["beforeRunId"]`). Doing this for every tool is
   out of scope (Open question 2).

### Access: chosen per call (`either`, `handlers.ts:326-416`)

- `list` and `read` use `reads`. `edit`, `cancel`, `reorder` and `promote_to_steer` use `writesThread`
  = `writesThreads` over `[threadId]` (`handlers.ts:110-112`, `access.ts:223-258`). Visibility:
  everyone. Capability: `orchestration`.
- Reuse ORC8's seam `Tool::access_for(&Map) -> Access`: `Queue => Reads` when `action` is `list`
  or `read`, else `WritesThreads`. If ORC8 hasn't landed, add the seam exactly as ORC8 describes.
- The write checks run in T3's order (ORC8 §Access): read-only client `capability_denied`, then the
  live caller (`thread_not_found` / `parent_not_active`, via ORC8's `T3Api` live-caller method),
  then the limits and link fence of an existing non-own target (`within_limits`,
  `kiln-server/src/mcp_manage.rs:25`). The oracle confirmed that a read-only client gets
  `capability_denied` "This tool changes the environment, and this MCP client was approved for
  read-only access." for `{"action":"cancel"}`, **before** the `queuedRunId` check, while `list`
  passes.
- `environmentId` naming another environment forwards after these checks. With links off, every
  action gets the existing `LINKED_ENVIRONMENTS_OFF` text (oracle: `list` and `cancel`).

### Field and target order (oracle-confirmed)

`required(value, name)` (`handlers.ts:101-109`) fails with `invalid_request` "This action needs
\`<name>\`." `null` counts as given only for `beforeRunId`, as the code comment there says. The
order differs between reads and writes:

- **Reads:** first the target (`threadId`, or the caller's own thread), then the thread lookup,
  **then** `read`'s `queuedRunId` check (`handlers.ts:328-352`). Oracle: `{"action":"read"}` gives
  `target_required`; `{"action":"read","threadId":"nope"}` gives `thread_not_found` "The thread was
  not found."
- **Writes:** `queuedRunId` first, then the action's own field (`edit` → `text`, `reorder` →
  `beforeRunId`, `promote_to_steer` → `targetRunId`), **then** the target (`handlers.ts:364-415`).
  Oracle: `{"action":"edit","queuedRunId":"r"}` gives "needs \`text\`";
  `{"action":"edit","queuedRunId":"r","text":"x"}` gives `target_required`;
  `{"action":"reorder","queuedRunId":"r","beforeRunId":null}` passes to `target_required`.

So the write field checks are pure and live in the tool layer, after the access checks. `read`'s
check lives in the `kiln-server` handler, after the target lookup. The target errors are ORC8's:
`target_required` "Pass threadId: this MCP client is not running inside a T3 thread."
(`target_thread`, `mcp_manage.rs:40`), then `thread_not_found` **"The thread was not found."** for a
missing or deleted thread.

### Actions: replies and errors

**`list`** (`handlers.ts:341-350`) returns `{"items": [entry…], "nextCursor": n | null}`:

- `runs` = queued runs in delivery order (see "Delivery order" below). `cursor` defaults to 0 and
  `limit` defaults to 20, clamped to 100. `end = cursor + limit`.
- `items` = `runs[cursor..end]` mapped to entries. A run whose message is missing is dropped.
  `nextCursor` = `end` if `end < runs.len()`, else `null`. It is computed on runs, not on kept
  items.
- Entry (`handlers.ts:34-48`): `{"queuedRunId", "text", "truncated"}`, in that key order. `text` is
  the message's first **1000** characters. T3 counts Unicode code points (`Array.from`), so use
  `chars()`. `truncated` is `true` when the text is longer than that.
- An empty queue gives `{"items": [], "nextCursor": null}`.

**`read`** returns one entry for `queuedRunId`, with up to **16000** characters. A run that is not
`queued`, or has no message, gives `invalid_request` "The queued message was not found."

**`edit`** (`handlers.ts:366-388`) dispatches the command below and replies `{"sequence"}`:

```json
{"type": "queued-run.edit", "commandId": "mcp:<uuid v4>", "threadId": "<target>", "runId": "<queuedRunId>", "text": "<text>"}
```

It has no `attachments`, so the queued attachments stay. The command has no `modelSelection` and
no `context`. One check runs before dispatch (`ThreadMessageIntake.ts:99-123`). If `text` is a
provider sign-out (`text.trim().to_lowercase() == "/logout"`, `CommandPolicy.ts:67-72`) and the
queued run has no attachments, it fails with `invalid_request` "A queued message cannot be edited
into a provider sign-out." A run that isn't queued counts as having no attachments. With
attachments, the edit goes through and stays an ordinary prompt (`core.test.ts:590-640`). T3 also
skips the check when it already has a receipt for the `commandId`. Kiln's ids are fresh on every
call, so that case never arises.

**`cancel`** dispatches `{"type":"queued-run.cancel", commandId, threadId, "runId"}` and replies
`{"sequence"}`.

**`reorder`** dispatches `{"type":"queued-run.reorder", commandId, threadId, "runId", "beforeRunId": id | null}`
and replies `{"sequence"}`.

**`promote_to_steer`** dispatches `{"type":"queued-message.promote-to-steer", commandId, threadId, "queuedRunId", "targetRunId"}`
and replies `{"sequence"}`. Before dispatch, the handler applies the turn-mode check (below).

`commandId` is `mcp:<uuid v4>` (`newCommandId`, `threadAccess.ts:299-302`). A domain rejection
becomes `orchestration_error` carrying the rejection text, cut to 1000 characters. Any other
failure becomes `orchestration_error` "The operation could not be completed." (`dispatchFailure`,
`threadAccess.ts:111-125`). The rejection texts are listed under each decider below.

**Turn-mode check for `promote_to_steer`.** `dispatchSteerIntoRun` runs `refuseAboveDispatchModeLimit`
against the target turn's `startedModes` (`Orchestrator.ts:6829-6834`). If none are recorded, it
takes `full-access`/`default` (`:6123-6132`). It refuses with ORC8's escalation text: "Thread <id>
now runs in <runtime>/<interaction> mode, above this caller's. Its user changed it while this call
ran." (`access.ts:260-267`). The decider has no caller, so the `kiln-server` handler runs this
check just before dispatch, as ORC8 does for `respond`. It runs only when the promote will actually
steer, so that the other paths keep T3's error order. Decide that with a pure query that the
decider also uses: `kiln_domain::query::promote_steers(projection, queued_run_id, target_run_id) -> bool`.
It returns true when branches 1-9 below don't apply and the target passes the steer checks in
branch 10 that read only the projection. T3 makes the mode check last, so any other refusal wins.
Reuse ORC8's started-modes helper. The check applies to the caller's own thread too.

### Delivery order (`kiln-domain/src/query.rs`)

Implement T3's interleaving in `queued_in_delivery_order` (`QueuedRunOrder.ts:13-51`):

1. Sort the queued runs by `(queuePosition ?? ordinal, ordinal)`.
2. Split them into automatic completions (the message has `delegatedCompletion`) and the rest. Each
   group keeps its order.
3. Merge the two by `requestedAt`. On a tie, the completion goes first (`<=`).

`list`, `reorder`, the promote "move first" path and `start_next_queued` all use it. The domain's
own `is_automatic` test for reorder, promote and edit is wider: `delegatedCompletion` **or**
`notification` (`Orchestrator.ts:12295-12304`, `:12531-12540`). Note that `isAutomaticCompletionRun`
(`QueuedRunOrder.ts:4-11`), which splits the groups, checks `delegatedCompletion` only. Keep the
two tests distinct, as T3 does.

### Domain: `queued-run.reorder` (`Orchestrator.ts:12512-12596`)

`queue::reorder(ctx, run_id, before: Option<&RunId>)`, in order:

1. `queued` = delivery order. If `run_id` isn't in it: `Rejection::RunNotQueued` ("Run {id} is not
   queued.", matching T3).
2. If the moving run's message has `delegatedCompletion` or `notification`: "Automatic completion
   deliveries cannot be reordered."
3. `automatic` = the queued runs that `isAutomaticCompletionRun` matches. If `before` is one of
   them: "Queued messages cannot be reordered ahead of automatic completion delivery."
4. `rest` = the non-automatic runs without the moving one. The index is `rest.len()` for `None`,
   else the position of `before`. If `before` isn't there: "Queue target {before} is not queued."
5. The new order is `automatic ++ rest[..i] ++ [moving] ++ rest[i..]`. For each run at index `k`
   whose `queuePosition` isn't `Some(Some(k+1))`, emit `run.updated` with `queuePosition: k+1`. Use
   `ctx.update_run`, which emits `run.updated` with `Meta::run`. Change nothing else: the queue
   hold stays, and so does a parked steer.
6. A reorder that changes nothing emits no events. The command still succeeds: T3 replies with the
   thread's latest sequence (`Orchestrator.ts:16838-16876`). Kiln's store already does the same for
   an empty commit (`aggregate_head`, `kiln-store/src/commit.rs:98`, `:147-151`), so add no filler
   event.

Use `Rejection::Invalid(text)` for the new texts unless a typed variant reads better. The text is
what crosses the wire.

### Domain: `queued-message.promote-to-steer` (`Orchestrator.ts:12234-12510`)

`queue::promote_to_steer(ctx, queued_run_id, target_run_id)`. The branches run in T3's order:

1. The thread is archived or deleted: `Rejection::ThreadNotActive` ("Thread {id} is not active.").
2. The queued run is missing or not `queued`: "Queued run {id} is not queued." (Note the "Queued"
   prefix: this is not `RunNotQueued`.)
3. Its root node, active attempt or message is missing: "Queued run {id} is missing message or
   execution state."
4. The message has `delegatedCompletion` or `notification`: "Automatic completion deliveries cannot
   be promoted to Steer."
5. **The target is compacting** (the target run's message is `/compact` with no attachments,
   `isCompactionCommandMessage`, `packages/contracts/src/orchestrationV2.ts:624-642`): **move
   first**. Emit `run.updated` for the queued run with `queuePosition: 1`. Then renumber the other
   non-automatic queued runs (delivery order) to 2, 3, …, emitting only the changed ones
   (`stopRunForQueuedCommand`, `:14735-14766`). If the target is live (`preparing`, `starting` or
   `running`, `isLiveRun` `:895`) and Stop hasn't reached it (`query::stop_reached`), interrupt it
   with reason "Skipped compaction to send a queued message". Reuse `run::interrupt` on the same
   `ctx`. T3 ignores a failed interrupt and keeps the move (`:14785-14794`). Kiln can ignore the `Err` too:
   `run::interrupt` returns every error before its first emit (`decide/run.rs:24-155`). Emit the
   moves **before** the interrupt, because interrupting a target that never reached its provider
   starts the head of the queue at once.
6. `queuedRun.freshContext == true`: "A message that starts a fresh session can't steer the current turn."
7. `queuedRun.outputSchema` is set: "A message that asks for a result can't steer the current turn."
8. **The message is a slash command** (`query::is_slash_command`): move first, as in 5, **without**
   interrupting. T3 interrupts only for a `/goal` whose provider has a goal driver
   (`:12368-12400`). Kiln has no goal driver, so a `/goal` is a plain slash command here. This is
   T3's behaviour for a provider without one (`:12310-12315`). Fixture: `Steering.test.ts:4210-4240`.
9. **The target is not ready** (`preparing`, `starting`, or `running` with no running provider turn
   for its active attempt) and Stop hasn't reached it. T3 parks the steer here
   (`steerWhenReadyRunId`, `:12403-12440`) for a caller without a limit, and refuses a limited
   caller (`limitForbidsParkedSteer`, `:6136-6145`). **Kiln refuses every caller** with T3's text,
   "The current turn is not running yet. Try again once it is." Parking is out of scope (Open
   question 1).
10. Otherwise, cancel the queued run and steer its message into the target, as one plan:
    - `cancel_queued_run` (`queue.rs:232`). It emits `run.updated` (`cancelled`, `queuePosition:
      null`, `completedAt`), `run-attempt.updated` (`cancelled`) and `node.updated` (`cancelled`), in
      T3's order (`:12441-12482`).
    - Steer the target, with the checks of `dispatchSteerIntoRun` (`:6585-6670`), in order:
      - "Target run {id} was not found."
      - the target's message is `/compact` or `/logout`: "Wait for context compaction to finish
        before steering the thread." / "Wait for sign-out to finish before steering the thread."
        (`:6606-6617`; here only `/logout` can reach it, since 5 handles `/compact`)
      - "Target run {id} has no root node."
      - "Target run {id} is {status} and cannot be steered." (`CannotSteer`)
      - "Target run {id} is stopping and cannot be steered."
      - "Provider thread {id} has no active provider session for steering."
      - "No running provider turn found for active run {id}."
      - then the provider's steering capability. Kiln does active steering only; a provider without
        it is refused as `message::steer` does today.
    - Re-emit the **same** message (same id) with `runId`/`nodeId` set to the target and `createdAt` and
      `updatedAt` set to now (`:6724-6748`). It keeps `text`, `attachments`, `context`, `createdBy`,
      `creationSource`, `scheduledTaskId`, `senderThreadId`, `linkedSender` and `idleCompaction`.
      `followsThreadSelection` is dropped. Then emit a `user_message` turn
      item on the target with `inputIntent: "promoted_queued_to_steer"`
      (`InputIntent::PromotedQueuedToSteer`, `:6773-6777`). Then enqueue `ProviderTurnSteer` for that
      message id.
    - Any rejection drops the whole plan, so the run stays queued. Fixture:
      `Steering.test.ts:3411-3460`: after `run.interrupt {holdQueue:true}`, the promote fails, and the
      run stays `queued` with `queueHeld: true`.

**Refactor `message::steer`.** Split its body into `steer_into_run(ctx, target_id, message:
ConversationMessage, intent: InputIntent, effect_key: String)`. `message.dispatch` builds a new
message and passes `InputIntent::Steer`. Promote passes the queued message and
`PromotedQueuedToSteer`. Keep the current effect key `effect:{commandId}:provider-turn.steer:{messageId}`
for both. T3 suffixes the key with the provider turn id (`:6868`); the key isn't on the wire.

**Model selection.** T3 steers with the queued run's selection (`queuedRunModelSelection`) and may
emit `thread.model-selection-updated` (`:6835-6858`). It restarts the turn when the selection must
apply at once. Kiln's steer effect ignores `model_selection` (`kiln-server/src/effects.rs:415-419`).
So: if the queued run's provider instance (`queue.rs` `queued_instance`) differs from the target run's,
reject with `Rejection::Unsupported("provider switching")`, as `message.dispatch` does. A
model-only difference steers on the target's current selection. Fixture `Steering.test.ts:2972-3005`
is therefore out of scope.

### Domain: `queued-run.edit` gap

T3 refuses to edit an automatic delivery: "Automatic completion deliveries cannot be edited."
(`Orchestrator.ts:12743-12751`, `delegatedCompletion` or `notification`). Kiln's `queue::edit`
doesn't check this, and once agents can edit queues it matters. Add the check after `queued_run`.
The other `edit` texts already match: the empty-text check comes first, then "Run {id} is not
queued." (`:12714-12731`).

### `T3Api` seam

Add one method with an "unsupported" default, like the others in `api.rs`:

```rust
/// `t3_queue` after access and write-field checks. Returns `{items, nextCursor}`, an entry or
/// `{sequence}`.
async fn queue(&self, caller: &CallerContext, input: QueueInput) -> ToolResult;
```

`QueueInput { action: QueueAction, thread_id: Option<ThreadId>, queued_run_id: Option<RunId>, text:
Option<String>, before_run_id: Option<Option<RunId>>, target_run_id: Option<RunId>, cursor: u64,
limit: u64 }` goes in `input.rs`. Use a double option for `beforeRunId`, so that absent and `null`
stay apart. The tool layer fills `cursor` (default 0) and `limit` (default 20, clamped to 100). It
also runs the write-field checks. `kiln-server` (a new `mcp_queue.rs`, or next to
`thread_organize_impl` in `mcp_manage.rs`) resolves the target, reads the projection, checks
limits, the sign-out edit rule and turn modes, and dispatches. Mirror it in `FakeT3Api` (`fake.rs`).

## Testing Decisions

Test behaviour through the MCP surface and the domain's public `decide`, not internals.

- **Seam 1, the tool layer (`kiln-mcp`, `FakeT3Api`; prior art `tests/errors.rs`, `tests/http.rs`):**
  - The definition lists for an outside client and a thread caller, in the upstream position. The
    registry test is updated. The ignored oracle diff (`tests/oracle.rs`) covers it against a real
    server.
  - Each argument error in the table, word for word. `limit: 500` reaches the fake as 100, and
    `limit: 7` as 7 (`McpHttpServer.test.ts:817-840`).
  - `null` handling: `queuedRunId: null` gives "needs \`queuedRunId\`". `threadId: null` reaches the
    fake as `None`. `beforeRunId: null` reaches it as `Some(None)`.
  - Write-field order: `{edit}` gives "needs \`queuedRunId\`", then `{edit, queuedRunId}` gives
    "needs \`text\`", `{reorder, queuedRunId}` gives "needs \`beforeRunId\`", and
    `{promote_to_steer, queuedRunId}` gives "needs \`targetRunId\`". The fake is never called.
    `{read}` with no `queuedRunId` **does** reach the fake (its check is server-side).
  - A read-only client: `list` and `read` reach the fake, and every write gets `capability_denied`,
    including `{"action":"cancel"}` with no `queuedRunId`. A credential without `orchestration` is
    refused for all actions.
  - Forwarding with links off gives `LINKED_ENVIRONMENTS_OFF` for `list` and `cancel`.
  - `schema_errors` unit tests for the two shared wording fixes, on `t3_thread_list` too.
- **Seam 2, the server end to end (`kiln-server/tests`, real MCP over HTTP as in `mcp_manage.rs`;
  fake provider as in `orchestration_flow.rs`).** Start a long turn ("first"), then queue messages
  with `message.dispatch {dispatchMode: queue_after_active}`, as T3's `Steering.test.ts` harness
  does (`:2985-2997`):
  - `list` returns entries in send order, with `queuedRunId`, `text` and `truncated:false`. Paging:
    with 3 queued and `limit: 2` you get 2 items and `nextCursor: 2`. Then `cursor: 2` gives 1 item
    and `nextCursor: null`.
  - `list`/`read` truncation: a 1500-char message is cut to 1000 (`truncated: true`) by `list` and
    returned whole by `read`. A 20000-char message is cut to 16000 by `read`. Use a multibyte
    character at the boundary to prove that the cut counts code points.
  - `read` of an unknown or already-started run gives "The queued message was not found.". `{read}`
    with no `queuedRunId` gives "needs \`queuedRunId\`", **after** `threadId: "nope"` has already
    given "The thread was not found.".
  - `edit` with text "Edited" replies `{sequence}`. The message text changes and the attachments
    are kept. `edit` with text " /LOGOUT " on a run with no attachments gives the sign-out
    refusal; on a run with an image it succeeds (`core.test.ts:590-640`).
  - `cancel` gives `{sequence}`. The run, attempt and node end `cancelled`. A second cancel gives
    `orchestration_error` "Run … is not queued.".
  - `reorder` of the third run before the first: `list` order becomes 3, 1, 2. Then `beforeRunId:
    null` sends it to the end. A held queue stays held after a reorder, and `queue.resume` starts
    the new head (`runtimeLayer.test.ts:11604-11625`).
  - `promote_to_steer` into the running turn gives `{sequence}`. The fake provider receives exactly
    one steer, with the queued text (`Steering.test.ts:2972-3005`). The run is `cancelled`, and the
    target has a `user_message` item with `inputIntent: "promoted_queued_to_steer"` and the queued
    message's id. Later `list` calls omit it.
  - `promote_to_steer` after `run.interrupt {holdQueue:true}` on the target fails. Nothing is
    steered, and the run stays queued and held (`Steering.test.ts:3411-3460`).
  - `promote_to_steer` of a queued `/context` moves it first and steers nothing
    (`Steering.test.ts:4210-4240`: the queue reads `["/context", "queued"]`).
  - `promote_to_steer` into a target whose turn started above the caller's limits gives the
    escalation refusal, and the run stays queued. `list` on the same thread still succeeds.
  - Omitted `threadId` targets the caller's own thread. From an outside client it gives
    `target_required`.
- **Seam 3, the domain (`kiln-domain` decider tests, `decide` on a projection):**
  - Reorder: the exact `run.updated` set and positions for a move forward, a move back and a move to
    the end (`null`). A no-op emits nothing. Each of the three refusals, with an automatic run
    queued (`DelegatedCompletionDelivery.test.ts:4238-4270` is the T3 scenario for a child that
    queues for itself).
  - Delivery order: a completion requested between two user messages starts between them. A
    reorder keeps completions ahead (positions 1..k).
  - Promote: each refusal 1-4, 6, 7, 9, plus the steer-time refusals, with nothing emitted. The
    compaction path (5) emits the move and a `run_interrupt_request` item. The slash path (8)
    emits only the move. The steer path (10) gives the event order above and one
    `ProviderTurnSteer` effect. A cross-instance queued run is refused as provider switching.
  - Edit: an automatic delivery is refused.
  - `promote_steers` agrees with the decider: with a provider that can steer, it is true exactly
    when the plan holds a `ProviderTurnSteer`.
- **Desktop:** no new UI. The existing steer button now succeeds. One `kiln-app` test that the
  mapped command is accepted end to end is enough if a harness exists; otherwise seam 2 covers it.

## Out of Scope

- **Parked steers** (`steerWhenReadyRunId`): parking at promote time, delivery when the provider
  turn starts (`deliverDeferredSteers`, `Orchestrator.ts:17235-17280`), and `queued-run.edit`
  clearing a parked steer (`:12791-12800`). Kiln refuses instead (branch 9).
- Steering by interrupt-and-restart (`decideSteeringExecution` → `interrupt_restart`,
  `CommandPolicy.ts:320-342`), and steering that applies a new model or provider.
- `/goal` drivers and their stop rules (`goalCommandStopsActiveRun`).
- The `ensureSteeringMessage` length check after quote expansion (`Orchestrator.ts:6514-6548`).
  Kiln's `message.dispatch` steer has no such check either.
- Disposing a delegated-completion cohort when its queued wake is cancelled
  (`Orchestrator.ts:12626-12638`), and the guest-share update on cancel. These are pre-existing
  `queued-run.cancel` gaps that this tool doesn't widen.
- Guest messages ("A guest's message cannot be edited. Cancel it instead.") and `outputRequestProblem`
  on edit.
- Null-as-absent decoding for tools other than `t3_queue` (Open question 2).
- Handoff analytics for `t3_queue` (`McpHttpServer.ts:1062-1066`, `core.test.ts:590`).
- Desktop reorder UI (`docs/reference/composer.md:86` still lists it as deferred).

## Further Notes

### Wire facts not settled from source or the oracle

1. **Success envelopes.** Every success needs a thread with a running provider turn and a queue,
   which the bare oracle can't produce. The shapes come from source (`tools.ts:105-109`,
   `handlers.ts:34-48`). They are assumed to use the same envelope as other tools with no
   `outputSchema` (`structuredContent` plus the text copy), as ORC8 assumes.
2. **Key order of a list entry.** `queueEntry` builds `{queuedRunId, text, truncated}` in that
   order, and Effect encodes struct fields in schema order (the same order). It is very likely,
   but unobserved.
3. **Explicit `null` for every tool.** `decodeAsAdvertised` is applied to every tool, but only
   `t3_queue`'s behaviour was probed.

### Open questions

The spec assumes the recommended answer to each.

1. **Park a steer into a turn that isn't running yet, or refuse it?** Recommended: refuse, with T3's
   own text for a limited caller. This diverges from T3 for full-access MCP callers and for the
   desktop and mobile apps, whose steer T3 would park; the message stays queued and they can retry.
   Parking needs
   delivery on turn start in `ingest::turn_started` (`kiln-domain/src/ingest.rs:203`, where `Ctx`
   applies events as it emits them), plus the edit-clearing rule. It is a separate ticket.
2. **Decode `null` as absent for every tool, or only `t3_queue`?** Recommended: only `t3_queue`
   here. T3 does it for all tools, but some Kiln tools may have `NullOr` fields where `null`
   carries meaning. A cross-tool ticket should list them first.
3. **Implement the completion interleaving now?** Recommended: yes. `list` promises "send order",
   and `reorder` positions are computed over that order. It also changes when Kiln starts a queued
   wake. That change matches T3.
