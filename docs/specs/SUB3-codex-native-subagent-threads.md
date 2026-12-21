# SUB3: Codex's own subagents as read-only child threads

Status: ready for an agent. Crates: `kiln-providers` (Codex), `kiln-domain`, `kiln-server`; `kiln-app`
only if the projection needs something SUB1 didn't add.
Background: SUB1 (Claude; read its spec and its DONE row first, as SUB3 reuses its seam),
`docs/reference/providers.md` (Codex app-server; §2.7 for native subagents), `orchestration.md` §1.4a.

Citations are to t3code `1068d8a6`: `CX` = `apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts`,
`SP` = `packages/provider-core/src/server/subagentProjection.ts`, `IA` =
`packages/provider-core/src/server/IdAllocator.ts`, `ORC` = `apps/server/src/orchestration-v2/Orchestrator.ts`,
`FX` = `apps/server/src/orchestration-v2/testkit/fixtures`.

## Problem Statement

Codex can start its own agents (`spawn_agent` and its collab tools). Each one is a separate Codex
thread on the same app-server connection. Kiln's Codex session drops every notification whose
`threadId` isn't the root thread (`codex/session.rs`). So today:

- a spawned agent's work is invisible: no row, no card, no thread;
- the parent's only sign of it is the collab tool call;
- an approval a spawned agent asks for (Codex v2 children inherit the parent's approval policy) is
  never shown to me, so that agent is stuck until the turn is stopped. This is likely; confirm it
  against `FX/subagent_v2_approval`.

T3 has supported this fully since its orchestrator v2. Each spawned agent becomes a hidden, read-only
child thread with its own provider thread and turns. The parent gets a `subagents` row and a
`subagent` card, and the child's approvals surface on the parent.

## Solution

Port T3's Codex handling, on the seam SUB1 built:

- **Registering a child:** Codex's `collabAgentToolCall` (`spawnAgent`) and `subAgentActivity`
  (`started`) register each spawned Codex thread as a native subagent with a child app thread.
- **Mirroring:** the child's turns and items (commands, file changes, reasoning, messages, tools) go
  through Kiln's normal Codex item pipeline into that child thread.
- **Parent:** a `subagents` row and `subagent` card, with status, progress and result.
- **Approvals:** a child's approval and input requests show on the parent's run, under the subagent's
  node.
- **Lifecycle:** stopping the parent interrupts every descendant's turn. A child that finishes after
  the parent's turn ended wakes the parent. A later parent turn that continues a child reopens its row.
- **Read-only:** the child stays read-only, with the subagent bar from SUB1.

## User Stories

1. As a user running Codex, I want each agent Codex spawns listed with a card in the parent, so that I can see what it started.
2. As a user, I want to open a spawned agent and read its commands, file changes, reasoning and replies, so that I can check its work.
3. As a user, I want a spawned agent's work kept out of the parent's transcript, so that the parent stays readable.
4. As a user, I want the card to show what the agent is doing now (its running command or tool) and its final answer when done, so that I get the gist without opening it.
5. As a user, I want an approval a spawned agent needs shown to me in the parent thread, so that it doesn't hang forever.
6. As a user, I want stopping the parent to stop all its spawned agents, so that nothing keeps running behind my back.
7. As a user, I want a spawned agent that finishes after the parent's turn ended to wake the parent, so that Codex can use the result.
8. As a user, I want agents spawned by spawned agents to show under the agent that started them, so that the tree (SUB2) is right.
9. As a user, I want a spawned agent that Codex continues in a later turn to show its new work and its latest result, so that its row stays current.
10. As a user, I want the agent's model shown, even when Codex didn't say it at spawn time, so that I know what ran it.
11. As a user, I want no composer on a spawned agent's thread, so that I don't message something that can't take messages.
12. As a T3 mobile user connected to Kiln, I want Codex agents to look as they do on a real T3 server, so that my phone shows the same thing.

## Implementation Decisions

**Triggers (`CX:3984-4053`, `5884-5890`, `6226-6244`)**

- **v1:** `item/completed` for a `collabAgentToolCall` with `tool == "spawnAgent"` and a non-empty
  `receiverThreadIds`.
  - One subagent per receiver thread id.
  - Fields read: `id`, `tool`, `receiverThreadIds`, `prompt`, `model` (only if a non-empty string),
    `reasoningEffort`.
  - The `item/started` copy (`receiverThreadIds: []`, `model: ""`) is ignored.
- **v2:** a `subAgentActivity` item with `kind: "started"`, on either `item/started` or
  `item/completed`.
  - Fields read: `id`, `agentThreadId`, `agentPath`, `kind`.
  - `kind: "interacted"` is ignored. `interrupted` and `completed` set the status.
- **Child turns:** a `turn/started` whose `threadId` is not the root thread. Buffer it until that
  thread is registered, then replay it (`CX:3627-3647`, `3932-3940`). `thread/started` is not used.
- **Routing:** stop dropping other threads' notifications; route by Codex `threadId`/`turnId` to the
  registered child. Anything from an unregistered thread stays dropped, as today.

**Ids (`CX:3736-3739`, `3529-3537`, `4002`, `4031`)**

- `nativeItemId = "<item.id>:<child Codex thread id>"`, for both v1 and v2.
- **Child app thread:** `ids::subagent_thread(driver = "codex", native_thread_id = <child Codex thread id>)`.
  SUB1 added this helper. Unlike Claude, there is no parent prefix. Pin it with a test vector.

| What | Derivation |
|---|---|
| Subagent node and row id | `node_from_provider_item(nativeItemId)`. The node's `nativeItemRef` uses the bare `item.id` (`CX:3848-3866`) |
| Parent's `subagent` turn item | `turn_item_from_provider_item(nativeItemId)` |
| Child root node, first child turn | `node_from_provider_item("<nativeItemId>:thread-root")` |
| Child root node, later turns | `node_from_provider_item("<native turn id>:thread-root")` |
| Child provider thread | `provider_thread(driver, <child Codex thread id>)` |
| Spawn prompt (v1 only) | message and turn item from `"<nativeItemId>:prompt"`, ordinal 100 (`CX:3895-3925`) |

**Child thread (`CX:3796-3818`)**

- `makeSubagentChildThread` as SUB1: `createdBy: "agent"`, `creationSource: "provider"`, read-only.
- **Title:** `subagentThreadTitle`.
  - v1: no title; prompt = `item.prompt`; ordinal = the receiver's position + 1.
  - v2: title = `agentPath` (for example `/root/say_hello`); empty prompt; ordinal = the number of
    subagents already registered under the same root node + 1.
- **Model:** `item.model`, else read it with `thread/read {threadId, includeTurns: false}`, falling
  back to `thread/resume {excludeTurns: true}` with a 5 s timeout (`CX:3961-3981`). Later
  `thread/settings/updated` and `model/rerouted` update it (`CX:3649-3699`, `5486-5502`). The child's
  `modelSelection` drops the parent's reasoning effort until Codex reports one (`CX:3802-3809`).
- **Unlike Claude**, the child has a real provider thread and provider turns, but no runs:
  - **Provider thread:** `appThreadId` = child, `ownerNodeId: null`,
    `forkedFrom: {parent providerThreadId, providerTurnId}`. The child's `activeProviderThreadId` is
    set (`CX:3740-3766`).
  - **Each child turn:** a `provider_turn` with `runAttemptId: null`, and a `root_turn` node with
    `runId: null` (`CX:3528-3625`).
  - **Fixture:** 0 runs, 1 provider thread, 1 provider turn (`FX/subagent/codex_output.ts:93-97`).
  - This is new for Kiln's domain, which until now only had provider turns inside runs. Check the
    projection, shell (Working state), and recovery accept it.
- **Content:** each child turn is its own active-turn context, with the projection thread = child and
  run = none (`CX:3538-3565`). Kiln's existing Codex item mapping then applies unchanged, with real
  provider thread and turn ids.
  - The child's own `userMessage` items are mirrored only from its second turn on (`CX:4404-4459`).
  - So a v2 child holds only `assistant_message` (`FX/subagent_v2/codex_output.ts:78`). A v1 child
    holds `user_message`, `command_execution` and `assistant_message`.

**Parent side (`CX:3769-3795`, `3383-3457`)**

- **The row:**
  - `id` = the subagent node, `threadId` = the parent's thread;
  - `runId` = the parent's run, or null when the parent is itself a child;
  - `parentNodeId` = the item's parent node;
  - `origin: "provider_native"`, `createdBy: "agent"`, `driver: "codex"`;
  - `providerThreadId` = the child's provider thread, `childThreadId`;
  - `nativeTaskRef: {driver, nativeId: nativeItemId, strength: "strong"}`;
  - `prompt`, `title`, `model`, `modelSelection?`;
  - `status: "running"`, `result: null` at start.
- **Event order** (`CX:3842-3930`):
  1. `app_thread.created`
  2. the subagent node
  3. the child root node
  4. `provider_thread.updated`
  5. the prompt
  6. `subagent.updated` and the `subagent` turn item, on the parent's provider turn.
- **Status** from `agentsStates[<thread>].status` (`CX:4055-4085`). The child's `turn/completed` status
  and v2 `interrupted`/`completed` also apply (`CX:7462-7520`, `4047-4052`).

  | Codex | Subagent |
  |---|---|
  | `pendingInit` | `pending` |
  | `running` | `running` |
  | `interrupted` | `interrupted` |
  | `completed` | `completed` |
  | `errored` | `failed` |
  | `shutdown` | `cancelled` |
  | `notFound` | `failed` |

  A finished row never returns to active unless reopened (`CX:3399-3401`).
- **Result:** the child's `final_answer` `agentMessage` text. From the other collab tools (`wait`,
  `resumeAgent`, `sendInput`, `closeAgent`), the non-null `agentsStates[…].message` (`CX:6374-6380`).
- **Progress:** the child's running `commandExecution.command`, or the dynamic tool's title or tool
  name (`CX:3460-3473`).
- **No `dynamic_tool`** item in the parent for a child's own tools.

**Nested (`FX/subagent_v2_nested/codex_output.ts:84-125`)**

- **Different from Claude:** a grandchild's row and `subagent` item live on the **intermediate child
  thread** (with `runId: null`), not on the root.
- Its child thread's `lineage.parentThreadId` = that child, `rootThreadId` = the root.
- SUB2's tree reaches it through shells.

**Approvals (`CX:5109-5115`; `FX/subagent_v2_approval/codex_output.ts`)**

- A child's approval or input request is owned by the **root** run: the runtime request and
  `approval_request` item are on the parent thread, with its node's `parentNodeId` = the subagent node.
- The child has no runtime requests.
- Answering it replies to Codex on the child's JSON-RPC request.
- MCP elicitations from a child follow the same rule. Today they are cancelled for lack of a matching
  turn.
- Capability: `approvals_can_originate_from_subagents: true`.

**Lifecycle**

- **Completion:** the child's `turn/completed` ends its root node, sets its provider thread idle, and
  updates the row (`CX:7462-7520`).
- **Wake:** a **direct** child that completes or fails after the parent's turn ended wakes the parent
  through DOG1's `wake.requested` (`CX:595-604`, `7518-7556`). The detail text is
  `"Subagent <status>: <title|prompt|id>"`, plus `"\n\nResult:\n<result>"` when there is one.
  Grandchildren don't wake the root.
- **Interrupt:** stopping the parent sends `turn/interrupt` to every descendant child turn
  (`CX:8990-9040`). A child turn that starts after the stop is interrupted as soon as it appears
  (`CX:3488-3523`). The domain's SUB1 stop sweep then ends any rows still open, as `interrupted`.
  Make sure it also walks rows on child threads (`runId: null`), as `ORC:13248-13320` does.
- **Continue** (`FX/subagent_continue`, whose `codex_output.ts` overrides its out-of-date README):
  - A later child turn reopens the row: `reopen`, `result: null`, and `runId` and `parentNodeId` move
    to the current parent run (`CX:3405-3412`, `3568-3573`).
  - The fixture expects `subagent.runId == runs[1].id` and the result
    `"continued subagent response"`.
- **Background work:** a running child keeps the session's pending background work
  (`CX:8576-8580`), so the thread stays Working (BG1).
- **Restart:** SUB1's sweep (`cancelled`) covers Codex too.
- **Capabilities:** set all six subagent flags `true`, plus `can_fork_from_subagent_thread: true` and
  `approvals_can_originate_from_subagents: true` (`CX:370`, `407`, `416-423`). Nothing reads them, but
  they are on the wire.

**Out of the box:** `wait`, `closeAgent`, `resumeAgent` and `sendInput` are Codex's own tools. Kiln
only reads their `agentsStates`.

**Docs**

- `providers.md`: the Codex section.
- `orchestration.md` §1.4a: Codex children have provider threads and turns.
- `DONE.md`.

## Testing Decisions

- **Main seam: replay T3's recorded Codex transcripts** (real recordings, Codex 0.156.1) through
  Kiln's Codex replay, as the existing `tests/fixtures/codex/*.ndjson` are. Copy each
  `FX/<name>/codex_transcript.ndjson` and port its `codex_output.ts` assertions:
  - `subagent` (v1: two `spawnAgent` calls plus `wait`);
  - `subagent_continue`;
  - `subagent_v2`;
  - `subagent_v2_nested` (3 levels);
  - `subagent_v2_approval`;
  - `subagent_v2_nested_approval`.

  Also port T3's shared assertion `assertProviderNativeSubagentRootTurns` (`FX/shared.ts:1214`).
- **Adapter unit tests** for what the fixtures don't cover. Port from `CodexAdapterV2.test.ts`:
  - progress (`:9406`);
  - a child turn that starts after a stop (`:9426`, `:9537`, `:9597`);
  - wakes (`:11364`, `:11697`, `:11772`, `:11889`);
  - a child created without the parent's effort (`:12060`).
- **Server seam** with the replayed provider:
  - the child's shell and thread stream;
  - approving a child's request from the parent;
  - a stop interrupts the descendants;
  - a restart ends open rows `cancelled`.
- **Ids:** a `subagent_thread` vector for the Codex form.
- **One opt-in live test**: a real `codex app-server` spawning one agent.

## Out of Scope

- Kiln's own prompt steering towards `delegate_task` instead of `spawn_agent` (T3 does this when
  subscription sharing is on, `CX:993`).
- Forking a child thread (`canForkSubagentThread`) and the Stop-subagent button.
- Anything SUB2 covers (the tree).
