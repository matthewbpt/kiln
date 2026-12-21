# ORC9: MCP tool `t3_thread_configure`

Status: ready for an agent. The provider switch is ticket ORC12, specified in
`docs/specs/ORC12-t3-provider-switch.md`; this spec is phase 1 only.
Phase 1 crates: `kiln-mcp` (definition, access, arguments), `kiln-server` (handler, session),
`kiln-protocol` (`ModelSelection` decoding), `kiln-providers` (apply a new model to an open session).
Background: `docs/reference/mcp-and-peers.md` §2.5, `docs/reference/orchestration.md` §2,
`docs/reference/providers.md`. ORC8 (`docs/specs/ORC8-t3-pending-request.md`) defines the per-call
access seam, the live-caller check and the target rules reused here.

T3 references are to `/Users/matthew/Projects/reference/t3code` (1068d8a6), abbreviated:
`tools.ts` / `handlers.ts` = `apps/server/src/mcp/toolkits/thread/…`, `access.ts` =
`apps/server/src/mcp/McpToolAccess.ts`, `threadAccess.ts` = `apps/server/src/mcp/threadAccess.ts`,
`modes.ts` = `apps/server/src/mcp/delegatedTaskModes.ts`, `core.test.ts` =
`apps/server/src/mcp/toolkits/core.test.ts`, `v2/` = `apps/server/src/orchestration-v2/`,
`budget.ts` = `packages/provider-core/src/server/handoffBudget.ts`. "Oracle" = an isolated
`t3 serve` v0.1.14 called as an outside MCP client.

## Problem Statement

An agent can't see which provider, model and modes a thread runs with, or change its model. Kiln
doesn't offer T3's `t3_thread_configure`.

What Kiln has today:

- `thread.model-selection.set` with the same instance updates the thread and emits
  `thread.model-selection-updated` (`crates/kiln-domain/src/decide/thread.rs:851`).
- Another instance is rejected with "provider switching is not supported yet." there and in
  `message.dispatch` (`decide/message.rs:47-51`). `provider.switch` exists on the wire
  (`kiln-protocol/src/orchestration/command.rs:577`), but the decider doesn't handle it.
- **A stored model change doesn't reach an open session.** `session_for` reuses the live session
  when instance and cwd match, and ignores the model (`kiln-server/src/effects.rs:745-748`).
  `TurnInput` has no model (`kiln-providers/src/provider.rs:300`), and Claude, Codex and ACP fix the
  selection when the session opens. So the new model only applies once the session is reopened. This
  comes from reading the code; it hasn't been reproduced in a running app. The app's model picker
  would have the same problem. Without a fix, the tool would report success and change nothing.

## Phase 1: the tool

### Definition (`definitions.json`)

Captured from the oracle; it matches `tools.ts:150-167`. There is no `title` and no `outputSchema`.
Insert it right after `t3_thread_search` and before `t3_thread_organize` (the order in
`ThreadToolkit`), and update the registry-order test in `tools.rs`.

```json
{"name": "t3_thread_configure", "description": "Read a thread's provider, model, and modes, or set its provider, model, and options with `modelSelection`. Omit `threadId` for this thread. Permission modes stay. Values from `orchestrator_capabilities`.", "inputSchema": {"type": "object", "properties": {"environmentId": {"type": "string"}, "threadId": {"type": "string"}, "modelSelection": {"type": "object", "properties": {"provider": {}, "instanceId": {}, "model": {}, "options": {"type": "object"}}, "required": ["model"]}}}, "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true}}
```

### Arguments

T3 accepts more than the advertised schema says (`packages/contracts/src/modelSelection.ts`,
`model.ts:73-94`). Kiln validates against the advertised schema, which would refuse array options,
so this tool needs its own `modelSelection` check, like `project_args::validation_input`. All rows
come from the oracle:

| Input | Result |
|---|---|
| `threadId: null`, `modelSelection: null` or `options: null` | treated as absent (`modelSelection: null` is a read) |
| `options: {"reasoningEffort":"high"}` | stored as `[{"id":"reasoningEffort","value":"high"}]` |
| `options: {"a":"  x ","b":true,"c":3,"d":"  "}` | `[{"id":"a","value":"x"},{"id":"b","value":true}]`: trimmed; other types and blanks dropped |
| `options: [{"id":…,"value":…}]` | stored as given |
| `provider` without `instanceId` | used as the instance id |
| `model: "  gpt-6.2-sol "` | trimmed |
| unknown key inside `modelSelection` | ignored |

Violations are JSON-RPC `-32602`, "Invalid parameters for tool 't3_thread_configure': …":

| Input | Text after the prefix |
|---|---|
| no `model` | `Missing key\n  at ["modelSelection"]["model"]` |
| blank `model` | `Expected a non-blank string\n  at ["modelSelection"]["model"]` |
| no `instanceId`/`provider`, or not a string | `Expected string\n  at ["modelSelection"]["instanceId"]` |
| `instanceId: "bad id!"` | `Expected a string matching the RegExp ^[a-zA-Z][a-zA-Z0-9_-]*$\n  at ["modelSelection"]["instanceId"]` |
| `modelSelection: "x"` | `Expected object \| null\n  at ["modelSelection"]` |
| `options: "x"` | `Expected array \| object \| null \| null\n  at ["modelSelection"]["options"]` |
| `options: [{"id":"a","value":3}]` | `Expected string \| boolean\n  at ["modelSelection"]["options"][0]["value"]` |
| `extra: 1` | `Unknown argument "extra". Accepted arguments: environmentId, threadId, modelSelection.` |

Put the trimming and the object-to-array conversion in `ModelSelection`'s `Deserialize`
(`kiln-protocol/src/orchestration/common.rs:113`), where T3 has them, so every command gets them.
`provider_model_selection` (`effects.rs:1564`) silently ignores object options today.

### Access

`either` (`handlers.ts:223-264`), through ORC8's seam: `Tool::access_for` gives `Reads` when
`modelSelection` is absent or null, else `WritesThreads`. Visibility: everyone. Capability:
`orchestration`. If ORC8 hasn't landed, add the seam exactly as ORC8 describes.

- **Read:** no limit check, so a caller can read a thread above its own modes.
- **Write:** ORC8's `respond` order: read-only client, live caller, then the limits and link fence of
  another existing thread (`access.ts:223-258`).
- With `environmentId`, the call is forwarded after those checks. With links off it gets the existing
  `LINKED_ENVIRONMENTS_OFF` text, for reads and writes.

Target errors are ORC8's: `target_required` "Pass threadId: this MCP client is not running inside a T3
thread.", then `thread_not_found` "The thread was not found." (both confirmed for read and write).

### Read

Returns the thread's own stored values (`handlers.ts:225-236`), not those of a running turn:

```json
{"threadId": "…", "modelSelection": {"instanceId": "codex", "model": "gpt-6.1-terra"}, "runtimeMode": "auto", "interactionMode": "default"}
```

`options` is omitted when there are none. The envelope has both the text and `structuredContent`.

### Set

In order, after the target is found:

1. **Agent-mode refusal** (`modes.ts:107-127`). Unless the caller's runtime mode is `full-access`,
   picking an agent's own session mode is refused with `runtime_mode_escalation_denied` "Option <id>
   sets the agent's own mode, which T3 cannot hold to <callerRuntimeMode>. Only a full-access caller
   may set it; leave it out." A pick is an option with the id `_t3/session-mode`
   (`packages/provider-acp/src/server/sessionConfig.ts:6`), or one whose descriptor has
   `role: "mode"`. A pick equal to the one the thread already has on the same instance is allowed.
   Kiln's `OptionDescriptor` has no `role`, so check the id only. To close the remaining gap, make
   ACP's `apply_model_selection` skip every option with `category == "mode"`; today it skips only
   the id `mode` (`acp/session.rs:504`, compare `:576`).
2. **Availability.** An unknown, disabled or unusable instance (`Providers::usable`) gives
   `orchestration_error` "The operation could not be completed." (oracle: unknown `nope-provider`, and
   `cursor`, which offered no models).
3. **Provider change, phase 1 only (Kiln's own text).** If `instanceId` differs from the thread's
   `providerInstanceId`: `invalid_request` "This server can't change a thread's provider yet: this
   thread runs on `<current>`. Choose one of that provider's models, or start a new thread with
   `t3_thread_launch`." Nothing is dispatched. ORC12 (`docs/specs/ORC12-t3-provider-switch.md`) removes this step.
4. **Dispatch** and reply `{"sequence": <n>}`:

```json
{"type": "thread.model-selection.set", "commandId": "mcp:<uuid v4>", "threadId": "<target>", "modelSelection": {…}}
```

- Models and options are **not** checked against the catalog: the oracle stored `no-such-model` and an
  unknown option.
- `modelSelection` replaces the whole selection. Leaving out `options` clears them.
- Setting the same selection again succeeds and advances the sequence.
- A same-provider change is allowed during a turn. It is never an error on the caller's own thread.
- Other dispatch failures map as in ORC8 (`threadAccess.ts:111-129`).

### Make the change take effect

T3 applies a same-instance change on the next turn (`turnScopedSelectionTransition`,
`packages/provider-core/src/server/selectionTransition.ts:19`). Add to `ProviderSession`:

```rust
/// Uses this selection from the next turn on. `Unsupported`: the caller reopens the session.
async fn apply_model_selection(&self, selection: ModelSelection) -> Result<()>;
```

`LiveSession` remembers the selection it runs with. `session_for` compares it with
`run.model_selection`. If they differ, it applies the new one; on `Unsupported` it closes the session
and reopens it with the existing `NativeThread::Resume` path.

| Adapter | Work |
|---|---|
| Codex | Replace the actor's `model_selection`; `turn/start` already sends it (`codex/session.rs:437-446`) |
| ACP, Antigravity, Vibe | Call the actor's existing `apply_model_selection` (`acp/session.rs:474`) between turns |
| Claude | Only the model differs: control request `set_model` (already known to `claude/replay.rs:166`). Options differ: `Unsupported`, because they are launch arguments (`claude/args.rs:66-74`) |

Set `supports_model_switch_in_session` to match. Claude and Codex report `false` today; T3 reports
`true`. The reopen ends Claude's background shells, which T3 avoids with `applyFlagSettings`. If
the session has background work, keep the old options for this turn and try again on the next one.

### `T3Api` seam

One method with an "unsupported" default, mirrored in `FakeT3Api`:

```rust
/// `t3_thread_configure` after access and argument checks. `{threadId, modelSelection, runtimeMode,
/// interactionMode}` for a read, `{sequence}` for a set.
async fn thread_configure(&self, caller: &CallerContext, input: ThreadConfigureInput) -> ToolResult;
```

`ThreadConfigureInput { thread_id: Option<ThreadId>, model_selection: Option<ModelSelection> }`.

### Tests

- **Seam 1, the tool layer (`kiln-mcp`, `FakeT3Api`):** the definition and its position; every row of
  the two argument tables; read-only client reads, and is refused a set with `capability_denied`
  before the fake is called (`core.test.ts:970-1002`); links off.
- **Seam 2, the server (`kiln-server/tests`, MCP over HTTP as in `mcp_manage.rs`, fake provider):**
  - Read returns the four fields. Omitting `threadId` reads the caller's own thread
    (`peer/PeerForwarding.test.ts:648-684`). Set with object options, then read back an array.
  - `_t3/session-mode` on a thread holding `ask`: an approval-required client setting `yolo` is
    refused and nothing is dispatched; the same client setting `ask` succeeds; a full-access client
    setting `yolo` succeeds (`core.test.ts:1040-1106`).
  - Another provider gives the phase 1 refusal, with no event and the selection unchanged. An unknown
    instance gives "The operation could not be completed.".
  - A thread above the caller's modes can be read, but not set.
  - **Turn 1 on model A, set model B, turn 2:** the fake session is told B before turn 2 and isn't
    reopened. With a fake that returns `Unsupported`, it is reopened once with `Resume` of the same
    native id and model B.
- **Seam 3, the adapters:** Codex's next `turn/start` carries the new model and effort; ACP sends its
  model write before the next prompt; Claude sends `set_model`.
- **Seam 4, `kiln-protocol`:** `ModelSelection` decoding, one case per row of the first table.

## Phase 2: the provider switch (ORC12)

Moved to its own ticket and spec: `docs/specs/ORC12-t3-provider-switch.md`. It covers `provider.switch`,
`thread.model-selection.set` and `message.dispatch` with another instance, the detach, the
`ContextHandoff` (history text, budget, delivery), queued runs, rollback guards and the app. When it
lands, step 3 of "Set" above is deleted and the tool picks `provider.switch` for another instance.

## Out of Scope (ORC9)

- Changing `runtimeMode` or `interactionMode`: the tool has no such arguments, by design.
- Applying a new model to the turn that is running (T3's
  `provider-session.apply-model-selection` effect). Kiln applies it from the next turn.
- T3's "Did you mean …" hints on a missing thread, as in ORC8.

## Further Notes

### Not settled from source or the oracle

1. **A real handoff on the wire.** The oracle run started no provider turn, so event order and exact
   payloads come from source.
2. **T3's reply for a disabled instance.** Source suggests the generic text (the plan is rejected as
   unavailable); only an unknown instance and `cursor` were tried.
3. **Claude's `set_model` between turns.** The replay harness knows it, but the real CLI wasn't run.
   Verify it in `live_claude.rs`; if it fails, return `Unsupported` and reopen.

### Open questions

The spec assumes the recommended answer to each.

1. **Fix the live-session model change in ORC9, or as a separate bug ticket?** Recommended: in ORC9.
   Otherwise the tool reports a change that doesn't happen. It also fixes the app's picker.
2. **Refuse a provider change with a Kiln-only message until ORC12?** Recommended: yes. T3 has no
   equivalent text because it always supports the switch.
3. **Order of ORC10 and ORC12.** Recommended: ORC12 first, so forks reuse its budgeted history and
   delivery (see ORC12's interface section).
