# SUB4: Antigravity's own subagents as read-only child threads

Status: ready for an agent, after SUB1. Crates: `kiln-providers` (ACP, Antigravity), `kiln-domain`,
`kiln-server`.
Background: SUB1 (Claude; its seam and DONE row), `docs/reference/providers.md` (ACP and Antigravity),
`orchestration.md` §1.4a.

Citations are to t3code `1068d8a6`:

| Key | Path |
|---|---|
| `ACP` | `packages/provider-acp/src/server/adapter.ts` |
| `AG` | `apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.ts` |
| `AGP` | `apps/server/src/provider/acp/AntigravityProtocol.ts` |
| `AGC` | `apps/server/src/provider/acp/AntigravityChildWork.ts` |
| `SP` | `packages/provider-core/src/server/subagentProjection.ts` |

**Risk:** T3 has no recorded replay fixtures for Antigravity subagents, only unit tests. The child
transcript comes from agy's **local files** (a SQLite step database and per-child JSONL), not from the
ACP stream, so this ticket depends on agy's on-disk format. Record a real run first (see Testing).

## Problem Statement

Antigravity (agy) launches subagents with its `invoke_subagent` / `start_subagent` tools and its
`swarm` tool. In Kiln each launch is just a `dynamic_tool` item in the parent. I can't see who was
launched, what they did or what they answered. That holds even though Kiln's Antigravity capabilities
already claim `supportsSubagents: true`.

T3 turns each launching tool call into a native subagent row and card on the parent, plus a hidden,
read-only child thread. It fills the child from agy's own record of the subagents' work, and polls it
while they run.

## Solution

Port T3's generic ACP subagent machinery and its Antigravity flavour, on SUB1's seam:

- **The generic ACP part:** a flavour hook recognises a launching tool call. The adapter then makes the
  row, the card and the child thread (no runs, no provider turns), and keeps the launch out of the
  parent as a `dynamic_tool`.
- **The Antigravity part:**
  - recognising agy's launch tools;
  - reading each launched child's transcript from agy's profile directory, and polling it while the
    subagent is open;
  - ending subagents as agy does: idle when the parent turn completes, unless agy says a detached
    child is still at work.

## User Stories

1. As a user running Antigravity, I want each subagent batch agy launches listed with a card in the parent, with its role, so that I can see what it started.
2. As a user, I want to open the subagent and read its reasoning, tool calls and replies, so that I can check its work.
3. As a user, I want a batch that launched several agents shown as one subagent whose transcript names each agent's role, so that I can tell them apart.
4. As a user, I want the subagent's transcript to keep filling in while it works, so that I can follow it.
5. As a user, I want the subagent's closing reply shown, even when agy writes it just after reporting idle, so that I see its answer.
6. As a user, I want the launch tool kept out of the parent's transcript as a raw tool call, so that the parent stays readable.
7. As a user, I want a subagent that is still running in the background to stay "running" after the parent's turn ends, and the rest to go idle, so that the status is truthful.
8. As a user, I want stopping the parent to end its subagents as interrupted, so that nothing shows as Working forever.
9. As a user, I want no composer on a subagent's thread, so that I don't message something that can't take messages.
10. As a user without a readable agy profile, I want the row and card to appear anyway, with what the launch said, so that I'm not left with nothing.

## Implementation Decisions

**Generic ACP machinery (`ACP:610-636`, `696-718`, `859-875`, `4757-5066`)**

- **Flavour hook.** Add an optional hook to `AcpFlavor` (`acp/mod.rs`) that maps a root-session
  `tool_call` / `tool_call_update` to a subagent update:
  `{nativeTaskId, prompt, title, model, status, childSessionId, result, suppressNormalTool}`.
  Add optional transcript-reader and lifecycle hooks the same way.
  - `GENERIC_ACP` and Vibe set none. T3 has no standard ACP subagent signal; it uses only vendor
    extensions. Vibe has none in T3.
- **Create vs update.** An update with an empty prompt and no title only updates a known subagent and
  never creates one (`ACP:4789-4794`). Unless `suppressNormalTool == false`, no `dynamic_tool` item is
  written for the launching call.
- **Child thread id:** `subagent_thread(driver, providerInstanceId: <instance>, native_thread_id:
  "<rootSessionId>:task:<nativeTaskId>")` (`ACP:4805-4810`). Unlike Claude and Codex, this **includes
  the provider instance**. Extend SUB1's helper if it doesn't take one, and pin it with a test vector.
- **Item ids:** through `acpProviderItemNativeId`. With item identity v2 the native id is prefixed
  `provider-instance:<encodeURIComponent(instanceId)>:` (`ACP:829-840`, `2564-2584`). Check which form
  Kiln's ACP adapter already uses and stay consistent with it.

  | What | Native id |
  |---|---|
  | Subagent node and turn item | `<nativeTaskId>` |
  | Child root node | `<nativeTaskId>:child-root` |
  | Prompt | `<nativeTaskId>:prompt`, ordinal 100, `nativeItemRef` strength `weak` |

  Later child items take ordinals from 101.
- **Child thread:**
  - `makeSubagentChildThread` with `activeProviderThreadId: null`.
  - Title: `subagentThreadTitle({title, prompt, ordinal: <subagents so far>})`.
  - Model: the update's model, else the previous one; the child's `modelSelection` is the parent's
    with that model.
  - The row gets no `modelSelection`.
  - No runs, no provider turns.
  - Once a `childSessionId` is known: `provider_thread.updated` (`idle`, `appThreadId` = child,
    `forkedFrom` = the parent), and the row's `providerThreadId` is set (`ACP:4932-4962`).
- **Parent row** (`ACP:4817-4839`):
  - `runId` = the current run, `parentNodeId` = the run's root node;
  - `origin: "provider_native"`, `createdBy: "agent"`;
  - `providerThreadId` = null until a child session is known; `childThreadId`;
  - `nativeTaskRef: {driver, nativeId: <nativeTaskId>, strength: "strong"}`;
  - `prompt`, `title`;
  - **no progress line** (T3 sets none for ACP).
- **Event order:** the subagent node, the child root node (same status), `subagent.updated`, then the
  turn item (`ACP:4993-5060`).
- **Result:** the update's result, else the previous result, else the child's accumulated assistant
  text. A terminal result with no child text is also written as a child `assistant_message`, unless
  the status is `failed` (`ACP:4971-4983`).
- **`failed` becomes `interrupted`** when the turn was interrupted and the flavour has no way to tell a
  cancel (`ACP:4762-4767`).
- **Child-session notifications.** If agy ever sends notifications for a child session, route them by
  session id (`ACP:7139-7200`), buffering the ones that arrive before the subagent registers. Per
  `AG:117-118` it doesn't, except for the swarm `conversation_id`. Build the routing only if the
  recording shows such frames.

**Antigravity flavour**

- **Recognising a launch** (`AG:117-143`, `AGP:774-780`, `1013-1049`):
  - the tool `kind` is absent or `"other"`;
  - and either the `swarm` tool with `action: "add"`, or the title is one of:
    - `Running start_subagent`
    - `Run start_subagent?`
    - `Running invoke_subagent`
    - `Run invoke_subagent?`
    - `Run invoke_subagent`
  - `_meta.is_mcp_tool_call == true` is an MCP call, not a subagent.
- **Launch input** (`AGC:58-135`):
  - `rawInput` is `{Subagents: [{Role, Prompt}]}`, or a flat `{Role, Prompt}` (agy 1.5), or swarm
    `{action, name?, role?, brief?, n?, tasks?}`.
  - Title: the role; the roles joined with `", "` for a batch; or `Antigravity subagent batch`.
  - Prompt: the launch prompt, else a string `rawOutput`, the detail, or the title.
  - Model: `rawOutput.model` or `rawInput.model`.
  - `childSessionId`: `rawOutput.conversation_id` (swarm only).
- **Status:** `failed` → `failed`, `pending` → `pending`, anything else → `running`. **A finished
  launch call does not end the subagent** (`AntigravityAdapterV2.test.ts:88`).
- **One launch call is one subagent and one child thread, even for a batch.** In a batch the
  children's entries are merged by time and labelled with their role (`AGC:1066-1125`).
- **Transcript reader** (`AGC`). Read-only, under agy's profile directory (Kiln already resolves it:
  `GEMINI_HOME`, else `~/.gemini`; see `antigravity/usage.rs`). It only runs when the profile is
  readable; otherwise the row and card still appear from the launch fields.
  - **Proof of launch.** Open `antigravity-acp/conversations/<rootSessionId>.db` (SQLite, read-only).
    Its `steps` table holds protobuf step payloads. The `invoke_subagent` record (step field 143)
    lists the launch specs (role, prompt) and the children (`conversationId`, `logUri`)
    (`AGC:27-40`, `190-380`).
    - How a tool call is matched to its record: auto-approved calls carry `<sessionId>:<plannerStep>`,
      and the planner call's id is the proof. A permission prompt carries a random id, so the launch
      text must match exactly one record that no sibling claims (`findInvokeRecord`).
    - Only `[A-Za-z0-9-]{1,64}` ids are accepted.
    - Port the minimal protobuf field reader (`protoFields`, `AGC:139`) rather than adding a protobuf
      dependency.
  - **Each child's transcript:**
    `antigravity-acp/brain/<conversationId>/.system_generated/logs/transcript.jsonl`, reading only
    the tail.
    - Caps (`AGC:37-46`): 256 KiB per child, 512 KiB per batch, at most 16 children.
    - `transcriptToSubagentEntries` (`AGC:741-910`) turns the lines into reasoning, tool, assistant,
      user and error entries. Tools are typed by name (read, edit, execute, search, web search, web
      fetch, `AGC:386-410`).
    - The launch prompt's own system-message step is skipped.
    - Entry ids are prefixed `<conversationId>:`, even for a lone child, so ids hold if a sibling
      appears later.
    - Child item ids: `"<rootSessionId>:<nativeTaskId>:transcript:<itemId>"` (`ACP:4332-4500`).
  - **Polling:** every 1 s, then 2 s, then 5 s while the subagent is open, and once more on finalize.
    A trailing read catches a closing reply written after the child reported idle (`AG:332-349`,
    `ACP:2217`, `4592-4700`).
  - Read off the session's event loop (blocking file and SQLite I/O). Never write to agy's files.
- **Lifecycle:**
  - `subagentsIdleOnTurnCompletion`: when the parent turn completes, open subagents go `idle`; when it
    is interrupted or fails, they take its status (`AG:255`, `ACP:9820-9833`).
  - `subagentsOutlivingPrompt` keeps a detached child that agy reports still at work `running`
    (`readAntigravityChildrenAtWork`, `AGC:1594`; the swarm members file under
    `brain/<root>/.system_generated/`).
  - An interrupt carries open subagents over to the next turn, and late terminal updates apply to them
    (`ACP:3168`, `7054-7110`).
  - Process exit fails open children (`ACP:3455-3475`).
  - SUB1's stop and restart sweeps cover the rest.
- **Capabilities** stay as T3's: `supportsSubagents: true`, every other flag `false`.

**Docs**

- `providers.md`: the ACP flavour hook and Antigravity's reader.
- `orchestration.md` §1.4a.
- `DONE.md`.

## Testing Decisions

- **Record first.** Run a real agy session (isolated profile, Kiln's ACP recorder `acp_record`) that
  launches one subagent and then a batch of two. Commit:
  - the ACP transcript;
  - a **minimal** copy of the profile files the reader needs (the conversation `.db` and each child's
    `transcript.jsonl`), checked for secrets.

  This is the fixture for everything below. If agy's on-disk format has drifted from T3's reader,
  stop and report it rather than guessing.
- **Adapter replay** (prior art: `tests/fixtures/antigravity/*.ndjson`) over that recording and
  profile copy:
  - the row and card appear;
  - there is no `dynamic_tool` for the launch;
  - the child's items come from the transcript;
  - a batch is one child with role labels;
  - parent turn completion goes idle, and a detached child stays running;
  - an unreadable profile still gives the row.
- **Port T3's unit tests:**
  - `AntigravityAdapterV2.test.ts:88` (a finished launch call doesn't end the subagent), `2720`,
    `2789`, `3271`, and the thinking/tools/reply and closing-reply cases near `2925` / `3149`;
  - the reader cases in `AntigravityChildWork.test.ts`: record matching, id validation, caps, and
    batch ordering.
- **Generic-hook coverage without a vendor:** a unit test with a test flavour proving the hook
  creates, updates and suppresses as specified. `GENERIC_ACP` and Vibe stay unchanged; assert they
  still produce `dynamic_tool`.
- **Ids:** a vector for the ACP `subagent_thread` form with an instance.

## Out of Scope

- `orchestration.getNativeChildWork`, the "Subagent work" dialog on Antigravity children, and its
  strings ("Read only. These subagents cannot take messages.", …). T3 shows that dialog on top of the
  child thread (`NativeChildWorkQuery.ts`, `ChatView.tsx:3881-3887`). It needs its own ticket if
  wanted.
- Other ACP vendors (Claude-ACP, Devin, Copilot, Kiro, Grok). Kiln has none of them.
- Subagents for Mistral Vibe. T3 has none, and whether Vibe has a subagent tool at all is unverified.
- Anything SUB2 covers (the tree).
