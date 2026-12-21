# ORC8: MCP tool `t3_pending_request`

Status: ready for an agent. Crates: `kiln-mcp` (definition, access, dispatch), `kiln-server`
(handler), `kiln-domain` (one fix to how answers are stored). No protocol change.
Background: `docs/reference/mcp-and-peers.md` §2.5, `docs/reference/orchestration.md` §1.7,
`docs/reference/providers.md` (Claude `AskUserQuestion`, Codex `item/tool/requestUserInput`, ACP).

T3 references are to `/Users/matthew/Projects/reference/t3code`, abbreviated:
`tools.ts` = `apps/server/src/mcp/toolkits/thread/tools.ts`, `handlers.ts` = `…/thread/handlers.ts`,
`access.ts` = `apps/server/src/mcp/McpToolAccess.ts`, `threadAccess.ts` = `apps/server/src/mcp/threadAccess.ts`,
`core.test.ts` = `apps/server/src/mcp/toolkits/core.test.ts`, `Orchestrator.ts` =
`apps/server/src/orchestration-v2/Orchestrator.ts`.

## Problem Statement

An agent that delegates work can't see or answer a question its child asks. When a child thread
asks the user something (Claude `AskUserQuestion`, a Codex `requestUserInput`, an Antigravity or ACP
question), the child is blocked. `delegate_task` and `task_status` already report
`hasPendingQuestion` and tell the parent to "Answer via `t3_pending_request` on `childThreadId`"
(`crates/kiln-mcp/src/definitions.json:679`). Kiln doesn't offer that tool, so only the user can
unblock the child. An outside MCP client connected to Kiln can't answer either, and a Kiln agent
linked to a real T3 server has no way to call T3's tool through us.

What Kiln has today:

- The domain decides `runtime-request.respond` (`crates/kiln-domain/src/decide/run.rs:233`). It
  resolves the request, fills `questionAnswer` on the turn item and enqueues the
  `runtime-request.respond` effect. The effect worker passes `answers` unchanged to the live
  provider session (`crates/kiln-server/src/effects.rs:1037`).
- The desktop app answers questions by sending exactly this command, with `decision` absent and
  `answers` a map of question id to string or string array (`crates/kiln-app/src/client/map.rs:1985`,
  `crates/kiln-app/src/model/question.rs:62`).
- The MCP layer has one access level per tool (`crates/kiln-mcp/src/tools.rs` `TABLE`). T3 picks
  this tool's access level per call.

## Solution

Add `t3_pending_request` as T3 advertises and runs it. `list` returns the ids of a thread's pending
user-input questions. `read` returns one question set. `respond` answers it by dispatching the same
`runtime-request.respond` command the UI sends, so the answer reaches the provider by the same path.
Approval requests never appear in `list`. `read` and `respond` report one as "not found", so the
tool can't approve anything.

## Implementation Decisions

### Definition (`definitions.json`)

Captured from `t3 serve` v0.1.14 `tools/list` (isolated oracle, OAuth outside client). It matches
`tools.ts:113-147` exactly. There is **no `title`** (no `Tool.Title` annotation) and **no
`outputSchema`**. Insert it right after `t3_thread_organize`, as upstream orders it (`organize`,
`pending_request`, `queue`), and add it to the registry-order test in `tools.rs`.

```json
{"name": "t3_pending_request", "description": "Pending user questions in a thread. Omit `threadId` for this thread. list: their ids; approvals are not listed. read: one by `requestId`. respond: answer one with `answers`; this cannot approve a permission request.", "inputSchema": {"type": "object", "properties": {"action": {"type": "string", "enum": ["list", "read", "respond"]}, "environmentId": {"type": "string"}, "threadId": {"type": "string"}, "requestId": {"type": "string"}, "answers": {"type": "object"}}, "required": ["action"]}, "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true}}
```

`answers` is `ProviderUserInputAnswers` = `Record<string, unknown>`
(`packages/contracts/src/providerPolicy.ts:92`). The input schema does not check the values.

Argument errors, as returned by the oracle. They are JSON-RPC `-32602` and the existing
`schema_errors` produces them:

| Arguments | Error message |
|---|---|
| `{"action":"bogus"}` | `Invalid parameters for tool 't3_pending_request': Expected "list" \| "read" \| "respond"\n  at ["action"]` |
| `{"action":"respond","answers":"x"}` | `… Expected object \| null\n  at ["answers"]` |
| `{"action":"list","extra":1}` | `… Unknown argument "extra". Accepted arguments: action, environmentId, threadId, requestId, answers.` |

### Access: chosen per call (`either`, `handlers.ts:265-303`)

- `list` and `read` use `reads` (`access.ts:150`). `respond` uses `writesThread`, which is
  `writesThreads` over `[threadId]` (`handlers.ts:107-109`, `access.ts:223-258`). Visibility is
  everyone, including outside clients (there is no `EnabledWhen`). The capability is
  `orchestration` (`readCaller`, `threadAccess.ts:128-136`).
- **New seam in `kiln-mcp`:** replace the single `Access` with one that the tool layer resolves
  from the arguments, after schema validation and before both the local and the forwarding
  checks. For `PendingRequest` it is `Reads` unless `action == "respond"`, then `WritesThreads`.
  Make it a function such as `Tool::access_for(&Map) -> Access` with a match on `ToolId`, not a
  general combinator (YAGNI). `t3_queue`, `t3_thread_configure` and `t3_thread_transfer` will
  reuse it.
- What `respond` checks, in T3's order, before the handler body runs (`access.ts:139-143`,
  `:223-243`):
  1. Read-only client: `capability_denied` "This tool changes the environment, and this MCP client
     was approved for read-only access." (`access::check` already does this for `WritesThreads`.)
  2. Calling thread deleted or missing: `thread_not_found` "The calling thread was not found."
     The calling thread must also be live: `parent_not_active` "The calling provider no longer owns
     an active thread run." (`threadAccess.ts:210-221`). Reuse
     `kiln-server/src/mcp_projects.rs:27` `assert_live_caller`. Expose it as a `T3Api` method used
     by both the local and the forwarding path, generalising `assert_live_project_caller`.
     Outside clients skip it.
  3. When `threadId` is given and is not the caller's own thread, and that thread exists:
     `assert_target_within_limits` plus the link fence (`within_limits`,
     `kiln-server/src/mcp_manage.rs:25`). A missing target is not refused here. The handler
     reports it as not found.
- `environmentId` naming another environment forwards the call after these checks, as for other
  tools (`list`/`read`: no check; `respond`: steps 1-2). With links off it is refused with the
  existing `LINKED_ENVIRONMENTS_OFF` text (the oracle confirmed the same text for every action).

### Arguments and target, in order (`handlers.ts:70-110`, `:265-303`)

`required(value, name)` fails with `invalid_request` "This action needs \`<name>\`." Checks run in
this order; the oracle confirmed it (for example, `{"action":"read","threadId":"nope"}` gives
"needs \`requestId\`", not "thread not found"):

1. `read` and `respond`: `requestId` is required. `respond` then also requires `answers`.
2. Target thread: `threadId`, or else the caller's own thread. An outside client with no `threadId`
   gets `target_required` "Pass threadId: this MCP client is not running inside a T3 thread."
   (`target_thread`, `mcp_manage.rs:40`, already uses this text).
3. A missing or deleted thread gives `thread_not_found` **"The thread was not found."** This is T3's
   base text (`threadAccess.ts:271-276`), not Kiln's usual "Thread {id} was not found.". The oracle
   returned exactly this, with no hint, for `threadId: "nope"` with links off.

### Actions

**`list`** gives `{"requestIds": [...]}` (`handlers.ts:269-276`): each runtime request in the target
thread with `kind == user_input` and `status == pending`, ordered by `createdAt` then id. That is
T3's SQL order (`ProjectionStore.ts:4589`). Approvals (`command`, `file-change`, `file-read`,
`permissions`, …), `dynamic_tool_call` and `auth_refresh` are left out. An empty list is
`{"requestIds": []}`.

**`read`** gives `{"requestId", "questions"}` (`handlers.ts:277-279`). `readQuestion`
(`handlers.ts:70-97`) finds both:

- the runtime request with that id **and `kind == user_input`**, and
- the turn item of type `user_input_request` with that `requestId`.

If either is missing, the reply is `invalid_request` "The pending user-input request was not
found." **This is how approvals are refused:** an approval's id fails the kind test, so it is
reported exactly as an unknown id. If the request is not pending:

- `resolved` gives `invalid_request` "The user-input request was already answered."
- `expired` or `cancelled` gives `invalid_request` "The user-input request is no longer pending
  (<status>)."

`questions` is the item's array as stored, with each question's fields `id, header, question,
options[{label, description, value?, preview?}], multiSelect?, allowCustomAnswer?, initialAnswer?,
required?` (`tools.ts:113-129`). Kiln's `UserInputQuestion` (`kiln-protocol/src/orchestration/
turn_item.rs:260`) already serializes this shape. Absent optionals are omitted, and option
`preview` is kept.

**`respond`** (`handlers.ts:281-301`) runs `readQuestion` exactly as `read` does, with the same
errors. It then dispatches the command below and replies `{"sequence": <n>}`
(`OrchestrationV2DispatchCommandResult`):

```json
{"type": "runtime-request.respond", "commandId": "mcp:<uuid v4>", "threadId": "<target>", "requestId": "<id>", "answers": {...}}
```

The command has no `decision`, `feedback` or `attachmentsByQuestionId`. `commandId` follows
`newCommandId` (`threadAccess.ts:299-302`), so it is fresh on every call, and a repeated call is
refused as "already answered".

Dispatch failures map as T3's `dispatchFailure` does (`threadAccess.ts:104-120`): a domain
rejection becomes `orchestration_error`, its text cut to 1000 characters. Any other failure becomes
`orchestration_error` "The operation could not be completed.". After `readQuestion` passes, the
rejections still reachable are a race to answer and `not_resumable` (T3 gives the provider's
reason; Kiln's `Rejection::RequestNotResumable` text is the same).

**Turn-mode check (T3 runs it inside dispatch, `Orchestrator.ts:11785-11800`):** when the request is
live, the answer goes into the turn that asked. T3 refuses it if that turn's `startedModes` are
broader than the caller's limits. It takes `startedModes` from the run's active attempt, and when
none is recorded it assumes `full-access`/`default` (`:6125-6132`). The refusal is
`runtime_mode_escalation_denied` or `interaction_mode_escalation_denied` with "Thread <id> now runs
in <runtime>/<interaction> mode, above this caller's. Its user changed it while this call ran."
(`access.ts:260-267`). The kiln-domain decider has no caller, so the `kiln-server` handler makes
this check just before dispatch. It reads the request's node → run → active attempt
`started_modes` (`kiln-protocol/src/orchestration/run.rs:181`). This check also applies to the
caller's own thread.

### Same path to the provider as a UI answer

The tool dispatches the same `Command::RuntimeRequestRespond` as `kiln-app` (`decision: None`,
`answers: Some`). From there both go through one path: `decide/run.rs::respond` →
`Effect::RuntimeRequestRespond` → `effects.rs::respond` → `live.respond(RuntimeRequestResponse)`.
Each adapter then maps the answers itself:

| Adapter | Mapping (Kiln) |
|---|---|
| Claude | `allow` with `updatedInput {questions, answers}`; each answer is a string and arrays are joined with ", " (`kiln-providers/src/claude/turn.rs:950-1095`, T3 `claudeSdkUserInputAnswers`) |
| Codex | `{answers: {<native id>: {answers: [strings]}}}` (`codex/turn.rs:997-1009`) |
| ACP / Antigravity question | one string, or a one-element array, matched to an option id or unique label (`acp/turn.rs:567-579`, `:1004`). Antigravity questions arrive as permission requests but are recorded as `user_input`, so they are listed and can be answered |
| ACP elicitation form | `form.respond(answers)` (`acp/elicitation.rs:324`) |

**One gap to fix in `kiln-domain` (needed for parity with the UI path too):** T3's decider decodes
`user_input` answers as `Record<string, string | string[] | {answers: string[]}>` and stores
`{answers: [...]}` as the bare array (`Orchestrator.ts:733-742`, `:11812-11820`). Any other value
fails the dispatch with a schema cause, which `dispatchFailure` turns into "The operation could not
be completed.". Kiln stores and forwards `answers` unchanged. An agent writing Codex's native shape
`{"q": {"answers": ["A"]}}` today reaches Claude as the JSON text `{"answers":["A"]}`, reaches Codex
as one JSON-text answer, and cancels an ACP question.

In `decide/run.rs::respond`, for `kind == UserInput`, normalise `{answers: [...]}` values to arrays
before storing them and before the effect. Reject other values with a new rejection, for example
`Rejection::InvalidAnswers`. The MCP handler maps that rejection to "The operation could not be
completed.". This applies to every client that answers, which is T3's behaviour.

### `T3Api` seam

Add one method with an "unsupported" default, like the others in `api.rs`:

```rust
/// `t3_pending_request` after access checks and required-field checks. Returns the action's
/// result (`{requestIds}`, `{requestId, questions}` or `{sequence}`).
async fn pending_request(&self, caller: &CallerContext, input: PendingRequestInput) -> ToolResult;
```

`PendingRequestInput { action: PendingRequestAction, thread_id: Option<ThreadId>, request_id:
Option<RuntimeRequestId>, answers: Option<Map<String, Value>> }` goes in `input.rs`. The tool layer
runs the required-field checks (they are pure and come before any lookup). `kiln-server` resolves
the target, finds the question, checks limits and turn modes, and dispatches. Mirror it in
`FakeT3Api` (`fake.rs`).

## Testing Decisions

Test behaviour through the MCP surface, the replies and the commands that leave, not internals.

- **Seam 1, the tool layer (`kiln-mcp`, `FakeT3Api`, prior art `tests/errors.rs` and `tests/http.rs`):**
  - The definition lists for both an outside client and a thread caller, at the position after
    `t3_thread_organize`. The registry test is updated. The oracle definitions diff
    (`tests/oracle.rs`, ignored by default) covers it against a real server.
  - The three argument errors above, word for word.
  - `{"action":"read"}` and `{"action":"respond"}` give "This action needs \`requestId\`.". Then
    `respond` with a `requestId` gives "needs \`answers\`". The fake is never called.
  - A read-only client: `list` and `read` reach the fake, `respond` is refused with
    `capability_denied`. A credential without `orchestration` is refused for all three
    (`core.test.ts:127-152` does the same check for `t3_thread_organize`).
  - Forwarding with links off gives the `LINKED_ENVIRONMENTS_OFF` text, for `list` and `respond`.
- **Seam 2, the server end to end (`kiln-server/tests`, real MCP over HTTP as in `mcp_manage.rs`;
  fake provider with `Step::AwaitResponse` and `responses()` as in `orchestration_flow.rs`):**
  add a `question_then_reply` step helper next to `approval_then_reply`
  (`tests/support/fake_provider.rs:601`). Use the fixture questions from `core.test.ts:233-241`:
  `{id:"post", header:"Review", question:"Post it?", options:[{label:"Post", description:"Publish the draft", preview:"Full proposed text"}]}`.
  - `list` on a thread with one pending question and one pending command approval returns only the
    question's id.
  - `read` returns `{requestId, questions}` equal to the fixture, with `preview` kept
    (`core.test.ts:228-312`).
  - `read` and `respond` on the approval's id give "The pending user-input request was not found.".
    The provider receives nothing and the approval stays pending.
  - `respond {answers:{post:"Post"}}` gives `{sequence}`. The fake provider then receives exactly
    one `RuntimeRequestResponse {request_id, decision: None, answers: {post:"Post"}}`, the same
    value the desktop app's `RespondToQuestion` produces. The turn continues, and the turn item has
    `questionAnswer`.
  - Answering again gives "The user-input request was already answered.". An unknown id gives "The
    pending user-input request was not found." (`core.test.ts:154-226`, with `answers: {size:
    "large"}`). Neither dispatches.
  - `threadId` omitted from a thread caller targets its own thread. From an outside client it gives
    `target_required`. An unknown `threadId` gives "The thread was not found.".
  - `respond` into a thread above the caller's limits gives the escalation refusal. `list` and
    `read` on it succeed.
- **Seam 3, the domain (`kiln-domain` decider tests):** a `user_input` respond with
  `{q:{answers:["A","B"]}}` stores and enqueues `{q:["A","B"]}`. A value such as `{q: 3}` is
  rejected and nothing is emitted. Approvals are unaffected.
- No new live-provider tests: the adapters' answer mapping is unchanged and already covered.

## Out of Scope

- Answering a `message`-capability request (T3 turns the answers into a new user message,
  `Orchestrator.ts:11829-11904`). Kiln never creates one, and its decider already rejects it as
  unsupported. T3 creates them only in provider runtime recovery
  (`ProviderRuntimeRecoveryService.ts:672`).
- `attachmentsByQuestionId`: the tool has no such argument.
- The `threadNotFound` hints ("Did you mean …", the thread-link and linked-environment hints,
  `threadAccess.ts:66-100`). Kiln's other tools lack them too. That is a separate cross-tool
  ticket.
- T3's `DelegatedTaskQuestionReactor`, which wakes the parent with "Read it with t3_pending_request
  action read …" (`orchestration-v2/DelegatedTaskQuestionReactor.ts:51`).
- Handoff analytics (`INPUT_TARGET_ACTIONS`, `McpHttpServer.ts:1062-1066`).
- `t3_queue`, `t3_thread_configure`, `t3_thread_transfer` (they will reuse the per-call access
  seam).
- The deployment-wide `runtimeModeCeiling` narrowing in T3's turn-mode check (`narrowToCeiling`).
  Kiln has no administrator ceiling.

## Further Notes

### Wire facts not settled from source or the oracle

1. The success envelope for `read`/`list` with no `outputSchema`: T3's test reads
   `structuredContent` (`core.test.ts:249`), and Kiln's `tool_result` already sends both
   `structuredContent` and the text copy. The oracle could not show a success here: a pending
   question needs a running provider. Assumed to be the same envelope as the other tools without an
   output schema.
2. Exact JSON key order of `read`'s questions when Effect encodes them (schema field order versus
   stored order). Kiln's struct order matches the schema order (`tools.ts:113-129`), which is the
   likely answer.

### Open questions

The spec assumes the recommended answer to each.

1. **Normalise answers in the domain (this ticket) or leave it for later?** Recommended: here.
   Without it, the most natural shape an agent writes (Codex's) is silently mangled for Claude and
   ACP.
2. **Add the live-caller check to `respond` only, or to every `WritesThreads` tool?** Recommended:
   `respond` only here. `t3_thread_organize` and the others missing it is a separate gap.
