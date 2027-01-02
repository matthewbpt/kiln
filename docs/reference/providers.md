# Provider adapters: Claude Code, Codex, Antigravity, Vibe

Research notes for Kiln: how T3 Code drives its agent providers, and how a Rust
server should do the same while staying wire-compatible with the T3 mobile app.

- Reference checkout: `~/projects/reference/t3code` at `1068d8a6`. Every path below
  is relative to that checkout unless it starts with `~` or `/`.
- Installed CLIs checked on 2026-11-28: `claude` 2.1.332, `agy` 1.4.0. `codex` 0.172.0 was
  verified on 2026-11-29 (Linux): the §3 handshake, `model/list`, `thread/start` and a turn work as
  documented (live smoke test `crates/kiln-providers/tests/codex_live.rs`).
- Lines marked **UNVERIFIED** are inferences or facts not confirmed against a running binary.

## Contents

1. [The adapter interface](#1-the-adapter-interface-provider-core)
2. [Claude driver](#2-claude-driver)
3. [Codex driver](#3-codex-driver)
4. [Antigravity driver](#4-antigravity-driver-acp)
4b. [Vibe driver](#4b-vibe-driver-acp-kilns-flavour)
5. [Injecting T3's MCP server](#5-how-t3-injects-its-own-mcp-server)
6. [Model manifest and catalogs](#6-model-manifest-model-lists-and-options)
7. [Recommended Rust design and replay tests](#7-recommended-rust-design)
8. [Provider instance settings (PROV1)](#8-provider-instance-settings-prov1)

---

### One-shot text generation

Thread titles use the local server's `textGenerationModelSelection` and
`threadTitleInstructions`. When the saved account or model is unavailable, the server tries
capable default instances of Codex, Claude and Antigravity, then configured instances. A
fallback keeps the saved selection. The same selection and fallbacks name new worktree
branches (`orchestration.md` §5.1). API `textGenerators` are outside Kiln's provider support.

Each request sends a prompt on stdin and expects structured JSON. Claude uses print mode,
structured output, disabled hooks and tools, strict MCP configuration, and a fixed Kiln working
directory. Codex uses ephemeral read-only exec, disables MCP servers listed for that account,
and disables hooks, plugins and connectors. Both support image attachments. Antigravity uses a
temporary ACP session, refuses tool and input requests, and is unavailable for profiles containing
global hooks or MCP servers. Title runs have a 180-second generation timeout, branch names 20 seconds;
neither uses the thread's conversation session.

## 1. The adapter interface (provider-core)

The contract lives in `packages/provider-core/src/server/ProviderAdapter.ts`. The "V2" name is
the only version left: the orchestrator (`apps/server/src/orchestration-v2/`) consumes nothing
else. The driver implementations do **not** live in `packages/provider-*`. Claude, Codex and
Antigravity live in `apps/server/src/orchestration-v2/Adapters/{Claude,Codex,Antigravity}AdapterV2.ts`,
with probes and catalogs in `apps/server/src/provider/`. `packages/provider-acp` is the shared ACP
adapter that Antigravity, Grok, Kiro and others reuse.

### 1.1 Three layers

| Layer | Where | Role |
|---|---|---|
| `ProviderDriver<Config>` | `packages/provider-core/src/server/driver.ts:130-141` | Per driver kind. Has `configSchema`, `defaultConfig`, and `create(input) -> ProviderInstance`. Different instances must share no mutable state (`driver.ts:129`). |
| `ProviderInstance` | `driver.ts:44-105` | One configured instance, such as "Claude (work account)". Carries `snapshot` (status, models, usage), `snapshotForCwd`, `refreshModels`, `textGeneration`, `auth`, and **`orchestrationAdapter: ProviderAdapterV2`**. |
| `ProviderAdapterV2` service | `ProviderAdapter.ts:897-918` | `getCapabilities()`, `planSelectionTransition()`, `openSession(input) -> ProviderAdapterV2SessionRuntime` (scoped), and the optional flag `checksVersionAtHandshake`. |

`ProviderDriverKind` is a branded slug (`packages/contracts/src/providerInstance.ts:17`). The
driver kinds used here are `"claudeAgent"`, `"codex"` and `"antigravity"`
(`packages/contracts/src/model.ts:121-130`; antigravity is at
`apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.ts:66`).

### 1.2 `ProviderAdapterV2SessionRuntime` methods

Defined at `ProviderAdapter.ts:770-895`. Methods marked *req* are required; the rest are optional,
and a missing one means "unsupported".

| Method | Req | Purpose |
|---|---|---|
| `events: Stream<ProviderAdapterV2Event>` | req | Single-consumer event stream. `subscribeEvents` is the broadcast variant (`:777-779`). |
| `ensureThread(EnsureThreadInput) -> ProviderThread` | req | Create or bind a native thread for an app thread (`:579-587`, `:807-809`). |
| `resumeThread({providerThread, threadId?, modelSelection?, runtimePolicy?, importedNativeSession?})` | req | Reload a native thread after restart (`:810-817`). |
| `startTurn(TurnInput)` | req | Send a user message and start a run (`:589-613`, `:824-826`). Returns once accepted; progress arrives on `events`. |
| `steerTurn(SteerInput)` | req | Inject a message into the running turn (`:633-643`). May fail with `ProviderAdapterSteerRunUnsupportedError` or `...SteerDeclinedError`. |
| `interruptTurn({providerThread, providerTurnId, requestRuntimeRestart?})` | req | Stop (`:645-649`). `ProviderAdapterInterruptTimeoutError` means the provider never confirmed (`:467-480`). |
| `respondToRuntimeRequest({requestId, decision?, feedback?, answers?})` | req | Answer approvals and user-input questions (`:651-656`). |
| `readThreadSnapshot`, `rollbackThread`, `forkThread` | req | History operations (`:658-699`). Rollback targets `thread_start` or a `provider_turn`. |
| `resumeTurn`, `compactThread`, `injectHistory`, `applyModelSelection`, `applyThreadTitle`, `stopTask`, `awaitBackgroundTasks`, `stopSubagent`, `unloadThread`, `uploadFeedback`, `nativeTurnKept`, `getModelContextWindow`, `canReuseContextUsage`, `normalizeThreadLoadModelSelection`, `hasPendingBackgroundWork[ForThread]` | opt | Feature-gated extras (`:780-874`). |
| `mcpApps {listTools, callTool, readResource}`, `mcpSignIn {start, complete, reconnect}` | opt | Interactive MCP apps and MCP OAuth (`:726-762`). Claude's control requests: `mcp_status`, `mcp_authenticate`, `mcp_oauth_callback_url`, `mcp_reconnect` (spec `MSI1`). Codex: see §Codex MCP sign-in. |
| Fields `instanceId`, `driver`, `providerSessionId`, `providerSession`, `canResumeAfterRestart`, `backgroundTasksEndWithProcess` | | Session identity and flags. |

Key inputs:

- **`ProviderAdapterV2RuntimePolicy`** (`:65-77`): `runtimeMode` (`approval-required` /
  `auto-accept-edits` / `auto` / `full-access`, defined at
  `packages/contracts/src/providerPolicy.ts:25-30`), `interactionMode` (`default` / `plan`,
  `providerPolicy.ts:45`), `cwd`, and the opaque `approvalPolicy` / `sandboxPolicy` (Codex-shaped).
  It also has `maxRuntimeMode` (the admin ceiling) and `workspace {folders[], extraRoots[]}`.
- **`ProviderAdapterV2TurnMessage`** (`:80-88`): `messageId`, `text`, `attachments[]`,
  `createdBy`, `creationSource`, `scheduledTaskId`, `senderThreadId`.
- **`TurnInput`** also carries `runId`, `runOrdinal`, `attemptId`, `rootNodeId`, `providerThread`,
  `modelSelection`, `appContext[] {key, text, updatedAt}` (MCP "app notes"), `inlineContextLength`
  and `agentFeedback`.
- **`OpenSessionInput`** (`:567-577`): `threadId`, `providerSessionId`, `modelSelection`,
  `runtimePolicy`, `promptSuggestions`, `resumeFromSession`, `initialNativeThreadId`.

Errors are tagged structs (`:253-565`). Their union is `ProviderAdapterV2Error`, and each carries
`driver` plus ids. The adapter must report two cases as typed errors:
`ProviderAdapterOpenSessionError.requiresSignIn` and `ProviderAdapterThreadInUseError` (the native
thread is owned by another process, so the caller must not fall back).

### 1.3 Runtime events (field level)

`ProviderAdapterV2Event` (`ProviderAdapter.ts:101-250`). Every event has `type` and
`driver: ProviderDriverKind`.

| `type` | Fields |
|---|---|
| `app_thread.created` | `appThread: OrchestrationV2AppThread`, `createOnly?` |
| `provider_session.updated` | `providerSession: OrchestrationV2ProviderSession` |
| `provider_thread.updated` | `providerThread`, `pendingBackgroundWork?`, `sessionScoped?`, `retainedNativeTurnIds?` |
| `thread_model_selection.updated` | `threadId`, `instanceId`, `changes[] {id, from, to}` (for example, the agent leaving plan mode) |
| `provider_turn.updated` | `threadId?`, `providerTurn: OrchestrationV2ProviderTurn`, `retainedRuntimeRequestIds?` |
| `node.updated` | `node: OrchestrationV2ExecutionNode` |
| `subagent.updated` | `subagent: OrchestrationV2Subagent` |
| `message.updated` | `message: OrchestrationV2ConversationMessage` |
| `turn_item.updated` | `turnItem: OrchestrationV2TurnItem`, `sessionScoped?` |
| `steer.updated` | `threadId`, `runId`, `messageId`, `status: pending/completed/cancelled` |
| `background_work.updated` | `providerTurnId`, `pending: bool` |
| `background_work.lost` | `threadId`, `providerThreadId`, `tasks[]: PendingBackgroundTask` |
| `command_output.delta` | `threadId`, `itemId`, `chunk` (not persisted; live viewers only) |
| `prompt_suggestion.updated` | `threadId`, `runId`, `text` (not persisted) |
| `runtime_request.updated` | `threadId?`, `runtimeRequest: OrchestrationV2RuntimeRequest` |
| `plan.updated` | `plan: OrchestrationV2PlanArtifact` |
| `turn.terminal` (success) | `providerThreadId`, `providerTurnId`, `runOrdinal`, `status: completed/interrupted/cancelled`, `failure: null`, `reason?`, `threadDisposition: reusable/broken`, `promptDropped?`, `retainedRuntimeRequestIds?` |
| `turn.terminal` (failed) | the same, plus `failureItemOrdinal`, `failureItemId?`, `status: "failed"`, `failure: ProviderFailure`, `retry?`, `retryStartedAt?`, `childTurnsContinue?` |

A provider turn's `model` is what the provider reported running, never what was asked for, and
absent until then: Claude's root assistant messages (not `<synthetic>`, dated ids mapped by
`resolveClaudeReportedModelSlug`), Codex's settings or reroute as the turn completes. ACP agents
report none. A run's `executedModel` is that of its active attempt's latest turn.

A failed turn's `error` item is made from the terminal, not by the adapter (`ProviderEventIngestor` →
`makeProviderFailureTurnItem`): one row per failed turn, `status: failed`, titled "Usage limit reached"
for `usage_limit`, else "Provider error". Kiln's adapters publish no error item of their own at the end of
a turn; the domain writes the run's single failure item when the run ends (`ingest::turn_completed`,
BG1). Before BG1 both did, so every failure showed twice.

The payload types are in `packages/contracts/src/orchestrationV2.ts`. **These are what reach the
mobile app through projections**, so Rust serde must match them exactly, including optional-key
vs `null` semantics.

- `OrchestrationV2ProviderRef` (`:180-187`): `{driver, nativeId|null, strength: strong/weak/none, fingerprint?, ordinal?}`.
- `OrchestrationV2ProviderSession` (`:1111-1137`): `id, driver, providerInstanceId, status (starting/ready/running/waiting/stopped/error), cwd, model|null, capabilities, extensionStatuses[] {key,text}, startupPhase?, startupPhaseThreadId?, createdAt, updatedAt, lastError|null`.
- `OrchestrationV2ProviderThread` (`:1264-1299`): `id, driver, providerInstanceId, providerSessionId|null, appThreadId|null, ownerNodeId|null, nativeThreadRef|null, nativeConversationHeadRef|null, status (not_loaded/idle/active/archived/closed/error), firstRunOrdinal, lastRunOrdinal, handoffIds[], forkedFrom|null, pendingBackgroundTasks[], contextUsage|null, nativeMetadata|null, goal|null, createdAt, updatedAt`.
- `OrchestrationV2ProviderTurn` (`:1358-1384`): `id, providerThreadId, nodeId, runAttemptId|null, nativeTurnRef|null, nativeThreadRef?, ordinal, status (pending/running/completed/interrupted/failed/cancelled), startedAt|null, completedAt|null, tokenUsage?, turnTokenUsage?, model?, promptDropped?`.
- `OrchestrationV2ExecutionNode` (`:912-950`): `kind` is one of root_turn, assistant_message, reasoning, plan, todo_list, tool_call, approval_request, user_input_request, subagent, hook or system, plus status and native refs.
- `OrchestrationV2TurnItem` (`:1914-2152`): discriminated by `type`. Base fields are at `:1789-1815` (`id, threadId, runId, nodeId, providerThreadId, providerTurnId, nativeItemRef, parentItemId, ordinal, status, title, startedAt, completedAt, updatedAt`, plus `tool*` presentation hints). Variants: `notification`, `user_message`, `assistant_message {phase?, delivery?, messageId, text, streaming}`, `reasoning {text, streaming}`, `proposed_plan {planId, markdown, streaming}`, `todo_list {planId, steps[], explanation?}`, `user_input_request {requestId, questions[], questionAnswer?}`, `file_change {fileName, additions?, deletions?, diffStr?, oldStr?, newStr?, changes?}`, `command_execution {input, output?, exitCode?, monitor?, completionWake?}`, `file_search`, `web_search`, `approval_request {requestId, requestKind, prompt?, reason?, fullAccessOverride?, appName?, pushHooks?, options?}`, `checkpoint`, `run_interrupt_request`, `run_interrupt_result`, `system_notice`, `error {failure, retry?}`, `compaction`, `handoff`, `fork`, `thread_created`, `secret_request`, `link_request`, `feedback_request`, `subagent`, and `dynamic_tool {toolName, input, output?}`.
- `OrchestrationV2ProviderFailure` (`:1748-1756`): `class` (usage_limit, provider_error, transport_error, permission_error, validation_error or unknown), `message`, `code|null`, `retryable|null`, `resetAt?`, `verificationUrl?`.

### 1.4 Capability flags

`OrchestrationV2ProviderCapabilities` (`orchestrationV2.ts:302-447`) groups booleans and strengths
under `sessions`, `threads`, `turns`, `streaming`, `tools`, `approvals`, `planning`, `subagents`,
`context`, `checkpointing`, `identity` (strong/weak/none for native thread, turn, item and request
ids) and `runtimePolicy.enforcement` (`native` or `client-boundary`). Each adapter publishes a
constant set:

| Flag (selection) | Claude | Codex | Antigravity (ACP base + overrides) |
|---|---|---|---|
| `sessions.supportsMultipleProviderThreadsPerSession` | false (one CLI per thread) | **true** (one app-server, many threads) | false |
| `sessions.supportsModelSwitchInSession` | true | true | true |
| `sessions.supportsRuntimeModeSwitchInSession` | false | true | true |
| `threads.canReadThreadSnapshot` | false | true | false |
| `threads.canRollbackThread` / `canForkThread` | true / true | true / true | true (fresh session + replay) / false |
| `turns.exposesNativeTurnId` | false | true | false |
| `turns.supportsActiveSteering` | true | true | false (ACP base). Antigravity >= 1.5.0 steers by sending a new prompt. |
| `turns.supportsSteeringByInterruptRestart` | false | true | true |
| `streaming.streamsToolOutput` | false | true | true |
| `approvals.supportsApplyPatchApproval` | false | true | false |
| `approvals.approvalsHaveNativeRequestIds` | true | true | false |
| `planning.emitsProposedPlan` | true | true | false |
| `subagents.supportsSubagents` | true | true | true |
| `identity.nativeTurnIds` | weak | strong | weak |
| `runtimePolicy.enforcement` | native | native | client-boundary |

Sources: Claude `ClaudeAdapterV2.ts:656-751`, Codex `CodexAdapterV2.ts:355-452`, ACP base
`packages/provider-acp/src/server/adapter.ts:954-1048`, Antigravity overrides
`AntigravityAdapterV2.ts:68-84`.

### 1.5 Session lifecycle

1. The orchestrator's `ProviderSessionManager` (`apps/server/src/orchestration-v2/ProviderSessionManager.ts`)
   picks an instance, issues a per-thread MCP credential (§5, `ProviderSessionManager.ts:660-700`),
   and calls `adapter.openSession(...)` inside a scope.
2. The adapter spawns or reuses a process and emits `provider_session.updated` with `status`
   `starting`, then `ready`. While spawning it sets **`startupPhase`**, a free-form string.
   Values seen: `"launch"` (the next turn will start a new process), `"mcp"` (waiting for MCP servers),
   `"resume"` (loading a native session) and `"plugins"` (the contract comment). Sources:
   `orchestrationV2.ts:1124-1130`, Claude `ClaudeAdapterV2.ts:7055-7071`, ACP
   `adapter.ts:9613-9630` and `:9242`, `:10373`. Codex reports per-thread
   `startupPhaseThreadId` (`CodexAdapterV2.ts:2585-2598`). Clients ignore phase values they don't know.
3. `ensureThread` or `resumeThread` returns a `ProviderThread` with `nativeThreadRef` (Claude
   session uuid, Codex thread id, ACP sessionId).
4. `startTurn` makes the adapter emit `provider_turn.updated(running)`, `node.updated(root_turn)`,
   then streams `turn_item.updated` and `message.updated`. It ends with exactly one `turn.terminal`.
5. Stopping calls `interruptTurn`. Teardown closes the scope, and the process is killed.

### 1.5a Process lifecycle (Kiln, `kiln-providers/src/process`)

Internal; nothing here is on the wire. Every provider process (sessions, probes, one-shot text
generation, version and usage checks) starts through the registry's `Supervisor`.

- Each starts in its own process group. Ending it covers the group **and** its descendants, since
  agent CLIs put shell tools in groups of their own: SIGTERM, 2 s, SIGKILL. Dropping the handle
  does this on a plain thread; `Supervisor::shutdown` does it for everything and waits.
- The server ends them on `RunningServer::shutdown` (bounded, even with a request or effect stuck).
  `kiln-server serve` shuts down on SIGINT, SIGTERM and SIGHUP (a second signal stops waiting) and on
  `kiln-server stop` (`kiln-server/src/control.rs`). The app's server is such a process too
  (`kiln-server/src/detached.rs`): its providers go on when `kiln` quits or crashes, unless
  `--stop-server-on-quit` ties the server to the app.
- `<home>/processes/<pid>-<start>.json` records each one and the server that owns it: pid, group,
  start time (plus boot id on Linux), executable, and a count and hash of the arguments (they can
  hold tokens), and the socket it listens on, if any, which goes with it. At startup, and before opening a thread's session, records whose owner is gone are
  checked: a process is ended only if start time, group and executable or arguments still match.
  Other records are just removed.
- Not covered: a descendant that left the group and whose parent had already exited, and group
  members that outlive a recorded process which is itself gone (nothing proves the group is ours).

### 1.6 Pending requests (approvals and questions)

Every adapter does the same thing (see Claude `canUseToolEffect`, `ClaudeAdapterV2.ts:13475-13738`,
and Codex `CodexAdapterV2.ts:6384-6463`):

1. A native permission or question callback arrives.
2. The adapter builds three artifacts and emits them in order: `node.updated` (kind
   `approval_request` or `user_input_request`), `runtime_request.updated` (status `pending`), and
   `turn_item.updated` (type `approval_request` or `user_input_request`).
3. It stores a `Deferred` in `pendingRuntimeRequests: Map<RuntimeRequestId, {type, decision|answers}>`.
4. `respondToRuntimeRequest` completes that deferred. The native callback then returns, and the
   adapter emits a resolved `runtime_request.updated`.
5. If the native side withdraws the request (its abort signal fires), the request is cancelled.

`OrchestrationV2RuntimeRequest` (`orchestrationV2.ts:1422-1447`): `id, nodeId, providerTurnId,
nativeRequestRef, kind` (`command | file-read | file-change | mcp-elicitation | permission |
dynamic_tool_call | user_input | auth_refresh`), `status: pending/resolved/expired/cancelled`,
`responseCapability` (`{type:"live", providerSessionId, supportsFeedback?}`, `{type:"message"}` or
`{type:"not_resumable", reason}`), `createdAt, resolvedAt, decision?, feedback?, answers?`.

- Decisions: `accept | acceptForSession | acceptAlways | decline | cancel` (`providerPolicy.ts:58-64`).
- Answers: `Record<questionId, unknown>` (`providerPolicy.ts:92`).
- Questions: `OrchestrationV2UserInputQuestion` (`orchestrationV2.ts:1576-1595`): `{id, header,
  question, options[] {label, description, value?, preview?}, multiSelect?, allowCustomAnswer?,
  initialAnswer?, required?}`.

### 1.7 Usage limits

`ProviderUsageLimitsUpdate {windows[]}` (`packages/contracts/src/providerUsageLimits.ts:72-74`). Each
window is `ServerProviderUsageWindow {id, kind: session/weekly/monthly/other, label, modelIds?,
providerIds?, usedPercent 0..100, resetsAt?, windowDurationMins?}` (`:8-19`). Updates merge by window
`id` into the instance snapshot through `ManagedServerProvider.applyUsageLimits`
(`packages/provider-core/src/server/snapshot.ts:10-31`). Sources:

- Claude: `rate_limit_event.rate_limit_info.rateLimitType` maps `five_hour` to the "Session" window
  and `seven_day` to "Weekly" (`apps/server/src/provider/claudeUsageLimits.ts:25-26`). It also reads
  the SDK usage call during probes (`ClaudeProvider.ts:549-560`).
- Codex: notification `account/rateLimits/updated` (`CodexAdapterV2.ts:5396`) and request
  `account/rateLimits/read`. `primary`/`secondary` become 5-hour/weekly windows, or monthly for
  Free/Go plans (`apps/server/src/provider/codexUsageLimits.ts:59-68`).
- Codex usage-limit `resetAt` (`failureResetAt`, `CodexAdapterV2.ts:1435`; Kiln `codex::reset`, wired in
  `codex::session` `usage_limit_reset`): null for ChatGPT sharing caps
  (`subscription_sharing_usage_limit_exceeded`, `..._workplace_individual_usage_limit_exceeded`, or the
  "has reached their Subscription Sharing usage limit" prose). Otherwise the latest `resetsAt` of the
  exhausted (>=100%) windows of the session's merged snapshot. Partial updates preserve omitted
  fields and clear explicit nulls. Model-specific `limitId`s are ignored. If an exhausted window
  lacks a reset, the snapshot cannot supply one. With no usable snapshot, Kiln reads
  `account/rateLimits/read` (10 s; `rateLimitsByLimitId.codex` else `rateLimits`), preserving a push that
  arrives during the read. It then falls back to the failure text ("Try again at 3:37 PM." /
  "try again at Nov 11th, 2026 3:37 PM.") using the configured Codex process's `TZ` or the local zone.
  Current T3 can use the text before probing. Both add a minute for the omitted seconds and use
  the later instant of a repeated DST hour. Kiln ignores elapsed reset times and publishes valid
  ones as ISO strings with milliseconds. A reset still unknown at the terminal is
  backfilled: T3 re-emits the limited failure item when a later `account/rateLimits/updated` yields one;
  Kiln's adapter emits `usage_limit_reset.updated {providerTurnId, resetAt}`, the server mapper turns it into
  `ProviderInput::FailureResetKnown`, and the domain re-emits the run's `failure` item with `resetAt`
  (only for a usage-limit failure with no reset yet), so the shell's `usageLimitResetAt` and ORC6 recovery
  follow. Cleared when the session starts its next turn.
- Antigravity: `apps/server/src/provider/Drivers/antigravityUsageReader.ts` (not studied in detail; **UNVERIFIED**).

---

## 2. Claude driver

### 2.1 How T3 runs Claude Code

T3 uses the **Claude Agent SDK** (`@anthropic-ai/claude-agent-sdk ^0.3.321`,
`apps/server/package.json:38`) in Node. The SDK spawns the `claude` CLI as a child process and talks
NDJSON over stdin/stdout. T3 sets `pathToClaudeCodeExecutable` to the user's binary
(`ClaudeAdapterV2.ts:2748-2750`). The process model is **one long-lived streaming `query()` per
thread**: prompts are offered as an async iterable, and the process stays alive between turns.
Options are built in `makeClaudeQueryOptions` (`ClaudeAdapterV2.ts:2581-2795`):

- `model` = compiled API model id. `effort` comes from the model option `effort`. Thinking is
  `{type:"adaptive", display:"summarized"}`, plus `settings.showThinkingSummaries:true` unless the
  model disables thinking.
- **Thread identity:** a new thread passes `sessionId: <nativeThreadId>`, so T3 chooses the Claude
  session UUID. A resumed thread passes `resume: <nativeThreadId>`. `resumeSessionAt` is used for
  rollback (`:2647-2649`).
- `tools: {type:"preset", preset:"claude_code"}`, or the read-only list `["Read","Glob","Grep"]`
  (`:756-766`).
- `permissionMode` comes from the runtime policy (table below). `allowDangerouslySkipPermissions`
  is set for bypass. `canUseTool` is installed in nearly every mode, because T3 must catch
  `AskUserQuestion`, `ExitPlanMode` and the user's ask rules (`:1632-1633`, `:3869-3916`).
- `includePartialMessages: true` (token streaming), `promptSuggestions`, `title`,
  `additionalDirectories` (cwd, extra roots, attachments dir, `--add-dir` launch args), and `cwd`.
- `systemPrompt: {type:"preset", preset:"claude_code", append: <T3 runtime + orchestration instructions>}` (`:2754-2771`).
- `mcpServers: {"t3-code": {type:"http", url, headers:{Authorization}, timeout: 65min}}` and
  `allowedTools: ["mcp__t3-code__*"]` (§5, `:2913-2946`).
- `hooks.Stop` / `hooks.SubagentStart` as JS callbacks (`:2773-2783`).
- `env` includes `T3CODE_THREAD_ID=<threadId>` (`:1796`). The user's `launchArgs` are parsed and
  folded in as `extraArgs` (`:2614-2626`).

Runtime policy to Claude `permissionMode` (`permissionModeForClaudeRuntimePolicy`, `:3800-3846`):

| T3 | Claude |
|---|---|
| `interactionMode: plan` | `plan` (the permission callback is always installed) |
| `approval-required` | `default` (+ `canUseTool`) |
| `auto-accept-edits` | `acceptEdits` (+ `canUseTool`) |
| `auto` | `auto` (+ `canUseTool`); falls back to `default` if auto is disabled by settings |
| `full-access` | `bypassPermissions` (+ `--allow-dangerously-skip-permissions`); falls back to `auto` or `default` when bypass is disabled by managed settings |
| read-only sandbox | `dontAsk` + read-only tools |

### 2.2 What the SDK sends to the CLI

This was extracted from the SDK bundle on this machine,
`~/.bun/install/cache/@anthropic-ai/claude-agent-sdk@0.2.117@@@1/sdk.mjs`. That is an older version
than T3's ^0.3.321, so newer flags may exist (**UNVERIFIED** for 0.3.x). `ProcessTransport.initialize()`
builds the argv:

```
claude --output-format stream-json --verbose --input-format stream-json
  [--thinking adaptive|disabled | --max-thinking-tokens N] [--thinking-display summarized|omitted]
  [--effort low|medium|high|xhigh|max] [--max-turns N] [--max-budget-usd X]
  [--model M] [--agent A] [--betas a,b] [--json-schema JSON]
  [--permission-prompt-tool stdio]          # when canUseTool is set
  [--continue] [--resume <session-id>] [--allowedTools a,b] [--disallowedTools a,b]
  [--tools ""|default|a,b] [--mcp-config '{"mcpServers":{...}}'] [--setting-sources=user,project]
  [--strict-mcp-config] [--permission-mode M] [--allow-dangerously-skip-permissions]
  [--fallback-model M] [--include-hook-events] [--include-partial-messages]
  [--add-dir D]... [--plugin-dir D]... [--fork-session] [--resume-session-at <msg-uuid>]
  [--session-id <uuid>] [--no-session-persistence] [--settings <json|file>] [--<extraArg> v]...
env: CLAUDE_CODE_ENTRYPOINT=sdk-ts (unless set), NODE_OPTIONS removed, DEBUG removed
```

Everything else goes through the **control protocol** on stdin. The first message is an `initialize`
control request carrying `hooks` (callback ids), `sdkMcpServers`, `systemPrompt`,
`appendSystemPrompt`, `agents`, `title`, `promptSuggestions` and similar
(`agentSdkTypes`: `sdk.d.ts:2398-2423`). **The preset `append` text travels in
`initialize.appendSystemPrompt`, not in `--append-system-prompt`.** T3 relies on this
(`ClaudeAdapterV2.ts:2627-2633`).

`claude --help` (2.1.332) confirms the public flags above and adds `--permission-prompts host|none`,
`--replay-user-messages`, `--forward-subagent-text`, `--exclude-dynamic-system-prompt-sections`,
`--system-prompt-snapshot`, `--autocompact`, `--prompt-suggestions` and `--bare`.
`--permission-prompt-tool`, `--thinking`, `--thinking-display` and `--resume-session-at` are **not
listed** in `--help`. They are hidden but used by the SDK. `--permission-prompt-tool stdio` was
verified to work (see 2.4). `--thinking adaptive --thinking-display summarized` and `--settings
'{"showThinkingSummaries":true}'` were verified on 2.1.332 by the `kiln-providers` live smoke test
(2026-11-29), as was a stdin user line with a `uuid` and no `session_id`. `--resume-session-at`
was verified on 2.1.355 with `--resume`, alone and with `--fork-session --session-id` (2.6).

### 2.3 Driving `claude` from Rust (no SDK)

Spawn one process per thread with the argv above, using piped stdio and `cwd` = thread cwd. Every
line in either direction is one JSON object.

**Host to CLI (stdin):**

```jsonc
// 1. handshake (send before the first user message; the SDK awaits it)
{"type":"control_request","request_id":"r1","request":{"subtype":"initialize",
  "appendSystemPrompt":"<T3 instructions>","promptSuggestions":false,"title":"Thread title",
  "hooks":{"Stop":[{"matcher":null,"hookCallbackIds":["hook_0"]}]}}}
// 2. a user turn (content is a string or Anthropic content blocks; images are base64 blocks)
{"type":"user","session_id":"","message":{"role":"user","content":"hello"},"parent_tool_use_id":null}
// steering mid-turn: same shape with "priority":"next" ("now" cancels in-flight tools; T3 avoids it)
{"type":"user","message":{...},"parent_tool_use_id":null,"priority":"next","uuid":"<uuid>"}
// 3. other control requests
{"type":"control_request","request_id":"r2","request":{"subtype":"interrupt"}}
{"type":"control_request","request_id":"r3","request":{"subtype":"set_model","model":"claude-opus-5-5"}}
{"type":"control_request","request_id":"r4","request":{"subtype":"set_permission_mode","mode":"plan"}}
{"type":"control_request","request_id":"r5","request":{"subtype":"apply_flag_settings","settings":{"effortLevel":"high","fastMode":null}}}
{"type":"control_request","request_id":"r6","request":{"subtype":"stop_task","task_id":"..."}}
{"type":"control_request","request_id":"r7","request":{"subtype":"rename_session","title":"..."}}
// 4. answers to CLI-initiated control requests
{"type":"control_response","response":{"subtype":"success","request_id":"<cli id>","response":{...}}}
{"type":"control_response","response":{"subtype":"error","request_id":"<cli id>","error":"msg"}}
```

**CLI to host (stdout):** any `SDKMessage` (`sdk.d.ts:2804`), plus `control_request`,
`control_response`, `control_cancel_request {request_id}` and `keep_alive`. The SDK's read loop is
`sdk.mjs` `readMessages()`: it routes `control_response` by `request_id`, dispatches
`control_request`, and drops `keep_alive`.

- `system/init`: `{cwd, tools[], mcp_servers[{name,status}], model, permissionMode, slash_commands, skills, plugins, claude_code_version, session_id}` (`sdk.d.ts:3158-3189`).
- `stream_event`: `{event: BetaRawMessageStreamEvent, parent_tool_use_id, uuid, session_id}` (`:2855-2862`). The event is `message_start`, `content_block_start` (`text`, `thinking` or `tool_use`), `content_block_delta` (`text_delta`, `thinking_delta` or `input_json_delta`), `content_block_stop`, `message_delta` (usage) or `message_stop`.
- `assistant`: a full `BetaMessage` snapshot per completed message, with `parent_tool_use_id` (non-null means a subagent) (`:2186-2193`).
- `user`: tool results (`tool_result` blocks), plus `tool_use_result` with structured output.
- `result`: `subtype` is `success`, `error_during_execution`, `error_max_turns` or similar. It has `is_error, result, stop_reason, terminal_reason, usage, modelUsage, total_cost_usd, permission_denials, errors[], api_error_status` (`:2935-2979`). This is the turn terminal.
- `system` subtypes: `status {status: compacting|requesting|null, permissionMode}`, `compact_boundary`, `api_retry {attempt, max_retries, retry_delay_ms, error_status}`, `task_started / task_progress / task_updated / task_notification` (background tasks and subagents), `session_state_changed {idle|running|requires_action}`, `hook_started / hook_response`, `thinking_tokens`, `background_tasks_changed`, `commands_changed` and `informational`.
- `rate_limit_event {rate_limit_info: {status, resetsAt, rateLimitType, utilization, ...}}` (`:2910-2933`), `prompt_suggestion {suggestion}`, `tool_progress` and `auth_status`.

**Permission callbacks** (`--permission-prompt-tool stdio`): the CLI sends

```json
{"type":"control_request","request_id":"<id>","request":{"subtype":"can_use_tool","tool_name":"Bash",
 "input":{...},"permission_suggestions":[...],"blocked_path":null,"decision_reason":"...",
 "decision_reason_type":"rule","title":"...","display_name":"...","tool_use_id":"toolu_..","agent_id":null}}
```

(`sdk.d.ts:2503-2520`). The host replies with a `control_response` whose `response` is a
`PermissionResult` (`sdk.d.ts:1719-1731`): either `{"behavior":"allow","updatedInput":{...},
"updatedPermissions":[...],"toolUseID":"..","decisionClassification":"user_temporary"}` or
`{"behavior":"deny","message":"..","interrupt":true?,"toolUseID":".."}`. The SDK copies
`toolUseID` from the request (`sdk.mjs` `processControlRequest`). The CLI may withdraw a pending
request with `control_cancel_request`; cancel the matching T3 runtime request when that happens.

Other CLI-initiated control requests are `hook_callback {callback_id, input, tool_use_id}`,
`mcp_message {server_name, message}` (only for in-process "sdk" MCP servers, which T3 doesn't use
for its own server), `elicitation {mcp_server_name, message, mode, url, requested_schema}` and
`request_user_dialog {dialog_kind, payload}`.

### 2.4 Verified handshake (2.1.332)

```sh
printf '%s\n' '{"type":"control_request","request_id":"r1","request":{"subtype":"initialize","appendSystemPrompt":"x","promptSuggestions":false}}' \
 | claude -p --output-format stream-json --verbose --input-format stream-json \
     --permission-prompt-tool stdio --permission-mode default --no-session-persistence --model sonnet
```

This sent no prompt and made no model call. The CLI emitted `system/hook_started`,
`system/hook_response` (SessionStart hooks), then
`{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{...}}}`.
The response keys were `commands, agents, output_style, available_output_styles, models, account,
pid, claude_code_version, current_permission_mode, fast_mode_state, session_state, capabilities, ...`.
`models[]` entries look like
`{"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus 5.5","supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"],"supportsAdaptiveThinking":true,"supportsFastMode":true,"supportsAutoMode":true,"supportsThinkingOff":false}`.
This list is what T3's probe feeds `claudeReportedModels` (§6). `system/init` was **not** emitted
before the first user message.

### 2.5 Models, effort, plan mode, interrupt, resume

- **Model:** use `--model <apiModelId>` at spawn, or `set_model` live. T3 switches live only when
  `canApplyClaudeSelectionLive` holds (`ClaudeAdapterV2.ts:2417-2427`): the thinking toggle is
  unchanged, effort isn't being cleared, and the pinned alias is unchanged. Otherwise it restarts
  the process with `--resume`. If a custom model shares an alias name, T3 pins it with the env var
  `ANTHROPIC_DEFAULT_<ALIAS>_MODEL` (`:2668-2675`).
- **Effort:** use `--effort` at spawn, or `apply_flag_settings {effortLevel, fastMode, ultracode}`
  live (`:2429-2436`). The manifest maps the pseudo-efforts `ultracode` to `xhigh` and `ultrathink`
  to `null` (prompt-injected: T3 prefixes the prompt; `applyClaudePromptEffortPrefix`).
- **Plan mode:** `--permission-mode plan` or `set_permission_mode`. T3 intercepts `ExitPlanMode` in
  `can_use_tool`. It emits the plan as a `proposed_plan` turn item, then **denies** the call with
  the message "The client captured your proposed plan. Stop here…" (`:13601-13619`).
- **AskUserQuestion:** intercepted in `can_use_tool`, which emits a `user_input_request`. When
  answered, T3 replies `allow` with `updatedInput: {questions, answers}` (`:13531-13599`).
- **Interrupt:** `control_request {subtype:"interrupt"}`. The CLI then emits a `result` (classified
  by `terminal_reason` / `errors[]`: `aborted_streaming`, `aborted_tools`, "interrupt",
  "cancel"; `:5184-5207`).
- **Resume and session ids:** pass `--session-id <uuid>` on first launch and `--resume <uuid>`
  afterwards. Transcripts live under `~/.claude/projects/<cwd-slug>/<uuid>.jsonl`. Rollback and fork
  use the SDK's `forkSession` / `getSessionMessages` in a worker (`ClaudeAdapterV2.ts:1576-1630`,
  rollback `:16050`), which rewrite transcript files. In Rust, reimplement them with
  `--resume <id> --fork-session --resume-session-at <assistant-msg-uuid> --session-id <new>`. Kiln
  forks with those flags (verified on 2.1.355, `claude_live.rs`): the new transcript holds the source
  up to that message, under the same message uuids, so the fork can be rewound to it later. A missing
  source session or message makes the CLI exit before it answers `initialize`.
- **Turns added outside Kiln** (`claude --resume` in a terminal; `kiln-server/src/terminal_turns.rs`).
  T3 restarts an open process that missed messages, but never a session with a pinned head
  (`liveProcessMissedTranscriptMessages`). Kiln checks before every turn it sends, open session or
  not: if another program's turn follows the thread's `nativeConversationHeadRef` on the
  transcript's active branch, it reopens there and adds a notice. Seen in CLI 2.1.358:
  - The active branch is the last user or assistant row, followed back by `parentUuid`. A
    `compact_boundary` row has no parent, and its `logicalParentUuid` is often a row that was never
    written: the row before it in the file is the one it follows.
  - `entrypoint` says who wrote a row: `cli` for the terminal, `sdk-ts` for Kiln and T3.
  - `--resume-session-at` takes user, compaction-summary and assistant rows, also a `tool_use` with
    no result. An unknown uuid is an error ("No message found with message.uuid of").
  - A session that Kiln had open can go on by itself (a wake) from where it was, which puts the turns typed elsewhere on a branch of
    their own. Kiln says so once, on the thread's next turn (`TERMINAL_TURNS_LEFT_BEHIND`): Claude no longer sees them.
  - The CLI ignores a rewind, so rows up to the rollback's time that follow the head are undone, and
    so is all that descends from them.
  - Reopening ends background work. The first message then fails with a warning, and a person's
    next message goes ahead (T3 keeps the stale process instead, which loses the turns).
- **Steer:** write another `user` line with `"priority":"next"` (`:15308-15311`).

### 2.6 How T3 maps Claude messages to events

The main router is in `ClaudeAdapterV2.ts`, from about `:11400` to `:13100`.

| Claude input | T3 events |
|---|---|
| prompt offered | `provider_turn.updated(running)`, `node.updated(root_turn)`, `turn_item.updated(user_message)` |
| `stream_event` `message_start` | resets per-message block state and emits context usage (`:11884-11890`) |
| `content_block_start/delta(thinking)` | `reasoning` item, id `"<msgId>:thinking:<n>"`, streaming deltas (`:11899-11924`) |
| `content_block_start/delta(text)` | `assistant_message` item, id `"<msgId>:text:<n>"` (`:11926-11955`); deltas are coalesced (`ProviderTextDeltaCoalescer.ts`) |
| `content_block_stop` | completes the reasoning or text item (`:11956-11977`) |
| `assistant` snapshot | backfills text that didn't stream, and starts tool calls for `tool_use` blocks |
| `tool_use` block | `node.updated(tool_call)` plus a turn item typed by tool name (`CLAUDE_KNOWN_TOOL_CLASSIFICATIONS`, `:4168-4192`): Bash becomes `command_execution`; Edit, MultiEdit, Write and NotebookEdit become `file_change`; WebSearch and WebFetch become `web_search`; Read, Grep, Glob, Task and anything else become `dynamic_tool`. `Agent`/`Task` launches become `subagent.updated` plus a `subagent` item. `TodoWrite` becomes `plan.updated(todo_list)` and a `todo_list` item (`:12748-12765`). |
| `user` `tool_result` | completes the tool item with output; `tool_use_result` carries structured data |
| `can_use_tool` | `approval_request` or `user_input_request` (§1.6). `requestKind` comes from the tool table (Bash is `command`, edits are `file-change`, reads are `file-read`) |
| `elicitation` | `approval_request` with kind `mcp-elicitation` (`:13743-13800`) |
| `system/task_*` | background work, `subagent.updated`, `background_work.updated`, `command_output.delta` (task output tail: `ClaudeTaskOutputTail.ts`) |
| `system/compact_boundary`, `status:compacting` | `compaction` item (`:12162-12200`) |
| `system/api_retry` | `error` item with `retry` (`:12303`) |
| `rate_limit_event` | usage-limit update (§1.7) (`:11604`) |
| `prompt_suggestion` | `prompt_suggestion.updated` (`:11569`) |
| `result` | `turn.terminal` (`completed`, `interrupted` or `failed`, with `ProviderFailure`). HTTP 429 or `usage_limit` gives class `usage_limit` (`:5397-5411`). Rate-limit evidence in the turn also counts (`usageLimited`, `:13098-13180`): a `rate_limit_event` with `status: rejected` and no overage (`overageStatus` allowed/allowed_warning, `isUsingOverage`, `overageInUse`; an `allowed` event clears its window), or a root assistant frame with `error: "rate_limit"` (its `api_error_params.rate_limit_info` names window and `resetsAt`), when the result has no API status or 429 and its `terminal_reason` is absent, `api_error` or `blocking_limit`. Then a `blocking_limit` is the limit (else a full context window) and the message without a 429 is "Claude usage limit reached. Send the message again once the limit resets."; with a 429 it stays "Claude API rate limit reached. Try again later.". `resetAt` is the latest `resetsAt` (epoch seconds → ISO, ms) of the rejected windows, null if any is unknown. The CLI's text ("You've hit your 5-hour limit · resets 5:40pm (Europe/Berlin)") is not parsed. Kiln: `claude::turn` (`on_rate_limit`, `assistant_rate_limit`, `limit_reset_at`), ORC5 |

Decision to `PermissionResult` (`permissionResultFromDecision`, `:4962-5004`):
`accept` becomes `allow` (`user_temporary`). `acceptForSession` becomes `allow` plus
`updatedPermissions` (suggestions re-targeted to `destination:"session"`, or
`addRules [{toolName}]`; `user_permanent`). `decline` becomes `deny` "User declined tool execution."
`cancel` becomes `deny` with `interrupt:true`. Feedback text becomes the deny message
"The user declined this tool call and said:\n…".

---

### 2.7 Turns Claude starts on its own (wakes) and compaction

Verified live against `claude` 2.1.333 (Haiku) and T3's recordings
(`claude_background_task_wake`, `_monitor_wake`, `_wake_before_queued_prompt`).

- A background Bash/Monitor/Agent (`task_started` with `is_backgrounded: true`) that ends after
  its turn makes the CLI emit, unprompted: `background_tasks_changed`, `task_updated`,
  `task_notification {task_id, tool_use_id, status, summary: "Background command \"…\" completed
  (exit code 0)"}`, then a whole turn (`system/init`, assistant, `result` with
  `origin: {kind: "task-notification"}`). No `user` frame. A Monitor wake looks the same.
- T3 (`ClaudeAdapterV2.ts` `wakeBuffers`, `offerWakeContinuation`; `ProviderContinuationService`):
  frames arriving while no turn runs are buffered; once a root init/assistant/user/result proves a
  wake began, a continuation is offered, which dispatches `message.dispatch {createdBy: agent,
  creationSource: provider, notification, text: <task_notification summary> | "Background task
  completed.", dispatchMode: queue_after_active}`; that run drains the buffer instead of prompting.
- Ours: the actor buffers idle frames and emits `ProviderEvent::WakeRequested {notice, detail}`; the
  server's pump dispatches that message; `turn_start` calls `ProviderSession::start_wake_turn` for a
  provider-made notification message, which replays the buffer and writes nothing. In a user
  turn, a `task-notification` result is never the turn's end (Claude can run a wake ahead of a
  queued prompt; the prompt's own result follows). An empty settle (`num_turns: 0`, empty result)
  starts nothing.
- The background roster (`task_started` / `background_tasks_changed` / `task_notification`) is
  reported as `ProviderEvent::BackgroundTasksUpdated` → the provider thread's
  `pendingBackgroundTasks`; `t3_background_wait` marks entries `awaited`.
- Claude's own subagents (SUB1, `claude/subagents.rs`): an `Agent` `tool_use` is remembered,
  `system/task_started` (not `local_bash`) starts a subagent (its model is the launch's `model`,
  else its owner's; `spawn_depth > 1` marks it nested), `task_progress` sets its progress while
  running (not for backgrounded ones), and `task_notification` settles it (`completed`; `stopped` →
  `cancelled`; anything else `failed`; its summary is the result). A foreground one also settles on
  its `tool_result` (an `isAsync` / `async_launched` ack does not). Frames with a non-null
  `parent_tool_use_id` belong to the subagent and never reach the parent turn. Reported as
  `ProviderEvent::SubagentUpdated { subagent: NativeSubagent }` and
  `ProviderEvent::SubagentItemUpdated { task_id, turn_item }` (runless items for the child
  thread: thinking as `<uuid>:thinking:<i>`, replies by message uuid, tool calls, and
  `task:<id>:result`). A stop or exit ends open subagents (`interrupted` for a stop, else
  `failed`/`cancelled`).
- Compaction (`/compact` or automatic): `status: compacting`, `status: null, compact_result`,
  `system/init`, `compact_boundary {compact_metadata: {trigger, pre_tokens, post_tokens, …}}`, a
  synthetic `user` summary (`isSynthetic: true`, not shown), `<local-command-stdout>`, and an empty
  `result` (`num_turns: 0`). Mapped to a `compaction` item (`Compacting context` → `Context
  compacted`, `beforeTokenCount` / `afterTokenCount`, item id = the status frame's uuid).

### 2.8 Hooks of the interactive CLI (Kiln's Terminal threads, verified with 2.1.358)

Kiln records a Terminal thread from `type: "http"` hooks set in the launch's own `--settings` file, and one `type: "command"`
hook for `SessionStart`.

- They fire for `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `Stop`, `StopFailure`,
  `SubagentStart`, `SubagentStop`, `PreCompact`, `PostCompact` and `SessionEnd`. `SessionStart` never arrived over HTTP.
- **`SessionStart` does run `type: "command"` hooks.** Its payload has `source` (`startup` at launch, `clear` after `/clear`),
  `session_id` and `transcript_path`; after `/clear` it comes about 25 ms after `SessionEnd`, and `/resume <id>` runs it too. Claude is given
  what such a hook prints. Kiln's appends the payload to a file in the launch's private folder, which it polls, so that a
  conversation entered without a prompt is not forgotten in a crash. A hook command shows in process arguments: no token there.
- Of several `--settings`, the last replaces the others whole, so Kiln joins an instance's own with its hooks.
- `prompt_id` names the turn. A prompt typed mid-turn has the running turn's id. If no tool result follows, Claude takes it
  up after `Stop` as a new turn with a new id and no `UserPromptSubmit`; several are joined into one.
- Another `Stop` hook can make Claude go on: same `prompt_id`, and the later `Stop` has `stop_hook_active: true`.
- `/compact` fires only `PreCompact` and `PostCompact`, plus the `SubagentStop` of a hidden helper. `/clear` fires `SessionEnd` with reason
  `clear`; the process stays and the next prompt has a new `session_id`. `/resume <id>` does the same with reason `resume`.
- Leaving with `/exit` fires `SessionEnd` with the session the CLI was in then, so it names a new one even if no prompt followed.
  SIGTERM and SIGHUP fire it too (reason `other`).
- `<id>.jsonl` exists from a session's first prompt on, or from the `/clear` that began it. Without it `--resume <id>` exits 1 ("No
  conversation found") and `--session-id <id>` works; with it `--session-id <id>` exits 1 ("already in use"). `--resume` keeps the id.
- **After Claude was killed mid-turn** (SIGKILL or SIGTERM; during a tool, a reply or a permission prompt, or before any reply),
  `--resume` opens at an empty prompt and does nothing: no hook, title `✳`. A cut-off call shows as "Interrupted · What should
  Claude do instead?", text that was streaming is lost, and the next prompt is a normal turn that knows of the earlier one.
  A background subagent is reported as "didn't finish before the previous session ended", without a turn.
- With `CLAUDE_CODE_RESUME_INTERRUPTED_TURN=1` it goes on by itself instead ("Continue from where you left off.") and **runs the
  cut-off command again**, with no `UserPromptSubmit`. Kiln takes the variable out of a Terminal thread's environment.
- Ended by SIGTERM or SIGHUP Claude exits with 143 or 129, not by the signal; by SIGINT with 0. A command it was running can
  outlive it when only Claude itself is killed.
- `PermissionRequest` fires when the CLI shows a prompt, beside that prompt: for tools the permission mode doesn't allow, for
  `AskUserQuestion` (with its questions) and for `ExitPlanMode`. It has no `tool_use_id`; the `PreToolUse` just before it has. What a mode
  or auto's classifier allows fires none. A subagent's carries its `agent_id`, and can come after the parent's `Stop`.
- No hook tells of the answer. Approved: `PostToolUse` once the tool is done. Refused with an instruction: only `PostToolBatch`. Refused
  otherwise, also a question: an interrupt row, no hook; for a subagent, its `SubagentStop`. Web-fetch subagents fire no start or stop.
- **A held `PermissionRequest` can answer the prompt** (`claude/requests.rs::answer`), which stays usable meanwhile (not a subagent's) and goes away once answered:
  `{hookSpecificOutput: {hookEventName: "PermissionRequest", decision}}`, where `decision` is as for `can_use_tool` (§2.3).
  - `allow` with `updatedInput` works for tools, `AskUserQuestion` (`{questions, answers}`) and `ExitPlanMode`. For a plan, `allow`
    without `updatedInput` changes nothing: the prompt stays. `updatedPermissions` for the session is honoured.
  - `deny` gives Claude the `message` and it goes on. With `interrupt: true` the turn ends with an interrupt row; a subagent is stopped
    without a `SubagentStop`.
  - No body, a lost connection or the hook's timeout: the prompt stays. A hook held for 10 minutes was still obeyed.
  - Claude decides which answer counts, and doesn't say. Kiln takes back an answer it accepted only when the hook no longer
    waits for it (`answer_lost`); one sent as the prompt was answered at the terminal can't be told apart.
  - Esc at the prompt closes the hook's connection; allowing there does not, and a later answer is ignored.
  - **A subagent's prompt shows only once its hook is over** (they all run in the background, also with `run_in_background: false`):
    until then the terminal shows nothing of it and the title stays `◐`. So Kiln lets those hooks go when someone types in the
    terminal; the prompt is there about 0.1 s later. With text in the input Claude has the user clear it before they can answer.
  - Parallel subagents' hooks are answered independently.
- The title is `✳` while any prompt waits, whatever else runs, and `◐`/`◑` again when the last one is answered.
- A refused connection costs no time; a server that hangs costs each hook its `timeout`, then the CLI goes on.
- The CLI shows a hook's response body after `/compact`, so answer without one.
- Esc and Ctrl-C fire no hook, and nor does refusing a permission or a question. The transcript (`transcript_path` in each
  payload) gets a `user` row with the turn's `promptId`, no `origin`, and one text block: `[Request interrupted by user]`,
  or `[Request interrupted by user for tool use]`.
- Esc before any reply text shows, with no tool called yet, leaves **neither hook nor row**: Claude puts the prompt back in its
  input. The same goes for a `/compact` that is stopped. The `Notification` hook with `idle_prompt` did not come either
  (75 s). Only the terminal's title (OSC 0) shows it: it begins with `◐` or `◑` while Claude works, `✳` when it is idle or
  asks the user something.
- **What Esc does, typed by Kiln** (`terminal_threads/watch.rs`). It stops a turn at once while a tool runs or text streams, and closes a
  permission prompt or a question, which stops the turn too. The first Esc only closes the suggestions for `/` or `@`, `?`, Ctrl-R, Ctrl-O or a
  dialog like `/help`, or leaves vim's insert mode; the second stops the turn. Typed text stays in the input in all of these. A
  queued message starts at once as the next turn, so a second Esc would stop that. At an idle prompt one Esc does nothing;
  two in quick succession are a shortcut: they clear the input, or with nothing in it open the rewind menu.
- A typed prompt's row is written after its `UserPromptSubmit` hook is answered. It has `origin.kind: "human"`, but not always: the same
  2.1.358 stopped writing it on 2026-12-25. `!command` and commands like `/model` leave rows of tags (`<bash-input>`,
  `<command-name>`) without an `origin`, and no prompt hook (`!command` can still start a turn, with a `Stop`).
- With `disableAllHooks`, `allowedHttpHookUrls` or `--bare` no hook arrives, and the transcript is written as usual.
- **Subagents** (`claude/hook_subagents.rs`). `PreToolUse` of `Agent` has the description, prompt and `subagent_type`;
  `SubagentStart` follows at once with only `agent_id` and `agent_type`; `PostToolUse` links them (`tool_response.agentId`,
  `isAsync: true`, `resolvedModel`). They always ran in the background, also with `run_in_background: false`. Their own tool
  hooks carry `agent_id`; the `prompt_id` there is the thread's current one, or missing after `/clear`, which leaves them running.
- `SubagentStop` has the reply, and still lists the subagent in `background_tasks`. Helpers of Claude's own send one with an
  empty `agent_type` and no start.
- A **nested** subagent's `Agent` call carries its owner's `agent_id`. The owner stops while it waits, is then missing from
  `background_tasks`, and gets another `SubagentStart` with the same id when the inner one is done. A finished one that gets a
  `SendMessage` starts again the same way.
- One that is stopped (`TaskStop`, or Ctrl-X Ctrl-K) fires **no** `SubagentStop`: the next `Stop` no longer lists it, and a
  notification with `<status>killed</status>` follows.
- When background work ends, Claude submits a prompt to itself: `UserPromptSubmit` with one `<task-notification>` (`task-id`,
  `status`, `summary`, `result`), one turn for each. Mid-turn it comes after a tool result, with the running turn's `prompt_id`.
  The transcript's user row has `origin.kind: "task-notification"`, but is written only after the hook is answered.
  Claude Code 2.1.358 can also record a notification absorbed mid-turn as a `queued_command` attachment, with
  `attachment.origin.kind: "task-notification"` and the running prompt ID on a row in its parent chain. The
  attachment's timestamp is from when the notification entered the queue. Kiln captures the baseline before answering
  a new prompt's hook and waits briefly for a matching new transcript row before attributing the prompt to Claude.
- `Stop.background_tasks` also lists shells (`type: "shell"`).
- `/model <name>` typed in the CLI saves the user's default model in `settings.json`. Don't script it.

## 3. Codex driver

### 3.1 Spawn

- Command: `<binaryPath> app-server -c thread_unload_delay_secs=0 [launchArgs…]`
  (`apps/server/src/provider/codexLaunchArgs.ts:19-27`). The env var `T3CODE_CODEX_LAUNCH_ARGS`
  overrides the launch args (`:4-12`).
- Env: `CODEX_INTERNAL_ORIGINATOR_OVERRIDE="T3 Code"` and an expanded `CODEX_HOME`
  (`apps/server/src/provider/CodexProvider.ts:610-640`).
- There is **one shared app-server per instance**, serving every Codex thread. Each frame is
  routed by `threadId` (`CodexAdapterV2.ts:1849`), with elicitations using `turnId` when supplied
  (§3.3). The process shares its environment, so set per-thread identity in per-thread config.
- **Kiln's transport differs.** T3 uses stdio. Kiln appends `--listen unix://PATH`, so that Codex's
  own CLI can attach to the same server (`codex resume <id> --remote unix://PATH`), and falls back to
  stdio, logging why, when the socket doesn't open (`codex/socket.rs`). Seen with Codex 0.177.4:
  - The socket speaks WebSocket, one JSON-RPC message in each text message.
  - Codex makes PATH a symlink to a `0600` socket in `/private/tmp/codex-daemon-<uid>/` (`0700`).
    It removes both on SIGTERM, but neither when killed.
  - On SIGTERM it waits for running turns, so Kiln's shutdown kills it after the 2 s grace period.
  - It hangs up over a frame of more than 16 MiB or a message of more than 64 MiB, and on a client
    that reads too slowly. A lost connection ends every thread on the instance.
  - `--stdio` and `--listen` exclude each other, and `--listen` can be given once.

### 3.2 Wire protocol

The protocol is JSON-RPC, over stdio one JSON object per line (`\n`), **without** the
`"jsonrpc":"2.0"` member. Recorded frames look like `{"id":1,"method":"initialize","params":{…}}` and
`{"id":1,"result":{…}}`, and notifications are `{"method":"…","params":{…}}`. Sources:
`packages/effect-codex-app-server/src/protocol.ts:111` and `:461`, and fixture
`apps/server/src/orchestration-v2/testkit/fixtures/simple/codex_transcript.ndjson`. Types are
generated from upstream JSON Schema at `openai/codex/codex-rs/app-server-protocol/schema/json{,/v1,/v2}`,
pinned to ref `687a119f…` (`packages/effect-codex-app-server/scripts/generate.ts:16-19`, `:701-703`).
The method catalog is `src/_generated/meta.gen.ts:5-216`.

Handshake (`CodexAdapterV2.ts:2250-2300`):

```jsonc
→ {"id":1,"method":"initialize","params":{"clientInfo":{"name":"T3 Code","title":"T3 Code","version":"0.0.44"},
    "capabilities":{"experimentalApi":true,"optOutNotificationMethods":["turn/diff/updated"],
    "extensions":{"io.modelcontextprotocol/ui":{"mimeTypes":["text/html;profile=mcp-app"]}}}}}
← {"id":1,"result":{"userAgent":"t3code_desktop/0.156.1 (...)","codexHome":"...","platformFamily":"unix","platformOs":"linux"}}
→ {"method":"initialized"}
```

T3 parses the version from `userAgent` and checks it against the manifest compatibility ranges
(`>=0.156.0` supported, `<0.149.0` broken; `model-manifest.json`). A second initialize returns
error `-32600 "Already initialized"`. The initialize timeout is 30 s.

Client to server requests T3 uses:

- `config/read {cwd, includeLayers}`
- `thread/start` (`V2ThreadStartParams`: `cwd, model, config{}, approvalPolicy?, sandbox?, baseInstructions?, developerInstructions?, threadSource?`; `schema.gen.ts:55882`)
- `thread/resume {threadId, …}`, `thread/fork`, `thread/read {threadId, includeTurns}`, `thread/revert` (`CodexThreadRevert.ts`), `thread/compact/start`, `thread/name/set`, `thread/settings/update {serviceTier}`, `thread/unsubscribe`, `thread/inject_items`
- `turn/start` (below), `turn/steer {threadId, expectedTurnId, input[], clientUserMessageId?}` returns `{turnId}`, `turn/interrupt {threadId, turnId}`
- `model/list {cursor?}` (paginated), `account/read`, `account/rateLimits/read`, `skills/list {cwds[], forceReload?}` (→ `{data: [{cwd, skills[], errors[]}]}`; cached until `forceReload`), `mcpServerStatus/list`, `feedback/upload`

### Codex MCP sign-in (`MSI3`)

Verified against the installed Codex 0.177 schema (`codex app-server generate-json-schema`) and
`CodexAdapterV2.ts:1087-1103`, `:2938-2965`, `:5780-5815`, `:9913-10040`.

- **Detect.** `mcpServer/startupStatus/updated` with `status: "failed"` and either
  `failureReason: "reauthenticationRequired"` (expired sign-in) or an `error` containing `mcp login`
  (never signed in; Codex has no better flag). Codex sends it on thread start, usually before a turn
  exists, so hold it and raise the `system_notice` in the next turn: id `mcp-startup-failed:<turn>:<server>`,
  title `MCP server <s> failed to start`, message = the `error` text (or `MCP server <s> failed to start.`),
  `mcpSignIn: {server}`. Tell it once per distinct message; a `ready` status forgets it. T3 raises the
  same notice for every failed server (without `mcpSignIn`); Kiln only raises the sign-in ones.
- **Start.** `mcpServerStatus/list {serverName, threadId, detail: "toolsAndAuthOnly"}`: if an entry has
  `runtimeStatus: "connected"` there is nothing to sign in (`authorizationUrl: null`). Otherwise
  `mcpServer/oauth/login {name, threadId}` -> `{authorizationUrl, loginId?}`. With `threadId`, Codex
  reconnects the server in that thread once the sign-in succeeds. Codex starts a listener on the
  authorization URL's `redirect_uri` (loopback, on the machine Codex runs on); remember its `redirect_uri`
  and `state` query parameters by server name.
- **Complete.** Codex reports `mcpServer/oauthLogin/completed {name, success}` when a browser reached its
  listener. If that has not happened, validate the pasted address (the redirect's origin and path, exactly
  one `state` equal to ours, exactly one non-empty `code` or `error`, no userinfo or fragment, at most 16 KiB;
  scheme optional), refuse non-loopback hosts, GET it on the listener without following redirects (10 s;
  a refusal is fine, a browser may have got there first), then wait for the notification (30 s, or 2 s
  if the GET failed). No reconnect is needed after this.
- **Reconnect** (gateway sign-ins only in T3) is `config/mcpServer/reload` with no params.
- Errors are `ProviderMcpSignInError {server, detail}`; Kiln's wording is in `codex/mcp_sign_in.rs`.

`turn/start` is built in `buildCodexTurnStartParams` (`CodexAdapterV2.ts:921-1034`):

```jsonc
{"threadId":"…","input":[{"type":"text","text":"…"} /* or image/localImage */],
 "cwd":"…","model":"gpt-6-astra","summary":"auto","effort":"medium","serviceTier":"fast"?,
 "approvalPolicy":…, "approvalsReviewer":"user"|"auto_review", "sandboxPolicy":{"type":"workspaceWrite","writableRoots":[…]},
 "additionalContext":{"t3_code_…":{"kind":"application"|"untrusted","value":"…"}},
 "collaborationMode":{"mode":"default"|"plan","settings":{"model":"…","reasoning_effort":"…"}}}
```

Runtime mode to Codex settings (`codexRuntimeModeTurnDefaults`, `:859-906`):

| T3 | approvalPolicy | reviewer | sandboxPolicy |
|---|---|---|---|
| approval-required | `untrusted` | user | `readOnly` |
| auto-accept-edits | `on-request` | user | `workspaceWrite` |
| auto | `on-request` | `auto_review` | `workspaceWrite` |
| full-access | `{granular:{mcp_elicitations:true, request_permissions:false, rules:false, sandbox_approval:false, skill_approval:false}}` | user | `dangerFullAccess` |

Plan mode is `collaborationMode.mode = "plan"`, sent on every turn so that leaving plan mode clears it.

### 3.3 Server notifications and requests, and the mapping

Notifications handled (`CodexAdapterV2.ts:5300-7900`):

| Codex | T3 |
|---|---|
| `turn/started {threadId, turn}` | `provider_turn.updated(running)` with a strong native turn id |
| `item/started {item, startedAtMs, threadId, turnId}`, `item/completed` | turn items by `item.type`: `agentMessage` becomes `assistant_message`; `reasoning` becomes `reasoning`; `commandExecution` becomes `command_execution`; `fileChange` becomes `file_change`; `mcpToolCall` and `dynamicToolCall` become `dynamic_tool` (with MCP-app presentation); `webSearch` becomes `web_search`; `plan` becomes `proposed_plan`; `collabAgentToolCall` and `subAgentActivity` become `subagent` / `subagent.updated`; `contextCompaction` becomes `compaction`; `userMessage` becomes `user_message`; `imageGeneration` / `imageView` become dynamic tool output (`:5857-6280`) |
| `item/agentMessage/delta {delta,itemId,threadId,turnId}` | streaming `assistant_message` text (`:5300`) |
| `item/reasoning/summaryTextDelta`, `item/reasoning/textDelta` | streaming `reasoning` |
| `item/commandExecution/outputDelta` | `command_output.delta` |
| `item/plan/delta`, `turn/plan/updated {plan[], explanation}` | `proposed_plan` streaming; `todo_list` + `plan.updated` |
| `thread/tokenUsage/updated` | `provider_thread.updated.contextUsage`, turn token usage |
| `account/rateLimits/updated` | usage-limit update |
| `model/rerouted` | the named turn's `model` once it completes (`reportedTurnModel`); later turns have none until `thread/settings/updated` |
| `mcpServer/startupStatus/updated {threadId, name, status: starting\|ready\|failed\|cancelled, error?, failureReason?: "reauthenticationRequired"}` | `startupPhase: "mcp"`; a `failed` one that needs a sign-in becomes a `system_notice` with `mcpSignIn` (§Codex MCP sign-in) |
| `mcpServer/oauthLogin/completed {name, success, error?, loginId?, threadId?}` | Ends a sign-in. The app-server is shared by every thread, so sign-ins are matched by server `name` (as T3 does), not by thread |
| `thread/goal/*`, `thread/settings/updated`, `thread/closed`, `hook/completed`, `error` | goal, selection, failure items |
| `turn/completed {threadId, turn}` | `turn.terminal` (`:7888`) |

Server to client requests (`:6384-6910`):

| Codex request | Kind | Response |
|---|---|---|
| `item/commandExecution/requestApproval {threadId, turnId, itemId, approvalId?, command, reason, networkApprovalContext, …}` | `command` | `{decision: "accept"\|"acceptForSession"\|"decline"\|"cancel"}`. Under full access T3 auto-accepts (`:6394-6405`), and `acceptAlways` is sent as `acceptForSession` |
| `item/fileChange/requestApproval` | `file-change` | same decision shape |
| `item/permissions/requestApproval` | `permission` | scope `session` or `turn` (`:773-780`) |
| `mcpServer/elicitation/request` | `mcp-elicitation` | `{action: "accept"\|"decline"\|"cancel", content?, _meta?}` (`CodexMcpElicitation.ts`) |
| `item/tool/requestUserInput {itemId, questions}` | `user_input` | `{answers: {...}}` (`:6852-6906`) |
| legacy `execCommandApproval`, `applyPatchApproval` | command, file-change | v1 shapes |
| `item/tool/call` (dynamic tools), `account/chatgptAuthTokens/refresh` | | managed auth only |

MCP elicitation routing follows `CodexAdapterV2.ts:6602-6710`. Use the native `turnId` when
present. When it is null or omitted, use the active turn on `threadId`. Without a matching
turn, or when the form cannot be accepted, return `{action: "cancel"}` in a JSON-RPC result
and log a warning. URL-mode requests also cancel.

Turns started in full access accept answerable forms immediately. T3 still prompts for its own MCP tools
when `t3-code` or `t3-code-direct` has recorded a pending approval with the same thread
and message. Kiln has no equivalent MCP registry and applies the ordinary full-access
rule to those server names. Other runtime modes open a live `mcp-elicitation` approval.
The `approval_request` item carries the message as `prompt`, the app name and options.
The form's native request and item reference is `mcp-elicitation:<serverName>`.

An accept reply fills the form with its one-time choices, persistence flags and defaults.
Where the schema and metadata support persistence, the approval options include session
or permanent approval and the reply adds `_meta.persist` (`session` or `always`). Decline
and cancel reply with the action alone. When Codex reports `serverRequest/resolved`, the
adapter releases the pending request without replying again. Turn settlement cancels any
remaining approval.

### 3.4 Codex native subagents (SUB3)

Completed v1 `spawnAgent` calls register each receiver thread. In v2,
`subAgentActivity` with `kind: "started"` registers the child on either item snapshot.
The app-server router claims a child's thread for its parent's session as soon as it
sees the spawn event. It replays buffered notifications after the spawn and routes
later requests to the same session. Each child has its own Codex turn state and uses
the ordinary item mapping for commands, file changes, reasoning, messages and tools.
The first v1 prompt comes from the spawn call. Native user-message echoes appear in
the child from its second turn onward.

The parent's card follows the child's commands or tools and final answer, with result
and status updates from Codex's collaboration tools. Model selection comes from the
spawn or a bounded `thread/read` lookup with a `thread/resume` fallback. Codex settings
updates and reroutes can replace it. The child does not inherit the parent's reasoning
effort in the projection.

The session tracks active descendants as background work and interrupts their native
turns on stop, including turns that start after the stop. A completed or failed direct
child can wake its idle parent with its result as a new message. A later turn on an
existing child moves the card to the current parent run and clears its previous result.
Requests from descendants are shown under their top-level ancestor on the root
thread, and answers use the original Codex JSON-RPC request id.

### 3.5 Codex's CLI on Kiln's app-server (Kiln's Terminal threads, verified with 0.177.4)

`codex resume <thread id> --remote unix://<socket>` attaches the TUI to an app-server that runs with `--listen unix://<path>`.
Kiln puts a relay between the two (`codex/session/relay.rs`), one per launch, and is itself another client of the same thread.

- **Several clients of one thread.** All that hold it (`thread/start`, `thread/resume`) get its notifications and its server requests.
  The first answer to a request counts, and nobody is told whose it was, so the relay passes on only one (`Answers`): an answer
  from elsewhere is claimed before it is recorded, and the TUI's is dropped from then on. The request's `id` is the same for every
  client. The others get `serverRequest/resolved` and the TUI closes its prompt. `turn/interrupt` from
  one client stops a turn another began, and the TUI keeps what is typed in its input.
- **Before the TUI opens**, Kiln starts the thread. A thread without a turn can't be resumed ("no rollout found for thread id …")
  until it has a name (`thread/name/set`). `thread/settings/update` sets policy, model, effort and plan mode; the TUI follows it.
- **MCP tools reach typed turns**: the `config` of `thread/start` or `thread/resume` belongs to the thread, not to the client. A
  thread that is loaded ignores a new `config`. It unloads once every client has unsubscribed or gone and no turn runs, so a new
  launch waits until `thread/loaded/list` no longer has it, then resumes with its own MCP token.
- **The update menu** comes before the TUI attaches, when Codex finds a newer version. `-c check_for_update_on_startup=false`
  turns it off for that launch.
- **What the TUI sends.** A prompt is `turn/start`, during a turn `turn/steer`; `!command` is `thread/shellCommand`, which makes a turn
  without a user message. `/new` is `thread/start` (no `config` or `cwd`), then `thread/unsubscribe` of the old thread. `/resume` lists and
  reads threads, then `thread/resume`; `/fork` is `thread/fork`. `/side` is a fork with `ephemeral: true`.
- An error answer to any of these is shown, and the TUI goes on as before; a refused `turn/start` puts the prompt back in the input.
- **The baseline.** `turn/start` waits in the relay until the run and its baseline checkpoint are recorded (8 s at most), so the first
  run's baseline is the folder as the prompt found it. A later run's is the checkpoint at the end of the run before. A turn
  that Codex starts by itself (a goal, a queued message) can't wait: if it is the first, its earliest changes may be missing.
- `/quit` and Ctrl-C at an empty input exit 0. When the app-server dies the TUI stays at "Reconnecting to server…", so Kiln closes it.
- **One conversation, one writer** (both CLIs, `terminal_threads/conversations.rs`). A conversation another Kiln thread owns stays that
  thread's: a CLI that goes into it gets a notice and Kiln keeps the thread's own for resuming. While a CLI is in a conversation,
  another thread's CLI doesn't open it and a Chat thread's message to it fails unsent, saying where it is open. Claude's CLI can't
  be refused: if another thread is at work there (its CLI, or a Chat turn), Kiln closes the one that came last and never answers
  its waiting hook, so the prompt doesn't go on. Codex's relay reserves a conversation of nobody's while a CLI opens it.
- **The first message** is kept until the commit that stores the thread's first user message, and goes with the next launch if the CLI closed before that
  (at Claude's trust question, for one). Not if Claude's transcript exists: it took the message.
- Kiln doesn't record `/side`, nor take runs back when a conversation is rolled back in the CLI.

---

## 4. Antigravity driver (ACP)

### 4.1 Integration

Antigravity is a **flavor of the shared ACP adapter**: `makeAcpAdapterV2` in
`packages/provider-acp/src/server/adapter.ts` takes the flavor object built in
`AntigravityAdapterV2.ts:232-330`. The process runtime is
`packages/provider-acp/src/server/AcpSessionRuntime.ts`, and the protocol client is `packages/effect-acp`.
Antigravity-specific quirks live in `apps/server/src/provider/acp/Antigravity*.ts`.

- **Spawn:** `<antigravity executable> acp --gemini-dir <profile.geminiHome> --app-data-dir antigravity-acp`,
  with `cwd` = thread cwd, `extendEnv: false` and a curated env (`apps/server/src/provider/antigravityAuthSupport.ts:547-574`).
  Login is the same command plus `--login` (`apps/server/src/provider/Drivers/AntigravityDriver.ts:496-498`).
- **Binary:** T3 downloads a managed build into `<baseDir>/tools/antigravity-acp/<platform>-<arch>/versions/…`.
  The executable is named `antigravity` on Unix and `agy.exe` on Windows. The release manifest URL
  is `https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests`, with assets
  on `storage.googleapis.com/antigravity-public/antigravity-cli/…` checked by sha512
  (`AntigravityInstallation.ts:190-205`, `antigravityCliRelease.ts:1-60`). A user path or override
  binary also works.
- **Version gate:** T3 >= 0.1.10 requires runtime `>=1.5.0 <2`
  (`apps/server/src/provider/model-manifest.json:90-98`). Behavior also changes by version: `agy acp`
  1.5.0 steers with a new prompt, and 1.5.1 opens all models to non-allowlisted clients
  (`AntigravityAcpSupport.ts:75-90`). **The installed `agy` here is 1.4.0, and its `--help` lists
  no `acp` subcommand.** `agy acp --help` prints the generic usage, so `acp` is hidden or missing in
  1.4.0 (**UNVERIFIED**). Test against a managed >= 1.5 build.

### 4.1a Verified against `agy` 1.5.19 / `agy acp` 1.5.20 (2026-11-29)

Recorded live by `crates/kiln-providers/examples/acp_record.rs` (transcripts in
`crates/kiln-providers/tests/fixtures/antigravity/`); this corrects the 1.4.0 notes above.

- `agy --version` prints `1.5.19`; **`agy acp` exists** (`agy acp --help` lists `--gemini-dir`,
  `--app-data-dir`, `--login`, `--add-dir`, `--dangerously-skip-permissions`, …). The ACP server
  reports `agentInfo {name: "Antigravity ACP Server", version: "1.5.20"}`. Invocation used:
  `agy acp --app-data-dir antigravity-acp` (T3 also passes `--gemini-dir <profile>`; omitted here
  so agy uses `~/.gemini`, where its sign-in lives).
- `initialize` takes the "negotiating" request the TS client sends: `protocolVersion: 2`, v2
  `info`/`capabilities` **and** v1 `clientCapabilities`/`clientInfo`. The answer is v1-shaped
  (`protocolVersion: 1`, `agentInfo`, `agentCapabilities`). It has **no `mcpCapabilities`** (the
  1.1.1 fixture had `http`/`sse`), but it accepts `type: "http"` servers in `session/new` and
  connects to them at once (`POST <url>` with the `Authorization` header, first call `server/discover`,
  then `GET /.well-known/oauth-protected-resource`), so the Rust adapter injects HTTP regardless of
  the missing advertisement. `_meta.antigravity.systemPrompt.append: true` is advertised.
- `authenticate {methodId: "oauth-personal"}` answers `{_meta.antigravity.tier}`.
- `session/new` returns `models {availableModels, currentModelId}` (legacy ids with the thinking
  level baked in, e.g. `gemini-3.8-flash-low`), `modes {default, accept-edits, auto, plan}` and
  `configOptions` `model` (family ids, e.g. `gemini-3.8-flash`), `thought_level` and `mode`. Setting a
  legacy id through `session/set_config_option {configId: "model"}` works and the agent answers with
  the family id and a new `thought_level`. The agent then emits a `config_option_update`,
  `available_commands_update` (every installed skill: huge; the recorder trims it) and
  `usage_update {used, size}`.
- Tool calls arrive as `tool_call` (`status: in_progress`, `kind: execute`, `rawInput.CommandLine`),
  a `tool_call_update` `pending`, then `session/request_permission {toolCall, options: [allow
  (allow_once), deny (reject_once)]}` (no `allow_always` for commands); `content[]` carries the output
  and `rawOutput {exit_code, output}`. The `session/prompt` response carries `usage {inputTokens, …}`.
- `session/cancel` is answered by the prompt response `stopReason: "cancelled"`.
- `session/resume {sessionId, cwd, mcpServers}` works across processes with no history replay.

### 4.2 ACP methods used

`effect-acp` is generated from `agentclientprotocol/agent-client-protocol` release
`schema.unstable.json` (`packages/effect-acp/scripts/generate.ts:95-99`). Its v2 method tables are in
`src/_generated/meta.gen.ts`. **Antigravity reports `protocolVersion: 2` but answers with v1 shapes**,
so the client detects the generation from the response shape (`packages/effect-acp/src/client.ts:1110-1122`)
and normalizes v1 session updates. The fixture is `packages/effect-acp/test/fixtures/antigravity-initialize.json`:
`agentCapabilities {loadSession, promptCapabilities{image,audio,embeddedContext}, mcpCapabilities{http,sse},
sessionCapabilities{list,resume}, auth{logout}}` and `authMethods [oauth-personal, oauth-business, gemini-api-key, …]`.

Client to agent (JSON-RPC 2.0, NDJSON):

- `initialize {protocolVersion:2, clientCapabilities:{fs:{readTextFile:<bool>, writeTextFile:false}, terminal:false, …}, clientInfo:{name:"t3-code",title:"T3 Code",version}}` (`AcpSessionRuntime.ts:2328-2335`, Antigravity overrides `AntigravityAcpSupport.ts:113-152`). Write is off because advertising it swaps the agent's diff edits for whole-file writes.
- `authenticate {methodId:"oauth-personal"}`, sent eagerly. v1 names it `authenticate`, v2 names it `auth/login`.
- `session/new {cwd, mcpServers[], additionalDirectories?, _meta?:{antigravity:{systemPrompt:{append}}}}`. The `_meta` is set only when initialize advertises `agentCapabilities._meta.antigravity.systemPrompt.append` (`AntigravityAcpSupport.ts:94-111`). The response carries `sessionId`, `modes`, `models` and `configOptions`.
- `session/resume {sessionId, cwd, mcpServers}` (`resumeMethod: "resume"`; `session/load` would replay history).
- `session/prompt {sessionId, prompt: ContentBlock[]}`. Its response is `{stopReason: end_turn|max_tokens|refusal|cancelled…}`, and that response is the turn terminal.
- `session/cancel {sessionId}` (notification). `cancelBehavior: "wait-for-prompt"` means the client waits for the prompt response instead of interrupting locally.
- `session/set_mode {sessionId, modeId}` and `session/set_model`, or `session/set_config_option {configId, value}` for `model` and the `thought_level` option.

Agent to client:

- `session/update {sessionId, update}` (notification). `update.sessionUpdate` is one of
  `user_message_chunk`, `agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
  `tool_call_update`, `plan`, `available_commands_update`, `current_mode_update`,
  `config_option_update`, `session_info_update` or `usage_update`, plus extensions such as
  `plan_update`, `compaction_update` and `terminal_output_chunk`
  (`packages/provider-acp/src/server/runtimeModel.ts:1498-1531`).
- `session/request_permission {sessionId, toolCall{toolCallId,title,kind,rawInput,…}, options[{optionId,name,kind: allow_once|allow_always|reject_once|reject_always}]}`.
  The response is `{outcome:{outcome:"selected",optionId}}` or `{outcome:{outcome:"cancelled"}}`
  (`adapter.ts:8473-8570`). `acceptForSession` picks `allow_always`, falling back to `allow_once`;
  `accept` picks `allow_once`; decline picks `reject_once` (`adapter.ts:1783-1790`).
- `fs/read_text_file` (only when advertised, restricted to allowed roots;
  `AntigravityClientFiles.ts`) and `elicitation/create`.

### 4.3 Mapping

- ACP tool `kind` to item type (`runtimeModel.ts:821-836`): `execute` becomes `command_execution`;
  `edit`, `delete` and `move` become `file_change`; `search` and `fetch` become `web_search`;
  `read` and anything else become `dynamic_tool`. Antigravity normalizes its tool calls first
  (`normalizeAntigravityToolCall`, `AntigravityProtocol.ts`).
- `agent_message_chunk` streams `assistant_message`, `agent_thought_chunk` streams `reasoning`,
  `plan` becomes `todo_list` plus `plan.updated`, `usage_update` becomes context usage, and the
  `session/prompt` response becomes `turn.terminal`.
- Runtime mode to ACP session mode (`AntigravityAcpSupport.ts:155-186`): full-access is `yolo`,
  auto-accept-edits is `auto_edit`, auto is `auto`, and approval-required is `default`. **The agy
  runtime rejects `yolo` and `auto_edit`, so those stay `default`**, and T3 answers each
  `request_permission` from its own policy (`antigravityPermissionDisposition`, `:224-241`). T3's own
  MCP tools are auto-allowed in auto modes.
- Questions arrive as permission requests and are detected with `extractAntigravityUserInputQuestion`.
  Subagents come from tool calls classified as `subagent` (`AntigravityAdapterV2.ts:121-150`).
- Flavor flags worth copying (`AntigravityAdapterV2.ts:232-330`):
  - `mcpOverHttp: true` and `deferMcpTools: "proxy"`: Antigravity freezes its toolbox per turn, so
    optional T3 tools go through a `tool_call` proxy.
  - `steersWithPrompt`.
  - `enablePostSettleContinuation` and `deferFinalizeForBackgroundWork`: background commands wake
    the agent with no prompt open.
  - `preserveRuntimeOnSettledInterrupt`.
  - `promptInactivityTimeout: 15 minutes`.
  - `compactViaAdvertisedCommand`.
- Model list: the session's `configOptions` entry with id `model` (`type: select`) and the entry
  with category `thought_level` (`AntigravityAcpSupport.ts:258-271`). 1.3 encoded thinking level in
  the model id, as in `gemini-3.8-flash-high`; 1.4+ has a separate option.

---

### 4.4 Skills (`AntigravitySkills.ts`)

ACP reports no skills; T3 reads them from disk for a folder (`snapshotForCwd`), and so do we
(`antigravity/skills.rs`). The first definition of a name wins, in this order; the list is then in
`localeCompare` order.

1. Native roots: `~/.gemini/config/skills`, `<cwd>/.gemini/skills`, `~/.gemini/antigravity-cli/skills`,
   `<cwd>/.agents/skills`, `<cwd>/.agent/skills`. `~/.agents/skills` is not one.
2. `skills.json`: `<cwd>/.agents`, `<cwd>/.agent` (paths relative to `<cwd>`), then `<GEMINI_HOME>/config`,
   `~/.gemini/config`. `inherits` (10 deep) and `entries` with `include_only` / `exclude` of exact names; `~` is not
   expanded.
3. Plugins in `<GEMINI_HOME>/config/plugins`, unless `config.json` disables them: `skills/` plus the manifest's `skills`.
   `displayName` is `plugin:skill`.

`~` is `HOME` from the instance's environment, else the server's. Limits: 1 MB a file, 8 MB and 10,000 entries a scan;
past them, or on an unreadable path, the scan fails and offers nothing new. T3 runs agy in a private `GEMINI_HOME`
into which it links the user's skills; we run agy in its default one, and link nothing into one set in settings.

## 4b. Vibe driver (ACP): Kiln's flavour

Mistral Vibe is not a T3 provider: T3 has no Vibe driver, so this section documents our own
adapter (`crates/kiln-providers/src/vibe/`), a flavour of the shared ACP adapter exactly as
Antigravity is. `"vibe"` is not one of T3's known drivers, but `ProviderDriverKind` is an open
slug (`packages/contracts/src/providerInstance.ts:17`); the provider setting ships off by
default. See §4b.2 for how a real T3 client handles it.

### 4b.1 Verified against `vibe-acp` 3.2.3 (2026-12-14)

Probed live in an isolated `VIBE_HOME`; recorded by
`crates/kiln-providers/examples/acp_record.rs` (transcripts in
`crates/kiln-providers/tests/fixtures/vibe/`, replayed by `tests/vibe_replay.rs`).

- **Spawn:** `vibe-acp` takes no arguments; run it with `cwd` = thread cwd. `VIBE_HOME`
  overrides the config home (a per-session temp home works and keeps the recording out of the
  user's live session list, but is not required for MCP — see below).
- **Handshake:** `initialize` takes the negotiating request (v2 fields next to the v1 ones) and
  answers v1-shaped: `protocolVersion: 1`, `agentInfo {name: "@mistralai/mistral-vibe", version}`,
  `agentCapabilities {loadSession: true, promptCapabilities{image: true, embeddedContext: true},
  mcpCapabilities{http: true, sse: false}, sessionCapabilities{list, delete, fork, resume, close},
  auth{logout}}`. `authMethods` holds exactly one entry, `browser-auth` ("Sign in through
  Mistral AI Studio") — there is no terminal-auth on 3.2.3.
- **Auth:** no `authenticate` is sent. An install signed in through `vibe` (tokens in the OS
  keyring, shared across `VIBE_HOME`s) works as-is; `MISTRAL_API_KEY` also works via
  `VIBE_AUTH_MECHANISM=api_key`. A prompt the account cannot serve fails loudly, e.g.
  `-31202 {message: "Mistral Large 4 requires a plan upgrade…", data: {reason:
  "model_requires_upgrade", model}}` — the registry surfaces that rather than hanging.
- **MCP:** the thread's T3 server goes straight into `session/new.mcpServers` as
  `{type: "http", name: "t3-code", url, headers: [{name: "Authorization", value}]}`: the spike
  watched vibe-acp connect at once (`initialize`, `notifications/initialized`, `tools/list`).
  A `[[mcp_servers]]` entry in a generated `config.toml` under a per-session `VIBE_HOME` works
  too, but is not needed. `supports_mcp_tools` is on.
- **Session modes:** `session/new` answers `modes {currentModeId: "accept-edits",
  availableModes: [{id: "ask"}, {id: "accept-edits"}, {id: "auto-approve"}]}` *and* a
  `configOptions` entry `id: "mode", type: "select"`. Note both quirks: the account's
  `smart-approve` policy is missing from the open-time list (it appears once a first
  `session/set_config_option` answer returns), and the current mode can differ from the
  config's `default_approval_policy`. `session/set_config_option {configId: "mode", value}`
  applies live (the answer updates `configOptions`); `session/set_mode` also exists and
  answers `{}`, but the config-option write is what the generic adapter prefers.
- **Models:** there is no `models.availableModels`; the model list is the `configOptions`
  entry `id: "model"`, `type: "select"` (`currentValue` + `options[].value`, `_meta
  .thinking_levels` on each). `session/set_model` does **not** exist (`-32601`); switching is
  another `session/set_config_option {configId: "model", value}`. Unknown ids are rejected with
  `-32602 "Unknown model: <id>. Available: …"` — the account's real list, which can be larger
  than the advertised options. Kiln resolves only against the advertised list and errors like
  Antigravity does otherwise.
- **Resume:** `loadSession: true` and `session/load` answers (a bogus id gets a clean
  `-32602 "Session not found: <id>"`); `session/resume` exists too, but `session/load` replays
  history, which is what Kiln wants (`ResumeMethod::Load`).
- **System prompt:** `session/new` answers `_meta {workspace_trust}` and nothing else — no
  system-prompt channel — so T3's instructions ride in the first prompt's
  `t3-code-instructions` block, as for the plain ACP base.
- **Permissions:** a non-allowlisted command in `ask` mode arrives as `tool_call` (kind
  `execute`) followed by `session/request_permission {toolCall: {toolCallId}, options:
  [allow_once, allow_always (with `_meta.required_permissions` command patterns),
  allow_always_permanent, reject_once]}`; the answer is
  `{outcome: {outcome: "selected", optionId: "allow_once"}}`. The generic table maps
  accept → `allow_once`, decline → `reject_once`. `echo` alone is allowlisted even in `ask`
  mode. No Antigravity-style `interaction_*` requests were seen. The thread's own T3 MCP
  tools ask too in `ask` mode (the generic table answers them).
- **Late model catalog (found while finishing VIB1):** the `model` option lists only the
  account's *unlocked* models (vibe's `build_model_config` drops `requires` entries) and the
  `thinking` option the active model's levels. On a **cold** `VIBE_HOME` `session/new` answers
  a built-in placeholder (`mistral-large-4-0`, which a free account cannot even use) and the
  catalog arrives ~0.3 s later as one or two `config_option_update`s, which can also switch
  the active model and add `smart-approve` to the modes; with the catalog cached, the setup
  answer is already right. The `set_config_option` error's "Available: …" list includes
  locked models. Hence: the ACP session's models follow every reported options list
  (`config_option_update` and `set_config_option` answers, generic), and the Vibe probe
  waits 1 s before reading them (fixture `probe.ndjson`, recorded cold). A thread opened on
  a cold home in its first ~0.3 s still resolves against the placeholder list.

### 4b.2 Compatibility oracle (2026-12-15, T3 v0.1.14)

A Kiln server with Vibe enabled (isolated `KILN_HOME`, `VIBE_HOME`, port 3792) added as a
remote environment in the web client of an isolated `t3 serve`:

- Settings → Providers lists it generically: "vibe" (the slug, not our `displayName`), a "VI"
  monogram, version and status; its detail says *This instance uses vibe, which is not
  available in this build. Its configuration is preserved.* No console errors.
- The model picker has a "Vibe" tab with the probed model and its thinking option; a thread
  run from T3's web client streamed, called `t3_thread_list` over the injected MCP server,
  asked for approval of the MCP call and of a shell command (approved, the file was made),
  stopped with *Run interrupted*, and after a Kiln restart resumed the same Vibe session
  (`session/load`; one session in `VIBE_HOME`) with its history.
- Our client against a real T3 server: `kiln-client/tests/real_t3.rs --ignored` passes.

---

## 5. How T3 injects its own MCP server

1. **Credential per thread session.** `McpSessionRegistry.issue` (`apps/server/src/mcp/McpSessionRegistry.ts:121-165`):
   - `providerSessionId = uuidv4`.
   - The raw token is 32 random bytes in base64url. Only its sha256 hash is stored.
   - Scope: `{environmentId, thread:{threadId, providerSessionId, providerInstanceId, subagent},
     capabilities: orchestration, worktree, pull-requests, issues, (+preview, device, background-wait)}`.
   - Liveness window: 24 h, refreshed on use (`:74`).
   - It returns `McpProviderSessionConfig {endpoint, authorizationHeader: "Bearer <token>", threadId, providerSessionId, providerInstanceId, capabilities, browserToolsAvailable}`
     (`packages/provider-core/src/server/mcpSession.ts:21-34`).

   `ProviderSessionManager` issues or re-issues it before opening a session and stores it in
   `McpProviderSessions` (`ProviderSessionManager.ts:660-700`). Adapters read it with
   `mcpSessions.read(threadId)`.
2. **Endpoint:** `http://<loopback host>:<server port>/mcp`, the same HTTP server as the app
   (`McpSessionRegistry.ts:112-114`). It speaks MCP streamable HTTP (`apps/server/src/mcp/McpHttpServer.ts`).
   The bearer token resolves to the thread scope, which is how a tool call knows its thread.
   The optional header `t3-tool-exposure: deferred|deferred-proxy` serves clients that can't defer
   tools (`mcpSession.ts:10`).
3. **Per provider:**
   - **Claude:** `--mcp-config '{"mcpServers":{"t3-code":{"type":"http","url":E,"headers":{"Authorization":"Bearer …"},"timeout":3900000}}}'`
     plus `--allowedTools mcp__t3-code__*`, or the read-only allowlist in read-only sandboxes
     (`ClaudeAdapterV2.ts:2880-2946`). The 65-minute timeout covers `request_secret`.
   - **Codex:** per-thread `thread/start.config` overrides (`codexThreadRuntimeParams`, `CodexAdapterV2.ts:1721-1780`):
     - `mcp_servers.t3-code = {url, http_headers:{Authorization}, tool_timeout_sec:3900, disabled_tools:["t3_thread_wait","delegate_task"]}`.
     - `mcp_servers.t3-code-direct = {…same, enabled_tools:[those two], omit_tools_from:["code_mode","deferred"]}`.
     - `shell_environment_policy.set.T3CODE_THREAD_ID = <threadId>`, also set on each user stdio MCP server's env.
   - **Antigravity/ACP:** `session/new.mcpServers`, chosen by agent capability (`AcpSessionRuntime.ts:2378-2391`, `adapter.ts:1192-1250`):
     1. If `mcpCapabilities.acp`, use `{type:"acp", name:"t3-code", serverId:"t3-code"}` (MCP over ACP, `mcpOverAcpBridge.ts`).
     2. Else, if `mcpCapabilities.http` and the flavor opts in (Antigravity does), use
        `{type:"http", name:"t3-code", url:E, headers:[{name:"Authorization",value:"Bearer …"},{name:"t3-tool-exposure",value:"deferred-proxy"}]}`.
     3. Else, use a stdio bridge: `{name:"t3-code", command:<t3 self>, args:[…,"acp-mcp-bridge"], env:[T3_ACP_MCP_ENDPOINT, T3_ACP_MCP_AUTHORIZATION, …]}` (`apps/server/src/mcp/AcpMcpStdioBridge.ts`).

     The process env also gets `T3CODE_THREAD_ID`, `T3_ACP_MCP_ENDPOINT` and `T3_ACP_MCP_AUTHORIZATION`.
4. **Instructions:** each adapter appends T3's orchestration instructions: the Claude system prompt
   append, Codex `additionalContext` (`CodexDeveloperInstructions.ts`), and the Antigravity
   `_meta.systemPrompt.append` (`packages/provider-core/src/server/runtimeInstructions.ts`,
   `orchestrationInstructions.ts`).

---

## 6. Model manifest, model lists and options

- **Manifest:** `apps/server/src/provider/model-manifest.json` is bundled at build time and
  refreshed hourly from
  `https://raw.githubusercontent.com/pingdotgg/t3code/main/apps/server/src/provider/model-manifest.json`
  (`ModelManifest.ts:28-37`). The fetched copy is cached on disk, and a fetched manifest replaces the
  bundled one only if its `updatedAt` is newer (`:255-275`). The live install's copy is
  `~/.t3/userdata/model-manifest.json`.
  - Shape (`ModelManifest.ts:43-80`): `{version:1, updatedAt, compatibility[], currentModels{driver:[slug]}, providers{driver:{defaults:{chat}, profiles{name:{capabilities{optionDescriptors[]}, adapter}}, models[{slug,name,shortName?,aliases?,status:current|legacy,releasedAt?,profile?,adapter?}]}}}`.
  - `compatibility[]`: `{driver, t3CodeRange, versionPattern?, recommendedRange, ranges[{range, status: supported|graceful|unsupported|broken|unknown}]}`. Claude needs `>=2.1.280` for supported status. Codex needs `>=0.156.0` for supported status, and below `0.149` is broken. Antigravity needs `>=1.5.0 <2`.
  - Claude profiles define option descriptors such as `effort` (select: low, medium (default), high,
    xhigh, max, ultracode, ultrathink; `promptInjectedValues:["ultrathink"]`) and `fastMode`
    (boolean). They also carry `adapter.claudeCode {effortMap, fixedContextWindowTokens}`. Claude
    models carry `adapter.claudeCode.minVersion`.
- **Resolution:** `resolveProviderCatalog` (`ModelManifest.ts:128-169`) produces
  `ProviderCatalog {models[ProviderCatalogModel], defaultChatModel}`. A model is badged `new` for
  7 days after `releasedAt`. `catalogServerModel`, `classifyCatalogModels`, `applyCatalogDefault`
  and `applyModelCatalog` (`packages/provider-core/src/server/ModelCatalog.ts:41-126`) merge it into
  `ServerProviderModel {slug, name, shortName?, subProvider?, aliases?, badge?, isCustom, isDefault?,
  isLegacy?, supportsTextGeneration?, capabilities: {optionDescriptors[]}|null}`
  (`packages/contracts/src/server.ts:79-93`).
- **Option descriptors** (`packages/contracts/src/model.ts:7-50`) come in two kinds.
  - `select`: `{id, label, options[{id,label,description?,isDefault?}], currentValue?, promptInjectedValues?, role?: reasoning|mode}`.
  - `boolean`: `{id, label, currentValue?}`.

  The client sends a `ModelSelection {instanceId, model, options?: [{id, value: string|bool}]}`
  (`modelSelection.ts:9-13`; legacy object-map input is accepted too).
- **Per provider:**
  - **Claude:** manifest catalog (`ClaudeModelCatalog.ts`) plus the CLI-reported models from the
    `initialize` control response (§2.4; `ClaudeProvider.ts:538`). `claudeReportedModels`
    (`ClaudeModelCatalog.ts:178-241`) adds reported models not in the catalog (gateways, Bedrock),
    with an `effort` descriptor from `supportedEffortLevels` and a `default` option. Effort caps
    from user `modelSettings` relabel options (`:483-548`). `minVersion` gates models behind a CLI
    upgrade.
  - **Codex:** `model/list` (paginated, `CodexProvider.ts:522-538`) is the source of truth. Each
    model's `supportedReasoningEfforts` becomes a `reasoningEffort` select, and
    `serviceTiers` / `additionalSpeedTiers` become a `serviceTier` select. `availableAccessPrograms.cyber`
    becomes `cyberAccessProgram` (`mapCodexModelCapabilities`, `CodexProvider.ts:260-330`). The
    manifest only adds legacy/default classification by model family and update-required models
    (`codexModelCatalog.ts:1-51`). `gpt-6-astra` defaults to `medium` effort (`CodexProvider.ts:256-258`).
  - **Antigravity:** a probe session reports `configOptions.model` and `thought_level`. The manifest
    supplies names, legacy flags and the default `gemini-3.8-flash-high`. The driver probes with
    `mcpServers: []` (`AntigravityDriver.ts:457`, `:724`). The exact merge code was not read
    (**UNVERIFIED**). On this machine, `agy models` lists for example `gemini-4-hydrogen-{high,xhigh,medium,low}`,
    `gemini-3.8-flash-{high,medium,low}`, `claude-sonnet-4-6` and `gpt-oss-120b-medium`, which differs
    from the manifest. Trust the live list.

---

## 7. Recommended Rust design

### 7.1 Crate layout

```
crates/
  t3-contracts/        serde types mirroring packages/contracts (OrchestrationV2*, ProviderAdapterV2Event, …)
  t3-provider-core/    traits below, PendingRequests, ModelCatalog/manifest, capability constants
  t3-transport/        NDJSON line codec over tokio ChildStdin/ChildStdout; JSON-RPC peer; Transport trait
  t3-provider-claude/  claude CLI stream-json driver
  t3-provider-codex/   codex app-server driver (one shared process per instance)
  t3-provider-acp/     generic ACP client + Antigravity flavor
  t3-provider-replay/  transcript loader, ReplayTransport, Claude frame translator
```

### 7.2 Traits

These mirror `ProviderAdapter.ts` but use Rust idioms. Optional capabilities become default methods
that return `Err(Unsupported)`, and the static capability struct tells the orchestrator what it may
call.

```rust
#[async_trait]
pub trait ProviderDriver: Send + Sync {
    fn kind(&self) -> DriverKind;                       // "claudeAgent" | "codex" | "antigravity"
    async fn create(&self, cfg: InstanceConfig) -> Result<Arc<dyn ProviderInstance>>;
}

#[async_trait]
pub trait ProviderInstance: Send + Sync {
    fn id(&self) -> &ProviderInstanceId;
    async fn snapshot(&self) -> ServerProvider;          // status, version, models, usage
    fn snapshot_changes(&self) -> broadcast::Receiver<ServerProvider>;
    async fn refresh_models(&self) -> Result<()>;
    fn adapter(&self) -> Arc<dyn ProviderAdapter>;
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn capabilities(&self) -> &'static ProviderCapabilities;
    async fn open_session(&self, input: OpenSessionInput) -> Result<Box<dyn ProviderSession>>;
}

#[async_trait]
pub trait ProviderSession: Send + Sync {
    fn info(&self) -> watch::Receiver<ProviderSessionRecord>;      // provider_session.updated source
    fn events(&self) -> broadcast::Receiver<AdapterEvent>;         // or mpsc + fan-out in manager
    async fn ensure_thread(&self, i: EnsureThreadInput) -> Result<ProviderThread>;
    async fn resume_thread(&self, i: ResumeThreadInput) -> Result<ProviderThread>;
    async fn start_turn(&self, i: TurnInput) -> Result<()>;
    async fn steer_turn(&self, i: SteerInput) -> Result<()> { Err(Error::Unsupported) }
    async fn interrupt_turn(&self, i: InterruptInput) -> Result<()>;
    async fn respond(&self, i: RuntimeRequestResponse) -> Result<()>;
    async fn read_thread_snapshot(&self, t: &ProviderThread) -> Result<ThreadSnapshot> { Err(Error::Unsupported) }
    async fn rollback_thread(&self, i: RollbackInput) -> Result<ThreadSnapshot> { Err(Error::Unsupported) }
    async fn fork_thread(&self, i: ForkInput) -> Result<ProviderThread> { Err(Error::Unsupported) }
    async fn apply_model_selection(&self, t: &ProviderThread, s: ModelSelection) -> Result<()> { Ok(()) }
    async fn compact_thread(&self, i: TurnInput) -> Result<()> { Err(Error::Unsupported) }
    async fn close(self: Box<Self>) -> Result<()>;
}
```

Shared building blocks:

- **`Transport`**: `async fn send(&self, Value)` and `fn incoming(&self) -> mpsc::Receiver<Value>`.
  There are two implementations: `ChildTransport` (tokio `Command`, kill-on-drop, a stderr tail for
  errors, a process group so subprocess trees die) and `ReplayTransport`. All three providers are
  NDJSON, so one line codec serves all of them.
- **`JsonRpcPeer`** for Codex and ACP: id allocation, a `HashMap<Id, oneshot::Sender>` for responses,
  routing of server-initiated requests to registered handlers that return a future, and notification
  fan-out. Codex omits the `jsonrpc` member, so make the codec tolerant either way.
- **`ClaudeControl`** for Claude: string `request_id`s, `control_request`/`control_response`/`control_cancel_request`,
  and one inbound `can_use_tool` handler.
- **`PendingRequests`**: `DashMap<RuntimeRequestId, PendingEntry { kind, tx: oneshot::Sender<Answer>, cancel: CancellationToken }>`.
  Native callbacks `await` the receiver while the adapter emits node, runtime_request and turn_item
  (§1.6). `respond()` sends on the channel. Native withdrawal cancels the entry and emits
  `runtime_request.updated(cancelled)`.
- **Item id allocation**: T3 derives app ids deterministically from native ids (`IdAllocator.ts`).
  Port this so replay output is stable.
- **Codex**: one `CodexAppServer` actor per instance owns the process and routes frames by
  `threadId` to per-thread session handles. Elicitations with a native turn ID are routed by that
  ID. That gives `supportsMultipleProviderThreadsPerSession`.
- **Claude**: one actor per thread. It must wait for the `initialize` control response before
  writing the first user line, and must buffer frames until the prompt echo (T3 holds root frames;
  `--replay-user-messages` can make echoes explicit: **UNVERIFIED** value for this).
- **Codex types**: generate them from `codex-rs/app-server-protocol/schema/json` with `typify`, or
  depend on the upstream `codex-app-server-protocol` crate by git rev. Depending on the crate is
  **UNVERIFIED**: it may pull heavy deps or be unpublished. **ACP types**: Zed's
  `agent-client-protocol` Rust crate, or `typify` on `schema.unstable.json`. Either way, accept
  Antigravity's v1-shaped responses (§4.2).

### 7.3 Replay-fixture strategy (reuse T3's recordings)

T3 already records real provider sessions as NDJSON and replays them through the real adapter, then
asserts the orchestrator projection. Reuse both the transcripts and the assertions.

**Format** (`packages/contracts/src/orchestrationV2.ts:4871-4915`):

```
{"type":"transcript_start","provider","protocol","version","scenario","metadata":{…}}
{"type":"expect_outbound","label?","frame":<what the adapter must send>}
{"type":"emit_inbound","label?","frame":<what the provider sends>,"afterMs?":n}
{"type":"runtime_exit","status":"success|error|cancelled","error?":…}
```

Placeholders: `"<workspace>"` is replaced with the temp workspace path
(`packages/provider-testing/src/replayTranscript.ts:52-90`), and `"<any>"` acts as a wildcard in
`expect_outbound` frames. The exact matching rules for `<any>` (subset vs exact match, key order)
are **UNVERIFIED**; see `apps/server/src/orchestration-v2/Adapters/AcpAdapterV2.test.ts` and
`apps/server/src/orchestration-v2/testkit/ProviderReplayHarness.ts`.

**Fixture paths** (397 files): `apps/server/src/orchestration-v2/testkit/fixtures/<scenario>/`. Each
scenario has an `input.ts` (steps such as `{type:"message", text}`), per-provider
`<provider>_transcript.ndjson`, and `<provider>_output.ts` assertions. An example is
`simple/claude_output.ts`: node kinds `[root_turn, assistant_message]`, item types
`[user_message, assistant_message]`, and assistant text containing "fixture simple ok".

- **Claude** (42 transcripts, protocol `claude-agent-sdk.query`, recorded with SDK 0.2.111): scenarios
  include `simple`, `multi_turn`, `multi_turn_restart`, `turn_interrupt`, `turn_interrupt_mid_tool`,
  `message_steering`, `queued_turn`, `subagent*`, `todo_list`, `proposed_plan`, `plan_questions`,
  `tool_call_*`, `thread_rollback*`, `thread_fork_native*`, `web_search`, `usage_limit`, `claude_*`
  (`auto_mode`, `background_*`, `compact_*`, `mcp_tool_presentation`, `result_is_error`, …).
  Recorder: `apps/server/scripts/record-claude-agent-sdk-replay-fixture.ts`.
- **Codex** (28 transcripts, protocol `codex.app-server`, Codex 0.156.1): raw JSON-RPC frames, so they
  replay **verbatim** against a Rust Codex driver. They include `codex_model_reroute`. Recorder:
  `apps/server/scripts/record-codex-app-server-replay-fixture.ts`. Mock peer:
  `packages/effect-codex-app-server/test/fixtures/codex-app-server-mock-peer.ts`.
- **ACP** (`registry_transcript.ndjson` per scenario, protocol `acp.ndjson-jsonrpc`, Grok-shaped):
  they exercise the generic ACP client. Frames use `{"kind":"request"|"response"|"notification","method",…}`,
  so translate them to JSON-RPC envelopes. There are also `acp_elicitation`, `acp_titled_multiselect`
  and `malformed_session_update`, the `grok_*` and `kiro_*` scenarios (useful ACP coverage), and
  `packages/effect-acp/test/fixtures/antigravity-initialize.json`. **There are no
  Antigravity-recorded turn transcripts.** Record them with a managed `agy acp` >= 1.5, or build
  them from `apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts` and
  `apps/server/src/provider/acp/Antigravity*.test.ts` cases.
- Other: `apps/server/scripts/dev-replay/*.ndjson` (UI replay streams) and
  `apps/server/scripts/acp-mock-agent.ts` / `acp-replay-agent.ts` (scriptable ACP agents).

**Claude translation.** Claude fixtures are at the SDK boundary, not raw stdio. Inbound frames
(`stream_event`, `assistant`, `user`, `system/*`, `result`, `rate_limit_event`) are **byte-for-byte
CLI stdout lines** and replay verbatim. Outbound and control frames need a translator in
`t3-provider-replay`:

| Fixture frame | Raw CLI equivalent |
|---|---|
| `expect_outbound query.open {options}` | assert argv flags (§2.2) plus the `initialize` control_request; auto-answer the initialize with a canned success |
| `expect_outbound prompt.offer {message}` | a stdin line equal to `message` (an `SDKUserMessage`) |
| `emit_inbound permission.request {toolName,input,options{suggestions,toolUseID,…}}` | `control_request{subtype:"can_use_tool", tool_name, input, permission_suggestions, tool_use_id,…}` |
| `expect_outbound permission.response {result}` | `control_response{subtype:"success", response: result}` |
| `expect_outbound query.interrupt` | `control_request{subtype:"interrupt"}` |
| `session.fork` / `session.forked`, `subagent.lookup` / `subagent.found`, `command_lifecycle` | SDK helper calls with no CLI-stream equivalent. Skip these scenarios or emulate them in the Rust rollback/fork code |
| `runtime_exit` | process exit / EOF |

**Assertions.** Port each `<provider>_output.ts` into Rust integration tests over the projected
state, or, more cheaply, snapshot the `AdapterEvent` stream with `insta` after normalizing
timestamps and generated ids. Run every scenario against every provider transcript present, as
T3 does (`apps/server/src/orchestration-v2/testkit/<Provider>ReplayFixtures.integration.test.ts`).

**New recordings.** Add a `--record <file>` mode to `ChildTransport` that tees both directions into
the same NDJSON format with protocol `claude-cli.stream-json`, `codex.app-server` or
`acp.ndjson-jsonrpc`. It should replace the cwd with `<workspace>` and redact tokens: the MCP
`Authorization` header lands in argv for Claude and in `thread/start.config` for Codex.

### 7.4 Gotchas to carry over

- Claude `system/init` arrives only after the first user message. Read models and account data from
  the `initialize` response instead.
- Claude only expands a skill (`/name`) at the start of the last text block, and `/goal` must open
  the prompt (`ClaudeAdapterV2.ts:3300-3333`).
- A Codex shared app-server hang affects all threads. T3 retires the process on an initialize
  timeout or a request deadline (`CodexAdapterV2.ts:632-650`, `:2265-2285`).
- Codex rejects a turn whose text contains a lone UTF-16 surrogate and never answers it. Cut text on
  code points (`CodexAdapterV2.ts:575`). Rust `String` can't hold lone surrogates, but check any
  JSON decoding of client input.
- Codex reports "active writer" when the thread is open in another Codex client. Map that to
  `ThreadInUse` (`CodexAdapterV2.ts:462-480`).
- ACP `session/cancel` kills Antigravity's running commands, so only an explicit Stop sends it.
- Never write to `~/.t3/userdata`. A Rust server needs its own state dir, but it may read the live
  install's `model-manifest.json` for comparison.

---

## 8. Provider instance settings (PROV1)

**What T3 does.** Contracts: `packages/contracts/src/providerInstance.ts` (`ProviderInstanceId` /
`ProviderDriverKind` slugs `^[a-zA-Z][a-zA-Z0-9_-]*$` ≤ 64; `ProviderInstanceConfig` =
`{driver, displayName?, accentColor?, environment?, enabled?, usageAccess?, config?}`; environment
rows `{name ^[a-zA-Z_][a-zA-Z0-9_]*$, value, sensitive, valueRedacted?, secret?}`;
`ProviderInstanceMutation` = `create | upsert | remove`), `settings.ts` (`providerInstances` map in
`ServerSettings`, replaced whole by a patch; driver configs `ClaudeSettings` / `CodexSettings` /
`AntigravitySettings`: `binaryPath`, `homePath`, `launchArgs`, `customModels`, …;
`resolveProviderInstanceEnabled`, `DEFAULT_DISABLED_PROVIDER_DRIVERS`), `rpc.ts`
(`server.updateSettings {patch, providerInstanceMutation?}`). Server: `apps/server/src/ws.ts`
(`updateProviderInstance`), `serverSettings.ts` (`applyProviderInstanceMutation`, `create` of an
existing id → `ServerSettingsError{operation: "create-provider-instance", providerInstanceId}`,
`redactServerSettingsForClient`, `persistSettingsSecrets`), `settingsSecrets.ts` (secret names
`provider-env-<b64url id>-<b64url name>`), `auth/RpcAuthorization.ts` (a mutation needs
`providers:manage`), `provider/ClaudeProvider.ts` (`--version` health check, disabled / not found /
signed-out snapshots, `claudeAuthStatus`), `provider-core/src/server/snapshotProbe.ts`
(`buildServerProvider`: disabled → `status: "disabled"`). Web: `components/settings/
ProviderSettingsPanel.tsx`, `ProviderInstanceCard.tsx`, `ProviderModelsSection.tsx`,
`AddProviderInstanceDialog.tsx`, `providerStatus.ts` (`getProviderSummary`),
`client-runtime/src/providerInstanceIds.ts` (`deriveInstanceId`).

**What Kiln does.**

- `kiln-server/src/provider_settings.rs`: T3's checks, the mutation, sensitive values moved to
  `<home>/secrets/provider-env-….bin` (0600) with the row left `{value: "", valueRedacted: true}`
  in `settings.json` and towards clients, a redacted row sent back keeps its value, removed rows'
  secrets deleted. `resolve` lists each driver's default instance (id = driver kind) then that
  driver's extra instances in file order, with `enabled` as T3 resolves it (Antigravity starts
  off, as in T3), the binary, the environment (secrets read back; `homePath` →
  `CLAUDE_CONFIG_DIR` / `CODEX_HOME`), `launchArgs` split like a shell (Claude: appended to each
  session's command line; Codex: before `T3CODE_CODEX_LAUNCH_ARGS`) and `customModels`. Kiln's
  earlier `providers.<driver>.{binaryPath, enabled}` still configures a default instance that has
  no entry.
- `settings_store.rs`: `update_with(patch, mutation)`; `methods.rs`: `server.updateSettings`
  takes `providerInstanceMutation` with T3's scopes (`settings:write` / `providers:manage` /
  `access:write` by key), then reconfigures the registry at once.
- `providers.rs`: `ProviderRegistry` is built from the settings (`ProviderSetup::Detect` real
  drivers, `Drivers` for tests, `Explicit` fixed lists) and `reconfigure`d on every settings
  change and on `server.refreshProviders`. An instance whose binary / env / args are unchanged
  keeps its adapter; otherwise a new adapter is made, which only **new sessions** use: a thread's
  open session keeps the one it was opened with. `thread.create` (and MCP delegation) refuse a
  disabled instance (`Provider instance <id> is disabled.`). `ServerProvider` per instance:
  disabled → `enabled: false, installed: false, status: "disabled"`, message
  `<Name> is disabled in Kiln settings.`; binary missing → `installed: false, status: "error"`,
  `<Name> CLI (`<bin>`) was not found on PATH.`; `--version` (20 s) gives `version`, a failing
  CLI `status: "error"`; Claude's `initialize` `account` gives `auth` (T3's rules and labels,
  `kiln-providers/src/claude/auth.rs`), signed out → `status: "error"` with T3's message;
  `displayName`, `accentColor`, custom models (`isCustom: true`) after the reported ones.
- App: Settings → Providers (`model/providers.rs`, `ui/settings_providers.rs`), first in the
  Agents group as in T3: list + editor, T3's wording; edits are `upsert`s of the whole instance,
  Add provider a `create` with T3's derived id, delete a `remove`; it configures this computer's
  server.
- Import (`import/settings.rs`): T3's instances are copied, without sensitive rows or secret
  config fields (listed as skipped).

**Deferred:** secret references to secret providers (1Password, …: kept, not resolved); Codex
`shadowHomePath` and managed setup, Claude `autoCompactWindow` / `idleCompaction` per instance,
Antigravity `authMethod` / `apiKey` / GCP fields (kept in `config`, not applied); `usageAccess`;
accent colour picker; hidden models / model order / favourites (`providerModelPreferences`);
provider reinstall and explicit target versions on Kiln servers; in-app sign-in
(`ProviderAuthenticationSection`, `setup.canAuthenticate`); Codex and Antigravity auth probes;
project-level overrides (`projectSettingsOverrides.providerInstances`); managed policies;
drivers Kiln has no adapter for (Cursor, Grok, OpenCode, ACP registry, …: their instances are
kept and shown as "not available in this build"); configuring a *remote* environment's providers
from the app (T3 clients can configure Kiln, and the protocol lets Kiln's client configure a T3
server, but the page edits this computer's server only).

## 9. Provider updates

Settings → Providers uses `server.updateProvider` on the selected environment.
The request selects a `provider` driver and optionally an `instanceId` (which
defaults to that driver's default instance). The server requires
`providers:manage` and resolves the CLI from its own provider configuration.
Kiln supports updating to the latest eligible release.

On Unix, Kiln follows T3's `maintenanceResolver.ts`, including which method
wins when several seem to apply: mise (`mise upgrade`), a native standalone
Codex or Claude Code install (the CLI's own `update`), a global npm install,
then a Homebrew formula or cask (`brew upgrade`). Installs owned by Nix,
MacPorts, Vite+, Bun, pnpm, Yarn or Volta, and anything unproven, are updated
by hand. Releases are looked up where each installer would find them; only an
npm update is refused when that lookup fails.

For global npm installs of Claude Code of Claude Code
(`@anthropic-ai/claude-code`) and Codex (`@openai/codex`), the configured
executable must resolve to the package manifest's CLI under
`<prefix>/lib/node_modules`, and the corresponding global shim in
`<prefix>/bin` must resolve to the same executable. Kiln verifies npm's own
launcher and resolves Node before advertising the update. It uses npm from the
installation prefix when available, or a verified npm and Node on the server's
PATH, and passes the verified provider prefix explicitly. The updater runs with
the server's environment. Kiln checks releases with `npm outdated -g` against
the same prefix.

Linked T3 environments advertise their own supported methods. The release is
reported through T3's `versionAdvisory`. The
optional Kiln `installationId` on a provider snapshot is an opaque,
environment-local identifier shared by instances using the same verified
installation. Compare it within the owning environment when grouping requests.

Queued, running, and terminal results are reported as T3 `updateState` values
on provider snapshots for the installation's enabled instances. The server
keeps accepted work running through WebSocket disconnects, refreshes the
installed version and provider catalog, and includes the result on reconnect
for the lifetime of that server process.
