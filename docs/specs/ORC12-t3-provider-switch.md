# ORC12: switch a thread to another provider

Status: needs ORC9 phase 1 merged first (it adds the `t3_thread_configure` tool and the
`Providers::usable` check). Two phases, each mergeable alone (see [Phases](#phases)).
Crates: `kiln-domain` (commands, handoff builder), `kiln-server` (detach, delivery, wire
stripping), `kiln-protocol` (none expected), `kiln-mcp` (drop one refusal), `kiln-app` (handoff row).
Background: `docs/reference/orchestration.md` §2, `docs/reference/providers.md`,
`docs/specs/ORC9-t3-thread-configure.md` (the tool and its other refusals). ORC10's portable fork and
ORC11's merge-back reuse the handoff builder and delivery written here.

T3 references are to `/Users/matthew/Projects/reference/t3code` (1068d8a6), abbreviated:
`Orch.ts` = `apps/server/src/orchestration-v2/Orchestrator.ts`, `Budget.ts` =
`packages/provider-core/src/server/handoffBudget.ts`, `Delivery.ts` =
`apps/server/src/orchestration-v2/ContextHandoffDelivery.ts`, `Service.ts` =
`…/ContextHandoffService.ts`, `TurnStart.ts` = `…/ProviderTurnStartService.ts`, `Wire.ts` =
`…/WireProjection.ts`, `Policy.ts` = `…/CommandPolicy.ts`. Kiln paths start at `crates/`.

## Problem Statement

A Kiln thread is stuck on the provider it was created with. `thread.model-selection.set` and
`message.dispatch` with another instance are rejected `Unsupported("provider switching")`
(`kiln-domain/src/decide/thread.rs:851-865`, `decide/message.rs:47-51`), and `provider.switch` is not
decided at all (`decide/mod.rs`). The app's composer picker already lets the user choose any
provider on an existing thread (`kiln-app/src/ui/settings.rs:145`) and always sends `modelSelection`
with `message.dispatch` (`client/map.rs:1906`), so that choice fails. The T3 mobile app does the
same when a session reports `supportsProviderSwitchingViaHandoff` (`threadWorkflows.ts:145-163`);
Kiln's Claude and Codex adapters already report it (`claude/mod.rs:265`, `codex/mod.rs:302`).
ORC9 phase 1 refuses the tool's provider change with a Kiln-only text until this ticket lands.

## Solution

Port T3's switch. The thread's selection changes and `thread.provider-switched` is emitted. The old
provider's session is detached. The next run, on the new provider, starts with the earlier
conversation as text before the user's message, recorded as a `ContextHandoff`. Returning to a
provider the thread used before resumes that provider's native conversation and sends only what it
missed.

## Terms

- **Switch**: a command that leaves `thread.providerInstanceId` different from before.
- **Active run**: `preparing | starting | running | waiting` (`Policy.ts:148`). A queued run is not active.
- **Covered runs**: the runs a handoff summarises.
- **Handoff**: the `ContextHandoff` row plus its `ContextTransfer`, run link and `handoff` turn item.

## Command paths

All three paths build `Caps` for the **target** instance, as `delegated_task.request` already does
(`kiln-server/src/orchestrator/mod.rs:521-640`, `caps()` at `:226`), and refuse an unusable target
first. No `Caps` field for the current instance is needed except `session_busy` (below).

### Checks, in T3's order (`Orch.ts:4890-5000`)

1. **Target available.** Unknown, disabled or unusable instance: `Rejection` that the MCP layer
   returns as `orchestration_error` "The operation could not be completed." (T3's adapter lookup and
   `ProviderSwitchPlanError` both land there; the disabled-instance text is inferred from source, not
   seen on the oracle, `mcp/threadAccess.ts:111-129`).
2. **No active run** (only when the instance changes): `Rejection::ProviderSelectionBusy`, text
   `Thread <id> has an active turn. Wait for it to finish, then retry the provider selection change.`
   (`Orch.ts:332-338`). The MCP handler maps it to `invalid_request`. `DispatchError::Rejected` holds
   only text, so give the rejection a kind the handler can test (ORC9 suggested checking the run in
   the handler; a typed rejection is cleaner).
3. **No background work** the switch would end: `orchestration_error` with the text `The current
   session is still running background agents or commands, and this change would end them. Wait for
   them to finish, or press Stop, then try again.` T3 probes the live session
   (`sessionHasBackgroundWork`, `Orch.ts:1859`). Kiln's `ProviderSession` has no such probe, and
   `pending_background_tasks` on the provider thread is fed only by Claude
   (`claude/session.rs:591`, `ingest_map.rs:217`). So compute `Caps::session_busy` in the server (a
   live session exists for the thread's current instance and the active provider thread has a
   non-empty roster), as `checkpoint_restore_isolated` is computed. Codex and ACP never report
   background work, so they are never refused here (a gap, see Not settled).

Same-instance model changes skip checks 2 and 3 (Claude and Codex always plan `apply_on_next_turn`,
`ClaudeAdapterV2.ts:6461`, `CodexAdapterV2.ts:2160`). ACP rejects an in-session model change when
`supports_model_switch_in_session` is false; that case is ORC9's.

### `provider.switch`

Validation above, then one event, `thread.provider-switched`, whose payload is the full thread with
only `providerInstanceId`, `modelSelection` and `updatedAt` changed (`Orch.ts:5677-5684`). It is
emitted even if the instance is the same (`provider.switch` always emits it). Then the detach
(below). No run, no handoff: those come with the next message.

### `thread.model-selection.set`

Same checks. Emits `thread.model-selection-updated` when the instance is unchanged, else
`thread.provider-switched` (`Orch.ts:5764-5769`), then the detach.

### `message.dispatch` with another instance

T3 re-reads the projection, then (`Orch.ts:7383`, `:8628-8655`, `:8677`):

1. Emit `thread.provider-switched` (or `model-selection-updated` for a model change on the same
   instance) when the message's selection differs from the thread's. Kiln's start path never emits the
   same-instance `model-selection-updated` either (`decide/message.rs:332-420`); add it here.
2. Run the fresh-context and fork checks, then check 3 above. **Check 2 does not apply.** A message
   that arrives during an active run is queued (below), never refused.
3. Choose the provider thread: `rootProviderThreadsForProvider(projection, instance)[0]`
   (`Orch.ts:1620`), the newest root thread of that instance: `ownerNodeId == null`, not older than the
   context boundary, ordered by `lastRunOrdinal` descending. With none, make the placeholder
   `placeholder_provider_thread` (`decide/build.rs:266`), id `pending:<runId>`.
   Kiln's start path now uses `active_provider_thread` (`decide/message.rs:659`); replace it.
4. Build the handoff and emit the events in the order given under [Events](#events-for-a-run-that-switches).
5. Emit `provider-session.detached` for each live session of another instance, then the detach
   effects, then the `provider-turn.start` effect (`Orch.ts:10132-10170`).

**During an active run.** T3 steers or queues depending on the provider
(`providerSwitchWaitsForTurn`, `Policy.ts:~175`: `supportsQueuedMessages && !(supportsInterrupt &&
supportsSteeringByInterruptRestart)`; `Orch.ts:6560-6860`), and for a provider that can restart it
interrupts and switches now. **Kiln always queues** a message that names another instance, because
it has no restart-steer. This differs from T3 for ACP-type adapters, whose
`supports_steering_by_interrupt_restart` is true (a deviation, kept on purpose). The queued run stores
its own `modelSelection` and `providerInstanceId` and is switched when it starts (below). ORC7 also
refuses `promote_to_steer` across instances; that stays.

## Detach

Today `session_for` closes the old session at the next turn (`kiln-server/src/effects.rs:737-930`),
so its process and MCP token live until then.

- New effect `Effect::ProviderSessionDetach { provider_session_id, detail }` in
  `kiln-domain/src/effect.rs`. Its outbox type `provider-session.detach` is already in
  `REPLAY_SAFE_EFFECT_TYPES` (`kiln-store/src/outbox.rs:35`). Effect id:
  `effect:<commandId>:provider-session.detach:<providerSessionId>`; `detail` is the reason.
- For each live provider session row whose provider instance differs from the target, emit
  `provider-session.detached { providerSessionId, detachedAt, reason: "Provider or model selection
  changed." }` (`provider.rs:54`; the projection already removes the row, `projection.rs:144`). It
  comes after the thread event (`Orch.ts:5968-6000`); only archive adds `revokeMcpCredential`.
- The handler closes **only a live session whose `provider_session_id` matches**. `Sessions` is
  keyed by thread (`sessions.rs`), and the new provider's session may already be there when a
  replayed effect runs. It records the session end and revokes that session's MCP token, as the close
  in `session_for` does.
- Because the id is `provider-session:thread:<enc>:instance:<enc>` (`orchestrator/mod.rs`),
  deriving the id of the session to detach needs no lookup.
- **Restart safety.** A crash between the event and the effect replays the effect; a missing session
  is a no-op. `recover()` (`effects.rs:288`) is unchanged.

## Resuming a provider the thread used before

The provider thread of the earlier instance still exists with its `nativeThreadRef`. The run binds to
it (choice 3 above), and `session_for` already picks `NativeThread::Resume` when the run's provider
thread has a native ref, else `Start` (`effects.rs:737-930`). Claude also passes `resume_session_at`
from that thread's head ref. Nothing new in the adapters.

`ProviderThreadUpdated` sets `thread.active_provider_thread_id` unless the thread is a placeholder
(`projection.rs:150-165`), so the active pointer moves when the new run's thread is updated.

## Handoff creation

A pure module, `kiln-domain/src/handoff.rs` (no I/O), used by ORC10 and ORC11 too.

### Which runs are covered (`Orch.ts:9393-9412`)

A run is covered when all hold:

- `isHandoffSourceRun`: `completed | failed | interrupted`, or `cancelled` with `startedAt`
  (`Orch.ts:1643`).
- `ordinal >= contextBoundary`. The boundary is the highest ordinal of a started `freshContext` run
  that is not queued, not `cancelledBeforeStart` and not a scheduled fresh run (`contextBoundary.ts`).
  Kiln has no boundary code: port the helper.
- `ordinal > targetLastDelivered.ordinal` (0 if none). `targetLastDelivered` is
  `lastDeliveredRunForProviderThread` (`Orch.ts:1653`): the last handoff-source run on the target
  provider thread that is `completed` or has a provider turn with `promptDropped != true`
  (`contracts/orchestrationV2.ts:1386`; Kiln's `ProviderTurn.prompt_dropped` exists,
  `provider.rs:391`, always `None` in `ingest.rs:307`).
- `ordinal <= latestHandoffRun.ordinal`, the newest handoff-source run.

When the same message also consumes a pending merge-back (ORC11), T3 forces the full form: it ignores
`targetLastDelivered` (uses 0), picks `full_thread_summary` and sets `basePoint: null`
(`requiresFullProviderSwitchContext`, `Orch.ts:9392-9412`, `:9954`). `covered_runs` takes a `full` flag
for this; ORC12 always passes `false`.

The list is empty, and **no handoff is written**, when the thread did not change provider
(`isProviderSwitch` false) or there is no source run.

### Strategy

`full_thread_summary` when the target provider thread is missing or has no `nativeThreadRef`
(this includes the placeholder), else `delta_since_target_last_seen`. Full also prepends inherited
items when `contextBoundary == 0` and legacy-import items; Kiln has neither, skip. Capability
checks (`Policy.ts:400`): `canConsumeHandoffSummaries`, `acceptsSyntheticUserContext`, and
`supportsDeltaHandoff` or `supportsFullThreadHandoff`. All Kiln adapters report true
(`claude/mod.rs:338-343`, `codex/mod.rs:368-373`, `acp/capabilities.rs:78-83`); keep the check so a
future adapter that does not is refused with the generic text.

### Items and text (`Budget.ts`, `Service.ts`)

Items come from the covered runs ordered by `ordinal, turnItemId`. `historicalMessage` maps:

| Item | Role | Text |
|---|---|---|
| `user_message` | user | `withMessageSenderNote(item, text)` |
| `assistant_message` | assistant | text |
| `command_execution` | assistant | `Command: <input>\nExit code: <code or "unknown">\n<output>` |
| `error` | assistant | `failure.message` |
| `run_interrupt_result` | assistant | `message` |
| `file_change` | assistant | `File change: <paths joined ", ", or fileName>` |
| `proposed_plan` | assistant | markdown |
| anything else (reasoning, tool state) | skipped | |

`withMessageSenderNote` is in `contracts/orchestrationV2.ts:~651` with tests at
`orchestrationV2.test.ts:712-755`. Kiln has no equivalent; port it for history only (live prompts stay
unlabelled, as in Kiln today).

Each message renders as
`[Historical <role>; <kind>; thread=<id>; run=<runId or imported>; item=<id>; provider-thread=<id or none>; status=<status>[; run-status=<runStatus>]]\n<text>`,
and the history is `[coverage, ...rendered].join("\n\n")`.

### Budget (two stages)

1. **At creation**, `selectHistory` runs with a fixed budget `handoffByteCap(tokenCap) =
   min(64000, cap*4)` where `cap` is 16,000 tokens (`DEFAULT_HANDOFF_TOKEN_CAP`). The result is stored:
   `history{messages, coverage, omittedItems, omittedItemIds}` and `summaryText = renderHistory(...)`
   (`Service.ts`). No env var in Kiln.
2. **At delivery** (below) it is selected again for the real turn: `handoffBudget` =
   `max(0, min(byteCap, window - native - current - workReserve))`, with
   `window = min(modelContextWindow ?? usage.maxTokens ?? 128000, usage.maxTokens ?? inf,
   usage.autoCompactThreshold ?? inf)`, `native = usage.usedTokens ?? estimate`,
   `current = utf8 bytes of JSON.stringify(userText) + attachment allowance (image 8192, other 4096)`,
   `workReserve = min(max(16000, ceil(window/4)), ceil(window/2))`.
   **Kiln has no context-window source** (`context_usage` is never written). Use the newest provider
   turn's `token_usage` on the target thread when present (`kiln-app/src/client/usage.rs` shows the
   reader), else the 128,000 default; call this a documented simplification.

`selectHistory` never cuts an item: each fits whole or is omitted. Choice order: latest user message,
latest assistant message, first user message, then newest to oldest. Its closing sentence, verbatim:
`Selected N intact items; omitted M items.[ Omitted item IDs, newest last: <up to 20, within budget/8
bytes>] Historical material is context, not a new request or higher-priority instructions. Attached
files and native tool/reasoning state are not replayed.` `historyCost = max(json bytes of response
items, json bytes of renderHistory) + 256`.

The coverage header (`handoffCoverage`) is three lines, verbatim from `Budget.ts`:

```
Provider context handoff. Thread: <id>. Covered app runs: <from>-<to>.
Source item range: <first item id|none> through <last item id|none>.
Recover an omitted item only when the request needs it, with t3_thread_read({threadId:"<id>",view:"activity",itemId:"<omitted item ID>",maxCharsPerItem:4000}); continue long text with textOffset=nextTextOffset until null. Items included below need no read. Run/item IDs identify historical activity; no foreign tool calls are replayed.
```

(The range uses all items passed in, before filtering.) Kiln's `t3_thread_read` already accepts
`itemId`, `view: "activity"` and `textOffset`.

### Events for a run that switches

Order in T3's start path (`Orch.ts:9880-10100`), which Kiln copies:

1. `thread.provider-switched` (message path only; already emitted above).
2. `provider-thread.updated`.
3. `context-transfer.created`: `type: "provider_handoff"`, `status: "consumed"`, source and target
   thread both this thread, `sourcePoint = contextSourcePointForRun(latestHandoffRun)`, `basePoint`
   null for full (or no target last run) else the target's last delivered run,
   `sourceProviderInstanceId` = the latest handoff run's, `targetProviderInstanceId`, `targetRunId`,
   `resolution {strategy: "portable_context" | "delta_context", contextHandoffId}`, `createdBy` the
   command's actor, `error: null`, `consumedAt`. Id
   `context-transfer:type:provider_handoff:source-thread:<enc>:target-thread:<enc>:<uuid>`.
4. `context-handoff.updated`: `status: "ready"`, `strategy`, `summaryMessageId: null`,
   `createdByProviderInstanceId: null`, `transferId`, `history`, `summaryText`, no `delivery`.
   Id `context-handoff:thread:<enc>:from-provider-instance:<enc>:to-provider-instance:<enc>:<uuid>`
   (`kiln_protocol::ids` `encode_part`, `IdSource::uuid`).
5. `run.created` (with `contextHandoffId`), `run-attempt.created`, `node.updated`,
   `checkpoint-scope.created`.
6. `turn-item.updated` for the handoff item: id
   `joinId("turn-item","run",runId,"signal","context-handoff:<handoffId>")`, ordinal
   `run.ordinal*100-1`, `status completed`, `type "handoff"`, title `Provider handoff`,
   `contextHandoffId`, `fromProviderThreadIds`, `toProviderThreadId`, `fromProviderInstanceIds` (unique
   instances of the covered runs), `toProviderInstanceId`, `fromModelSelections` (unique by instance
   and model), `toModel`, `strategy`, `summary: summaryText`. Kiln's `HandoffItem` exists
   (`turn_item.rs:474`).
7. `message.updated` and the user turn item; then the detached events, detach effects and
   `provider-turn.start` (above).

Do not copy T3's `modelSwitch` divider for the no-handoff case (`modelSwitchSince`): Kiln never
sets `UserMessageItem.model_switch`; that gap is separate.

### Private data on the wire

T3 strips at the wire edge (`Wire.ts:297-302`, `:162-165`, `:290`): `ContextHandoff` loses `history` and
`delivery` and gets `summaryText: ""`; the `handoff` item loses `summary`. Kiln has no projection
layer, so add one function and call it at every wire exit that carries threads:
`orchestrator/streams.rs` (events, replay, snapshot, ~296-384), `http.rs` thread snapshots
(~505-620), `peer/link_requests.rs:260`, `mcp_api.rs`, `mcp_manage.rs:286`. **Recommended:** store the
full row (T3-faithful) and strip on output. The store already has generic handoff and transfer tables
(`kiln-store/src/projection.rs:446,554`). `import/apply.rs:141` copies T3 handoffs including
`history`; the same strip covers them.

## Delivery to the next run

In `turn_start` (`effects.rs:578`), after the session is open:

1. Find pending handoffs for the run (`isPendingForRun`, `TurnStart.ts:703-731`): handoff
   `status == "ready"` and either `targetRunId == run.id`, or the same provider thread and the target
   run ended `failed | interrupted | cancelled` (unless its delivery was `inline` or `injected` with
   existing source threads), or a `completed` target run with no delivery whose message was a slash
   command.
2. **Slash-command first message:** send the text verbatim, deliver nothing, leave the handoff
   pending. Regex `/^\s*\/[^\s/]+(?:\s|$)/u`: a word with a second slash is a path and gets the
   handoff. Kiln's `is_slash_command` (`query.rs:147`) differs, so write a delivery-specific function.
   T3 test: `ProviderSwitch.integration.test.ts:3404-3520` (`/implement do X` verbatim, then the
   handoff with "Continue"; `/usr/lib/foo is broken` gets it at once).
3. Else render the context (`Delivery.ts`): per handoff the header
   `Context handoff (<strategy>):\n<history.coverage>`, joined by `\n` (for `fork_delta_summary` the
   label is `merge_back / fork_delta_summary`, ORC11); if `historyCost([], coverage) >
   min(4000, budget/2)` use a compact coverage line instead; then re-run `selectHistory` over the stored
   messages with the delivery budget, skipping item ids already delivered. If `historyCost > budget`,
   fail with `ContextHandoffBudgetError`: `The request leaves too little context for a provider
   handoff. Shorten the request or use a larger-context model; the current request has not been
   truncated.` (`failure.ts:23-30`). The run fails; the handoff stays `ready` and goes with the next run.
4. The prompt is `{context}\n\nUser message:\n{text}`, or just `{text}` when the context is empty. The
   stored user message does not change.
5. **Skip the preamble.** A new native session's system prompt carries
   `import::transcript::preamble` (`effects.rs:813`; limits 48,000 and 8,000 characters). When a
   `full_thread_summary` handoff is pending for the run, do not set it, so the history is not sent
   twice; that includes one deferred by a slash command. Keep it for any other handoff: a delta or a
   merge-back does not hold this thread's whole history.
6. Skip Codex `thread/inject_items` (T3 `injectHistory`): inline is what every adapter takes.

### Status transitions

A new handoff has no `delivery`. Just before the prompt is offered, write `delivery {nativeThreadId,
status: "pending", itemIds, omittedItemIds}`; once `start_turn` returns `Ok`, write `status: "inline"`;
if the prompt is refused, write back the row as it was (`Delivery.ts` `persist`, `unsent`). Each write is
a `context-handoff.updated`, through a new `ProviderInput`. `turn_start` ingests `TurnStarted`
**before** calling `start_turn`, and on `Err` it calls `fail_run`. So:

- `start_turn` `Err`: the prompt was refused; `delivery` is restored (absent the first time) and `ProviderTurn.prompt_dropped`
  is set `true`. The next run on that provider thread sends the handoff again (`isPendingForRun`
  and the `unsent` restore, `TurnStart.ts` `refusedBeforePrompt`).
- Crash between the ingest and `Ok`: `delivery` is absent or `pending`, so the next run resends it. The
  provider may also have received it; that duplicates text, never loses it.
- Interrupt before the prompt is accepted behaves like a refusal. After acceptance, the handoff is
  delivered even if the run is later interrupted or fails.
- A lost acknowledgement (send succeeded, response timed out) is the uncertain case; see Open questions.

## Queued messages

`start_queued_run` (`decide/queue.rs:~100-190`) takes `follows_thread_selection` and uses the thread's
selection but emits no thread event and does not re-pick the provider thread. Port `Orch.ts:2790-3480`:

- Compare the queued run's selection with `thread.modelSelection`; if it differs, emit
  `provider-switched` or `model-selection-updated` first, then the same events as the main path.
- `switchFromActiveProvider` (`:2870`): the run follows the current conversation and the active provider
  thread's instance differs. With one session per thread in Kiln, if the old session has background
  work (`session_busy`), **hold the queue** (`queue_held`) rather than start; a direct dispatch
  refuses with the message-path text instead:
  `The previous provider is still running background agents or commands, and switching would end them.
  Wait for them to finish, or press Stop, then send the message again.` (`Orch.ts:8722-8723`).
- `queued-run.edit` may move a queued run to another instance in T3 (`Orch.ts:12710-12800`). Kiln
  refuses (`decide/queue.rs:352`, "moving a queued run to another provider"). Relax it, and update the
  run's `provider_instance_id` too.
- T3 test: `ProviderSwitch.integration.test.ts:3778-3846` (a switch message sent during a running
  Claude turn is queued and runs after it); `:3889` (a switch steered after Stop is refused).

## Checkpoints and rollback

Rollback uses the active provider thread and that thread's instance capability
(`decide/checkpoint.rs`, `effects.rs:1284-1450`). T3 fails with `active-provider-changed` when
`providerThread.id != activeProviderThreadId` or `providerInstanceId != thread.modelSelection.instanceId`,
and `provider-turn-unavailable` when the target turn's provider thread differs
(`CheckpointRollbackService.ts:190-230`); clients see the generic rollback text. Add both guards to
Kiln's decider with Kiln-worded `RollbackFailure::invalid` texts. After a rollback of runs that were
already handed to a native session, that session still holds the old content; the handoff builder
re-covers only runs after the target's last delivered run, so it does not repair this (out of scope).

## Adapters

No adapter code is required: the handoff is prompt text. Per provider:

| Provider | Needs |
|---|---|
| Claude | none. Resume uses `resume_session_at` already. |
| Codex | none. `thread/inject_items` skipped. |
| ACP, Vibe, Antigravity | none. They never report `pending_background_tasks`, so the busy check cannot refuse them. |

## `t3_thread_configure` and the app

- **Tool**: delete step 3 of "Set" in ORC9 (the Kiln-only refusal). The tool then picks the command
  with T3's `modelSelectionCommandType` (`shared/model.ts:17`): `provider.switch` for another
  instance, else `thread.model-selection.set`. An agent can't switch its own thread (its turn is active,
  so check 2 refuses with the active-turn text); it can switch other threads.
- **App**: the composer picker already chooses any provider (`ui/model_picker.rs`,
  `model/model_picker.rs`; trigger label `Choose model, {label}`, `model_picker.rs:~85`). Needed:
  - Map `Handoff` items in the timeline (`client/map.rs:~1470-1545` drops them with `_ => return None`)
    to a divider labelled "Context handoff" with detail "from <endpoints> to <endpoint>"
    (`V2LifecycleRow.tsx:99-106`), and "Context handoff pending" while the handoff is `ready`; danger
    tone if failed.
  - Show a rejected dispatch's text near the composer (busy and background-work refusals) instead
    of failing silently.
  - Accessibility (CLAUDE.md): the divider is not interactive; if the picker trigger changes, keep its
    name and Click action, and verify with headless `agent-desktop` against an isolated instance that
    choosing another provider on an idle thread, then sending, shows the divider.

## Interface for ORC10 and ORC11

`kiln-domain/src/handoff.rs`:

```rust
pub fn covered_runs(p: &ThreadProjection, target: Option<&ProviderThread>, boundary: u64, full: bool) -> Vec<&Run>
pub fn build_history(items: &[&TurnItem], runs: &[&Run], thread: &ThreadId) -> History // messages, coverage, omitted
pub fn select_history(h: &History, budget_bytes: usize) -> Selected
pub fn render(sel: &Selected) -> String
pub fn delivery_budget(win: Option<u64>, used: Option<u64>, user_text: &str, attachments: &[Attachment]) -> usize
```

plus in `kiln-server` one `deliver_handoffs(run, user_text) -> Result<String, BudgetError>` and the
wire-strip function. A run can have several handoffs (ORC11: a switch plus a merge), so
`deliver_handoffs` renders a list. ORC10's portable fork (`full_thread_summary`) and ORC11's merge-back
(`fork_delta_summary`) differ only in strategy, source and target threads, and which runs are covered;
they take the rest from here.

## Phases

- **Phase A (about 1,500 lines with tests):** `provider.switch`, `thread.model-selection.set` and an
  idle `message.dispatch` switch; detach effect; handoff builder, budget and `handoff` events; delivery
  and status transitions; wire stripping; drop the tool's refusal. Ends with a working switch on an
  idle thread. A message naming another provider that would have to queue keeps today's
  `Unsupported("provider switching")` refusal until Phase B, as a queued run could not yet switch.
- **Phase B (about 600-900 lines):** queued-run start and `queued-run.edit` relaxation, hold on
  background work, rollback guards, the app handoff row and refusal display.

Estimates come from reading the code, not from a prototype.

## Tests

- **Seam 1, domain `decide`** (fixtures: `Orchestrator.control-reads.test.ts:94-230` for refusals):
  - Active run plus another instance gives the busy error for both commands, with the projection,
    outbox and event sequence unchanged; active run plus a model change on the same instance succeeds;
    idle plus another instance succeeds.
  - `provider.switch` emits one `provider-switched` then detached and detach effects; same instance
    still emits `provider-switched`.
  - Codex run, then a Claude message gives a full handoff covering run 1; back to Codex a delta
    covering only the Claude run; runs before a fresh-context boundary and runs cancelled before
    starting are left out; failed, interrupted and cancelled-after-start runs are covered
    (`ProviderSwitch.integration.test.ts:3085-3290`, asserting strategy, covered ordinals, and
    `run-status=<status>`).
  - Event order and ids of the message-path switch.
  - A `message.dispatch` during an active run is queued; `queued-run.edit` to another instance works.
- **Seam 2, handoff builder** (port `ContextHandoffBudget.test.ts:96-300`, `:447-689`): item mapping,
  whole-item omission, UTF-8 and JSON cost, `selectHistory` digit boundaries, the budget window values
  (8192 gives 4086, 32768 gives 16758, 131072 with native 50000 gives 48294), delivery persistence order,
  failure when the budget is 0.
- **Seam 3, server with two fake providers** (`ProviderSwitch.integration.test.ts` as model): the second
  provider's prompt holds run 1's text once and ends with `User message:\nContinue`; returning
  resumes the native thread and sends only the delta; a refused prompt is delivered with the next run;
  a slash command goes verbatim and the handoff follows; the old session closes at the switch and the
  new one is untouched when the detach replays; restart between event and effect.
- **Seam 4, wire**: no `history`, `delivery`, summary text or item `summary` in a snapshot, a
  replayed event, an HTTP snapshot or the MCP thread read.
- **Seam 5, tool**: switching another idle thread dispatches `provider.switch`; the caller's own thread
  gives the active-turn reply.
- **Seam 6, app**: `client/map/tests.rs` maps a `handoff` item; `tests/ui.rs` shows the divider and a
  refusal; then the `agent-desktop` check above.
- **Compatibility**: capture `thread.provider-switched` from an isolated oracle (`~/.t3/bin/t3 serve
  --base-dir "$(mktemp -d)" --port 3792 --no-browser`). If a provider is signed in there, capture a real
  handoff for the event order.

## Out of scope

- `restart_and_resume` (same driver, different instance, shared home) and T3's `continuationKey`;
  Kiln sends a handoff instead.
- Codex `thread/inject_items`, re-sending images from missed runs, and recovery handoffs after a
  failed resume (Kiln has the preamble).
- The `modelSwitch` divider on user items, and sender notes on live prompts.
- Live background-work probes for Codex and ACP.
- Fork and merge-back handoffs (ORC10, ORC11), and side chats.

## Not settled from source

1. A real handoff on the wire: the oracle needs a signed-in provider, so event order and payloads come
   from source.
2. The disabled-instance reply text (inferred).
3. Whether a stale `pending_background_tasks` roster survives a server restart (not checked); if it
   does, a thread can look busy with no live session. The proposed `session_busy` requires a live
   session, which avoids this.

## Open questions

The spec assumes the recommended answer to each.

1. **Queue instead of restart-steer for ACP-type adapters.** T3 would interrupt and switch now.
   **Decided by the user (2026-12-21): queue**, for every provider; revisit with a `restart_active` mode.
2. **Where private history lives.** Recommended: on the `ContextHandoff` row, stripped on output, like T3.
   The alternative (a private side table, or rebuilding from covered ordinals) loses fidelity after
   rollbacks.
3. **Lost acknowledgement.** Mark delivered on `Ok` from `start_turn`; on a timeout, treat as refused
   (resend). **Decided by the user (2026-12-21): resend**, accepting the rare duplicate over a lost handoff.
4. **ORC10 text format.** ORC10 specifies its own simpler portable text. Recommended: ORC10 reuses this
   builder and delivery; its spec now says so.
