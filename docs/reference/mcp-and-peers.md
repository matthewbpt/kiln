# T3 Code reference: the `/mcp` server, the orchestration tools, and peer links

Research notes for Kiln. They describe how upstream T3 Code (TypeScript, Effect 4) serves
its MCP endpoint, which tools it advertises, how delegation wakes a parent thread, and how two
environments link to each other. The goal is wire compatibility with T3 environments and the T3
apps.

- Source: read-only clone at `~/projects/reference/t3code`. Every `path:line` below
  is relative to that clone's root.
- Effect's own MCP server is vendored at `.repos/effect/packages/effect/src/ai/`. T3 uses it
  unmodified, so its behaviour is part of the wire contract.
- **UNVERIFIED** marks anything inferred and not confirmed in code or tests.

---

## 1. The `/mcp` HTTP endpoint

### 1.1 Transport

- **Path:** `/mcp` (`apps/server/src/httpCors.ts:16`). The endpoint is mounted with
  `McpServer.layerHttp({ name: "T3 Code", path: MCP_HTTP_PATH, protocols: mcpProtocols, allowSessionTermination: true, registrations })`
  (`apps/server/src/mcp/McpHttpServer.ts:1596-1605`).
- **Topology:** single-endpoint **Streamable HTTP**. There is no legacy two-endpoint HTTP+SSE,
  no GET SSE stream, and no event resumption (`.repos/effect/.../McpServer.ts:2805-2809`).
  - `POST /mcp` carries JSON-RPC.
  - `DELETE /mcp` with `Mcp-Session-Id` ends the session (`204`). Later requests with that id get
    `404`.
  - `GET`, `PUT`, `PATCH` and `OPTIONS` return `405` with `Allow: POST, DELETE`
    (`McpServer.ts:3014-3027`).
- **POST checks** (`McpServer.ts:3029-3040`):
  - `Content-Type` must be `application/json`, otherwise `415`.
  - `Accept` must include both `application/json` and `text/event-stream`, otherwise `406`.
- **Response framing:** a single result is plain `application/json`. A streamed body, or a body
  holding several messages (notifications followed by the result), becomes `text/event-stream`
  with one `data: <json>\n\n` per message (`McpServer.ts:3029-3080`, `toServerSentEvents` at
  `3158-3186`).
  - T3 rewrites an empty `200` to `202` (`McpHttpServer.ts:187-197`).
  - Clients must accept both framings. T3's own peer client does this by concatenating the
    `data:` lines (`apps/server/src/peer/PeerMcpClient.ts:100-108`).
- **Protocol versions:** `[McpProtocol.v2025_06_18, McpProtocol.v2026_07_28]`
  (`McpHttpServer.ts:200`). The first entry is the fallback for unknown versions.
  - `2025-06-18` is **stateful**: `initialize` returns an `Mcp-Session-Id`. Later requests send
    `mcp-session-id` and `mcp-protocol-version`.
  - `2026-07-28` is **stateless**: no session, and requests carry an `mcp-method` header. T3 has
    a workaround that answers `202` to notifications this revision does not define, such as the
    Go SDK's `notifications/roots/list_changed` (`McpHttpServer.ts:202-229`).
  - Peers talk to each other with `2025-06-18` only (`PeerMcpClient.ts:24-25`).
  - **For Kiln: implement `2025-06-18` stateful Streamable HTTP. That is enough for peers, and
    Claude and Codex accept it.**
- **Browser `Origin`:** any request that carries an `Origin` header is refused with `403` before
  credentials are checked (`McpHttpServer.ts:421-422`).
- **Result encoding** (Effect `registerToolkit`, `McpServer.ts:3239-3240, 3406-3417`):
  - Success: `{ isError: false, structuredContent: <encoded result>, content: [{ type: "text", text: JSON.stringify(<encoded result>) }] }`.
  - Declared failure (every T3 tool uses `failureMode: "return"`): `isError: true`, with the
    failure as JSON text. For example
    `{"_tag":"OrchestratorMcpFailure","code":"invalid_request","message":"…"}`. Tests parse it
    back with `JSON.parse` (`apps/server/src/peer/PeerForwarding.test.ts:407`), and the peer
    client decodes `{code,message}` from it (`PeerMcpClient.ts:281-293`).
  - The `_tag` key is **verified** against `t3 serve` 0.1.13: the text is exactly
    `{"_tag":"OrchestratorMcpFailure","code":…,"message":…}` (that key order), the result has no
    `structuredContent`, and a success is `{content, structuredContent, isError:false}` in that
    order.
  - A malformed call (unknown or invalid argument, missing `name`) is not a tool result but a
    JSON-RPC error `-32602`: `Invalid parameters for tool '<t>': <reason>`, `Invalid method parameters`
    or `Tool '<t>' not found`. Extra top-level arguments are rejected:
    `Unknown argument "x". Accepted arguments: a, b.`. A tool hidden from the caller (§1.5) is
    "not found" when called, not forbidden.
  - Other probed replies: `ping`/`logging/setLevel` → `{}`; `resources/list` → `{resources:[]}`;
    `prompts/list` → `{prompts:[]}`; unknown method → `-32601 Method not found: <m>`; no
    `jsonrpc:"2.0"` → `-32600 Invalid Request` (200); unparsable body → `-32700` (200, `id:null`);
    batch → `400`; a request outside a session → `400` `-32600` "MCP-Session-Id header is
    required…"; unknown session → `404`; `initialize` with a session id → `400`; wrong
    `mcp-protocol-version` → `400` `-32022`; an `initialize` for any other protocol version is
    answered with `2025-06-18`; `DELETE` without a session id → `400`.
  - Check order: `Origin` (403) → credential (401) → `T3-Mode-Limit` (400) → method (405) →
    `Content-Type` (415) → `Accept` (406) → body.
  - Image tools (screenshots, `html_preview`) are registered by hand so they can return image
    content (`McpHttpServer.ts:912-1000`).
- **`tool_search` / `tool_call`:** a provider session that sends `t3-tool-exposure: deferred` or
  `deferred-proxy` (`packages/provider-core/src/server/mcpSession.ts:4-19`) sees only a core
  subset of tools plus `tool_search` (and `tool_call` in proxy mode)
  (`McpHttpServer.ts:1670-1815`). Other clients see everything except those two.

### 1.2 Auth: who can call `/mcp`

The auth middleware (`McpHttpServer.ts:303-446`) resolves the bearer token in this order
(`363-372`):

1. **Per-thread provider tokens (injected agents).** `McpSessionRegistry.issue`
   (`apps/server/src/mcp/McpSessionRegistry.ts:122-166`) issues a token for each provider session:
   - The token is 32 random bytes in base64url. Only its sha256 is kept, in memory.
   - The scope is `{ environmentId, thread: { threadId, providerSessionId, providerInstanceId, subagent }, client: undefined, capabilities }`.
   - Capabilities default to `orchestration, worktree, pull-requests, issues`, plus `preview` when
     browser tools are allowed (`139-145`).
   - The token stops working after 24 h idle (`74`). Each request refreshes `lastAlive`, and
     `touch(threadId)` revives it (`188-201`). It is revoked per provider session, per thread, or
     all at once.
   - The token reaches the agent CLI as an HTTP MCP server with
     `Authorization: Bearer <token>`. The endpoint is `http://127.0.0.1:<port>/mcp` (`113-115`).
     - Claude config: `{ type: "http", url, headers: { Authorization } }` under server name
       `"t3-code"` (`apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts:2905, 2930-2938`).
       That name is why tools appear as `mcp__t3-code__*`.
     - Codex config: `{ url, http_headers: { Authorization } }` (`CodexAdapterV2.ts:1733-1739`).
     - ACP providers get a stdio bridge with `T3_ACP_MCP_AUTHORIZATION`
       (`packages/provider-acp/src/server/adapter.ts:1214-1248`,
       `apps/server/src/mcp/AcpMcpStdioBridge.ts`).
   - Registry tokens contain no `.`. Session tokens are `<payload>.<sig>` (`McpHttpServer.ts:231-232`).
2. **OAuth clients (outside agents and peer links).** `McpClientAuthenticator`, built by
   `layerMcpClientAuthenticator` (`apps/server/src/auth/McpOAuth.ts:616-667`), verifies a
   session token minted by the OAuth flow:
   - The session must have subject `MCP_CLIENT_SUBJECT` and method `bearer-access-token`
     (`apps/server/src/auth/EnvironmentAuth.ts:1662-1690`).
   - Access is the session's runtime-mode ceiling when it holds the `orchestration:operate`
     scope. Otherwise it is `read-only`.
   - The resulting scope is `{ thread: undefined, client: { sessionId, label, access, linked: peerLink, linkExpiresAt, hostedAppUrl? }, capabilities: orchestration, worktree, pull-requests }`.
   - Session TTL is 30 days (`EnvironmentAuth.ts:88`).
3. **No usable token:** `401` with body
   `{"error":"invalid_mcp_credential","message":"A valid T3 Code MCP credential is required."}`
   (`McpHttpServer.ts:132-162`).
   - The `WWW-Authenticate: Bearer resource_metadata="<origin>/.well-known/oauth-protected-resource/mcp"`
     hint is offered only when the presented token does not look like a provider token. Launched
     agents should never start an OAuth browser flow.
   - `error="invalid_token"` is added when a token was presented.

**OAuth endpoints** (`packages/contracts/src/environmentHttp.ts:681-736`,
`apps/server/src/auth/McpOAuth.ts`):

| Route                                                | Purpose |
| ---------------------------------------------------- | ------- |
| `GET /.well-known/oauth-protected-resource[/mcp]`    | `{ resource: "<origin>/mcp", authorization_servers: [origin], scopes_supported, bearer_methods_supported: ["header"], resource_name: "T3 Code" }` (`McpOAuth.ts:83-91`) |
| `GET /.well-known/oauth-authorization-server`        | RFC 8414 metadata. Only `response_type: "code"`, `grant_type: "authorization_code"` and `S256` PKCE are supported, with `token_endpoint_auth_methods_supported: ["none"]` (`McpOAuth.ts:93-107`). |
| `POST /oauth/mcp/register`                           | Dynamic client registration. The `client_id` is **stateless**: a signed `base64url({v:1,n:name,r:redirectUris,p?:1}).<sig>` (`McpOAuth.ts:280-306`). `p:1` marks a peer link, set when `software_id == "t3code-peer-link"` (`packages/contracts/src/auth.ts:570-575`). |
| `GET /oauth/mcp/authorize`                           | The approval page. |
| `POST /oauth/mcp/approval`, `POST /oauth/mcp/decision` | The page, or the hosted app with a T3 Connect bearer, gets the details, then approves with either `{_tag:"pairing-code", access, code}` or a cookie-session plus CSRF decision (`McpOAuth.ts:471-519`). The reply is `{ redirectTo }`. |
| `POST /oauth/mcp/token`                              | `authorization_code` with PKCE. Checks: the code is single-use, `client_id`, `redirect_uri` and `resource` all match, and the verifier passes S256. Returns `{access_token, token_type:"Bearer", expires_in, scope}` (`McpOAuth.ts:531-596`). Redirects must be https or loopback http. Loopback ports are ignored (RFC 8252) (`McpOAuth.ts:110-133`). |
| `POST /oauth/mcp/revoke`                             | Revokes a token. Used by unlink. |

Access levels (`packages/contracts/src/auth.ts:270-276`) are
`read-only | approval-required | auto-accept-edits | auto | full-access`. A pairing code carries
the access it was minted for, and the code's subject prefix differs for peer-link codes versus
app approval codes (`EnvironmentAuth.ts:1737-1760`). An app approval code is refused for linking
(`McpOAuth.ts:477-482`).

### 1.3 Per-request headers

| Header                                                    | Direction      | Meaning |
| --------------------------------------------------------- | -------------- | ------- |
| `Authorization: Bearer …`                                 | request        | One of the credentials above. |
| `T3-Mode-Limit: <runtimeMode>/<interactionMode>`, e.g. `auto/default` | request (OAuth clients only) | Narrows this request below the client's approved access. It can only narrow (`McpInvocationContext.ts:62-120`). A malformed value gets `400 {"error":"invalid_mode_limit"}` (`McpHttpServer.ts:234-261`). Peers send it on every call with the calling agent's own modes (`PeerMcpClient.ts:197-199`). The header is ignored for provider tokens. |
| `T3-Sender-Thread: <envId>/<threadId>/<title>`            | request (linked clients only) | Each part URI-encoded. The title is capped at 200 code points (`PeerMcpClient.ts:200-213`). It names the remote thread a message comes from, so that thread is credited in the target's UI (`McpHttpServer.ts:263-289`). |
| `T3-Link-Expires-At: <ISO>`                               | response       | Sent to peer-link sessions: when the link's session now expires. Every use renews it (`McpHttpServer.ts:426-439`, `McpInvocationContext.ts:70-74`). |
| `t3-tool-exposure: deferred\|deferred-proxy`              | request        | Deferred tool listing (§1.1). |
| `mcp-session-id`, `mcp-protocol-version`                  | both           | Standard Streamable HTTP. |

Other checks run per request:

- An administrator's runtime-mode ceiling (managed policy) is folded in as an extra narrowing
  (`McpInvocationContext.ts:126-147`).
- When `linkedEnvironmentsEnabled` is false in settings, linked clients get
  `403 {"error":"linked_environments_off"}` (`McpHttpServer.ts:291-298, 394`).
- An outside client's streamed response is cut off when its session is revoked
  (`McpHttpServer.ts:323-345`).

### 1.4 Elicitation

T3 asks the human through MCP elicitation in one place only: push-hook approval in
`pull_request_create` (`apps/server/src/mcp/toolkits/pullRequests/handlers.ts:1175-1200`). The
helper is `McpClientInput.askApproval` (`apps/server/src/mcp/McpClientInput.ts:99-170`):

- The client must advertise `capabilities.elicitation`, and form mode must be allowed.
- The request is `{ mode: "form", message, requestedSchema: { type: "object", properties: {} } }`.
- **Stateful session (2025-06-18):** the server sends `elicitation/create` over the session and
  waits (`131-149`).
- **Stateless (2026-07-28):** the tool call itself answers with `InputRequired { inputRequests: { <key>: { method: "elicitation/create", params } }, requestState }`.
  The client then calls the tool again with `inputResponses` (`151-169`). This is the
  multi-round-trip pattern.
- For thread callers, the answer counts only if the person approved in T3's own UI, because the
  provider adapter shows the request (`McpProviderSessions.recordApprovalRequest`,
  `McpClientInput.ts:56-73`).

Approvals and questions for *delegated children* do **not** use elicitation. They live in the
child thread: `hasPendingQuestion` and `pendingApproval` on the task result, answered with
`t3_pending_request`.

**Kiln: elicitation can wait.** Return `"unavailable"` and do the push without asking, or
refuse it.

### 1.5 Discovery filtering (`EnabledWhen`)

Tool visibility in `tools/list` depends on the caller (`McpInvocationContext.ts:198-261`).
`McpToolAccess` still refuses calls that should not be made, whatever the listing showed.

| Rule                         | Tools are shown when… |
| ---------------------------- | --------------------- |
| `hiddenFromOutsideClients`   | the caller is a thread (provider token). OAuth clients never see these. |
| `hiddenWithoutBackgroundWait` | the caller is a thread whose provider has the `background-wait` capability. |
| `hiddenWhileLinksOff`        | linked environments are enabled. |
| `hiddenFromSubagents`        | the caller is not a delegated child. |
| `hiddenWithoutForge`         | the thread's project has a forge. |
| `hiddenFromThreads`          | the caller is an outside client (MCP events). |

---

## 2. Tool catalogue

### 2.1 Access levels (`apps/server/src/mcp/McpToolAccess.ts`)

Every handler is wrapped in a declaration. The declaration decides the local check and what is
checked **before forwarding** to a linked environment.

| Wrapper                   | Line | Local rule | Remote pre-check |
| ------------------------- | ---- | ---------- | ---------------- |
| `reads`                   | 150  | none | none |
| `readsAsCaller`           | 156  | caller must be a thread (`thread_credential_required` otherwise) | not forwardable |
| `actsAsCaller`            | 159  | thread caller, not a read-only client, and the caller's live run is present (`assertLiveCaller`) | not forwardable |
| `writes`                  | 174  | not read-only, live caller, **not linked** (fenced link work refused) unless `linkedCallers:"allowed"` | `orchestratingCaller` |
| `writesOwnerWork`         | 198  | as `writes`, plus broadest access | same |
| `writesWithCapability`    | 213  | write caller, not linked | `writingCaller` |
| `writesThreads(ids, h)`   | 223  | write caller. Each target thread must be within the caller's mode limits (`assertTargetWithinLimits`) and on the same link (`assertSameLink`). `DispatchModeLimit` rechecks under lock and maps a refusal to `runtime_mode_escalation_denied` or `interaction_mode_escalation_denied`. | `writingCaller` |
| `startsThreads(modes, h, linked)` | 278 | write caller. Resolves the requested modes against the caller's (they cannot escalate) and stamps `linkOrigin` for linked callers, or refuses | `writingCaller` + mode resolve |
| `either(pred, a, b)`      | 309  | picks a declaration per call (create vs update) | the picked one's |
| `afterForwarding(d, f)`   | 335  | `d`, then `f` runs locally on the remote result | `d`'s |
| `writesEnvironment`       | 350  | not linked, plus **full-access/default** caller (a live full-access thread or a full-access client) | full access |

Read-only OAuth clients are refused on every write path with `capability_denied` (`122-134`).

**Routing (`routed`, `447-493`).** Any tool whose parameters include
`environmentId: OrchestratorMcpEnvironmentTarget` is forwardable. If `environmentId` names
another environment:

1. Refuse when links are off.
2. Run the remote pre-check.
3. Call `PeerForwarding.call(scope, tool, target, params)`.

The local handler never sees `environmentId`. Two startup checks die early: a tool with no remote
check that is visible to outside clients, and a caller-bound tool that takes `environmentId`.

Failure codes (`packages/contracts/src/orchestratorMcp.ts:989-1012`): `capability_denied`,
`parent_not_active`, `provider_unavailable`, `model_unavailable`,
`runtime_mode_escalation_denied`, `interaction_mode_escalation_denied`, `task_not_found`,
`task_not_cancellable`, `thread_not_found`, `run_not_found`, `thread_not_sendable`,
`thread_not_interruptible`, `invalid_request`, `orchestration_error`,
`thread_credential_required`, `target_required`.

Shared field types:

- `clientRequestId`: string, max 256. It is an idempotency key; T3 scopes it to the caller's
  `requestNamespace` (`orchestratorMcp.ts:50-58`).
- Prompts: max 120 000 chars. Titles: max 512.
- Threads are named in replies by `link`, a Markdown link to `t3-thread://v2/<envId>/<threadId>`
  (`packages/shared/src/threadLinks.ts:12-13, 257-279`). Outside clients get the hosted
  `app.t3.codes` link instead (`McpInvocationContext.ts:181-191`).

### 2.2 Orchestrator toolkit (priority)

Definitions are in `apps/server/src/mcp/toolkits/orchestrator/tools.ts`, handlers in
`apps/server/src/mcp/toolkits/orchestrator/handlers.ts`, and schemas in
`packages/contracts/src/orchestratorMcp.ts` (abbreviated `OMcp` below).

#### `orchestrator_capabilities` — `reads`, forwardable (`tools.ts:75`)

Description: "List providers, models, options, and runtime modes for `delegate_task`. Short list. `search` finds others. Any catalog model works."

- **Input** (`OMcp:644-651`): `{ environmentId?, search?: string ≤200 }`.
- **Output** (`OMcp:705-723`):
  `{ parentThreadId|null, inheritedProviderInstanceId|null, inheritedModel|null, inheritedOptions?, runtimeMode, interactionMode, providers: [{ providerInstanceId, driverKind, displayName|null, models: [{ id, label?, options?: [{id, values, default?}], favorite?: true }], omittedModels?, runtimeModes?, canRunChildTask, canRunCrossProviderChildTask, constraints: string[] }], features: { appOwnedSubagents, asyncPolling, cancellation, batchThreadCreation, threadManagement, incrementalThreadRead, scheduledTasks, maxBatchThreads } }`.
- Service: `OrchestratorMcpService.capabilities` (`apps/server/src/mcp/OrchestratorMcpService.ts:2855`).
- Model listing (`listCapabilityModels`, ours in `kiln-server/src/capability_models.rs`): `search` is split on
  whitespace. A word naming the provider (its instance id, driver or display name, whole or a part split on
  non-alphanumerics, e.g. `codex`, `claude`) selects it; every other word must appear in a model's slug or name, and
  at most 8 matches are listed. A provider the words don't name is still returned, with no models. Without model
  words, `codex`/`claudeAgent`/`muse`/`grok` list every model; others the first 8 plus pinned ones (custom,
  inherited, favourite). Hidden models are skipped unless custom, preference order applies before
  search and limits, and legacy models appear when pinned or when a model search matches them.
  Options report descriptor IDs, allowed values and available defaults. `label` is omitted when it equals the slug ignoring case; `omittedModels` counts the rest.

#### `delegate_task` — `actsAsCaller`, thread-only, not forwardable (`tools.ts:89`)

Description: "Start one child agent with only `task`. No parent history. Separate checkout or PR per child: `isolation:'worktree'`. Keep `taskId` for `task_status` and `task_cancel`. No secrets in `task`."

**Input** (`OMcp:171-202`):

- `task`: required, max 120k.
- `target?`: `{ providerInstanceId?, driverKind?, model?, options?: [{id,value}] | {id: value}, environmentId?, projectId? }`. The object may also arrive as JSON text.
- `title?`
- `role?`: `implementation|research|review|design|test|general`.
- `isolation?`: `shared` (default) or `worktree`.
- `mode?`: `async` (default) or `wait`.
- `timeoutMs?`: wait mode only, capped at 45 s.
- `clientRequestId?`
- `runtimeMode?`: `inherit` or a RuntimeMode.
- `interactionMode?`: `inherit`, `default` or `plan`.

**Output** (`OrchestratorMcpDelegateTaskResult`, `OMcp:217-257`):

```
{ taskId, childThreadId|null, remoteChild?: {environmentId, threadId, label}, link?,
  childRunId|null, childNodeId,
  status: queued|starting|running|waiting|completed|failed|cancelled|interrupted,
  workState: working|waiting_for_children|result_available, hasPendingChildRuns,
  latestTerminalRunId|null, latestTerminalStatus|null, latestTerminalSummary|null,
  latestTerminalResultContextTransferId|null, providerInstanceId, model|null, executedModel?,
  options?, summary|null, resultContextTransferId|null, hasPendingQuestion,
  pendingApproval: {requestId, kind, runId}|null, waitTimedOut, next? }
```

`next` is set on running tasks to
`"Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left."`
(`OMcp:205-207`).

**What it does** (`OrchestratorMcpService.ts:2961-3150`):

1. **Remote target.** If `target.environmentId` names another environment, call
   `RemoteDelegation.delegate` (see §3.5).
2. **Requires an active parent run.** It must be owned by the calling provider session, with a
   `rootNodeId` (`2990-3002`). Otherwise the call fails with `parent_not_active`.
3. **Resolves the target.** Provider and model inherit from the parent. Runtime and interaction
   modes may narrow but never escalate (`delegatedTaskModes.ts`).
4. **Isolation `worktree`.**
   - It resolves the parent checkout's `HEAD` commit (`3035-3082`).
   - The base is the parent's branch name if that branch still points at the commit, otherwise
     the commit SHA.
   - It sets `workspaceStrategy {type:"worktree", baseRef, startFromOrigin:false}`.
   - A non-git project gets `baseRef:"HEAD"` instead.
   - Uncommitted edits are not copied.
5. **Dispatches one command** (`3087-3107`):
   `delegated_task.request { parentThreadId, parentRunId, parentNodeId, task, title, modelSelection, runtimeMode, interactionMode, workspaceStrategy?, completionWake }`.
   - `completionWake` is `"always"` for `async` and `"settled_only"` for `wait`.
   - The command emits `subagent.updated` (origin `app_owned`) and a `run.created` on the new
     child thread.
   - Then `threadLaunch.prepareRun` prepares the worktree and starts the child.
6. **`mode: "wait"` blocks in `awaitTask`** (`OrchestratorMcpService.ts:2151-2207`). The default
   wait is 30 s and the cap is 45 s (`150-151`).
   - If the wait ends without a terminal result (timeout, or the tools/call was cancelled), it
     dispatches `delegated_task.wake-policy { completionWake: "always" }`. A later result then
     still wakes the parent.
   - A question or approval in the child ends the wait.

#### `task_status` — `actsAsCaller`, thread-only (`tools.ts:103`)

Description: "Read one delegated task you started. Do not call it on a running task before its completion wakes you. `workState`: working, waiting_for_children, result_available. A finished turn with live child work is not done. `summary`: final result. Reading it marks it delivered."

- **Input:** `{ taskId }`.
- **Output:** the same shape as `delegate_task`.
- Reading a terminal result dispatches `delegated_task.completion-delivery.acknowledge`
  (`OrchestratorMcpService.ts:2116-2140, 2238-2250`). An acknowledged result is not delivered
  again as a wake.
- Service: `taskStatus` (`3152`).

#### `task_cancel` — `actsAsCaller`, thread-only (`tools.ts:118`)

Description: "Stop one delegated task by `taskId`. Stops its running and queued turns, its delegates, and its PR watches, including later runs in its child thread. A finished task keeps its result."

- **Input:** `{ taskId, reason? ≤2000, clientRequestId? }`.
- **Output:** `{ taskId, status: cancel_requested|completed|failed|cancelled|interrupted }`.
- Service: `cancelTask` (`3156`). It dispatches `subagent.stop` / `thread.stop` (`3230, 3319`).
  A remote task goes through `RemoteDelegation.cancel` (`apps/server/src/peer/RemoteDelegation.ts:981`).

#### `create_threads` — `actsAsCaller`, thread-only (`tools.ts:224`)

Description: "Create new top-level threads in this checkout. Not delegation. One thread or its own worktree: `t3_thread_launch`. Project, branch, and worktree inherit."

- **Input:** `{ threads: [{ prompt?, title?, target?, runtimeMode?, interactionMode? }] (1..20), clientRequestId? }`.
- **Output:** `{ threads: [{ threadId, link?, runId|null, status: idle|preparing|<task status>|rolled_back, title, createdBy, creationSource, providerInstanceId, model }] }`.
- Service: `createThreads` (`3376`). It dispatches `thread.create`, then
  `message.dispatch {dispatchMode:{type:"start_immediately"}}`, then `thread.created.record`
  (`3460-3547`).

#### `t3_thread_list` — `reads`, forwardable (`tools.ts:238`)

- **Input** (`OMcp:360-373`): `{ environmentId?, projectId?, allProjects?, statuses?[≤10], titleContains?, settled?, snoozed?, includeSubagents?, cursor?, limit? ≤100 (clamped) }`.
- **Output:** `{ projectId|null, currentThreadId|null, threads: ThreadListItem[], nextCursor|null, total }`.
- A `ThreadListItem` (`398-433`) includes `parentThreadId`,
  `relationshipToParent: fork|subagent|null`, `delegatedFrom?`, `pendingBackgroundTasks?`,
  `blockedOnThreadWait?`, `pullRequests?`, and the settled, snoozed and pinned flags.

#### `t3_thread_read` — `reads`, forwardable, `Strict` (`tools.ts:252`)

- **Input** (`OMcp:446-459`): `{ environmentId?, threadId, itemId?, textOffset?, view?: messages|activity, afterPosition? ≥-1, beforePosition?, limit ≤100, runLimit ≤50, maxCharsPerItem ≤20000 }`.
- **Output:** `{ thread: ThreadDetail, recentRuns: Run[], items: TimelineItem[], nextPosition|null, hasMore, earlierPosition? }`.
- Pages are newest first. Reading a child's final result marks it delivered.
- Older peers reject `beforePosition`. The forwarder retries without it
  (`apps/server/src/peer/PeerForwarding.ts:78-92`).
- Results are capped at about 30 KB (`OrchestratorMcpService.ts:170`).

#### `t3_thread_send` — `afterForwarding(writesThreads)`, forwardable (`tools.ts:284`)

Description: "Send a message to any thread. The target cannot run with broader modes than yours. `mode:'auto'` starts an idle thread, steers a running turn, or queues. `queue`: new turn. `steer`: mid-turn update. `restart`: interrupt and restart. A send to a finished child thread starts a fresh task and returns its `taskId`."

- **Input** (`OMcp:553-571`): `{ environmentId?, threadId, message, mode?: auto|queue|steer|restart, freshContext?, outputSchema?: JSONSchema, clientRequestId? }`.
- **Output:** `{ threadId, link?, messageId, runId, taskId?, status, delivery: started|queued|steered|restarted }`.
- Service: `sendToThread` (`3807`).
- When the send went to a peer, `RemoteDelegation.followUp` runs afterwards on this side
  (`handlers.ts:177-194`). If that send started a run on a thread this side delegated, it is
  recorded as a new remote task.

#### `t3_thread_wait` — `reads`, forwardable (`tools.ts:297`)

Description: "Wait for a thread's run to finish. No `runId`: latest. Idle: at once. On timeout, with `next` end your turn; without, call again."

- **Input** (`OMcp:585-602`): `{ environmentId?, threadId, runId?, timeoutMs?, untilDelegatedWorkSettled?, untilOutput? }`.
- **Output:** `{ threadId, runId|null, status, timedOut, next?, resultRun?: {runId,status}, output?: JSON }`.
- The default wait is 30 s and the cap 45 s, applied both locally (`OrchestratorMcpService.ts:3862-3872`)
  and when forwarded (`PeerForwarding.ts:33-35, 232-247`). A wait longer than about 45 s would be
  cut off by MCP client timeouts and by T3 Connect's roughly 100 s idle drop.

#### `t3_thread_interrupt` — `writesThreads`, forwardable (`tools.ts:311`)

- **Input:** `{ environmentId?, threadId, runId?, reason?, stop?: boolean, clientRequestId? }`. With `stop`, it behaves like the Stop button: it interrupts, holds the queue, ends PR watches, and stops the thread's delegates.
- **Output:** `{ threadId, runId|null, status: interrupt_requested|no_active_run|completed|failed|cancelled|interrupted|rolled_back }`.

#### `t3_thread_update` — `writesThreads`, forwardable (`tools.ts:267`)

Renames a thread (`action:'rename'` with `title`) or regenerates its title. Implemented in
`ThreadMetadataMcpService.update`.

#### `t3_environment_links` — `reads`, hidden while links are off (`tools.ts:323`)

- **Input:** none.
- **Output** (`OMcp:684-703`): `{ environmentId, links: [{ environmentId, label, status: reachable|unreachable|expired, access, expiresAt, lastError|null }], notListed: string }`.
- Implemented in `PeerForwarding.links`. It probes each link with a 3 s timeout
  (`PeerLinks.ts:57`).

#### `t3_environment_link` — `writesEnvironment` (`tools.ts:337`)

Description: "Ask the user to link another machine, in a card… Returns `pending`; the outcome arrives as a message in this thread. Do not wait, poll, or call it again to check. Never ask for a pairing code in chat."

- **Input** (`OMcp:906-925`): `{ environmentId?, url?, hint?, reason?, requestedAccess?, clientRequestId? }`.
- **Output** (`928-956`): one of
  - `{status:"pending", turnItemId}`
  - `{status:"linked", environmentId, label, access}`
  - `{status:"declined"|"cancelled"}`
  - `{status:"failed", message}`
- See §3.4.

#### `t3_environment_unlink` — `writesEnvironment` (`tools.ts:351`)

- **Input:** `{ environmentId }`.
- **Output:** `{ environmentId, removed, endedThere }`.
- Implemented in `PeerLinks.unlink`.

#### `schedule_task`, `list_scheduled_tasks`, `delete_scheduled_task` (`tools.ts:170-207`)

- **`schedule_task`** is `either`:
  - **Create** (no `scheduledTaskId`): `startsThreads`, and refused for linked callers. Requires
    `prompt` and `schedule`.
  - **Update** (`scheduledTaskId` given): `writes`.
  - Input (`OMcp:726-757`): `{ environmentId?, projectId?, prompt, schedule, title?, enabled?, bindToCurrentThread?, freshSession?, clientRequestId?, scheduledTaskId? }`.
  - `schedule` is one of `{type:"interval",everyMs}`, `{type:"fixed_time",timeOfDay,weekdays?}`,
    `{type:"once",runAt}` or `{type:"webhook"}`. It may also arrive as JSON text (an OpenCode
    quirk, `OMcp:60-73`).
  - Output: `ScheduledTask { scheduledTaskId, title, prompt, enabled, projectId, boundThreadId|null, freshSession, schedule, nextRunAt|null, lastRunStatus, webhookUrl? (creation only), webhookSignature?, blockedByPolicy? }`.
- **`list_scheduled_tasks`** (`reads`): `{ environmentId?, projectId?, scheduledTaskId? }` → `{ tasks }`.
- **`delete_scheduled_task`** (`writes`): `{ environmentId?, scheduledTaskId }` → `{ scheduledTaskId, deleted }`.

#### Other orchestrator tools

- **`request_secret`** (`actsAsCaller`, thread-only, `anthropic/alwaysLoad`): shows a secret card
  and returns `{status:"saved", secretRef|file|files}` or `{status: declined|cancelled|timed_out, note?}`
  (`OMcp:839-903`).
- **`t3_background_wait`** (`readsAsCaller`): `{ taskIds[1..20], waiting? }` → `{ matched, unmatched }`.
  It keeps the thread "Working" while provider background tasks run.
- **`t3_workflow_stop`** (`writesThreads`): `{ environmentId?, threadId, subagentId… }` → `{}`.

### 2.2a `t3_background_wait`, `send_to_user`, `request_secret` (DOG1)

Definitions captured from a patched oracle (`tools/list` hides them from outside clients), in
`crates/kiln-mcp/src/definitions.json` in upstream's order (`t3_background_wait`, `request_secret`
after `task_cancel`; `send_to_user` last).

- `t3_background_wait {taskIds (1-20), waiting?}` → `{matched, unmatched}`; shown only to a thread
  whose credential has `background-wait` (`hiddenWithoutBackgroundWait`; we grant it to Claude
  sessions). Refusals (`ThreadManagementBackgroundWaitError`): no session → `orchestration_error`
  "This thread has no live provider session."; unsupported / nothing matched → `invalid_request`.
- `send_to_user {message (1-4000)}` → `{sentMessage, message: "Shown to the user. Don't repeat it."}`.
  Clients render the call (`dynamic_tool`, `mcp__t3-code__send_to_user`) as the agent's markdown.
- `request_secret {label, reason, url?, placeholder?, delivery?: secretRef|file, fields?, value?,
  timeoutMs? (1000-3600000, default 10 min), clientRequestId?}`, no output schema. Needs a live run
  (`parent_not_active` otherwise). Records the server-only `secret_request.record` command (a
  `secret_request` turn item: `waiting`/`pending` → `completed`/`saved` or `cancelled`), polls every
  500 ms, closes the card `cancelled` on timeout, run end, restart or a dropped call. Answers:
  `{status: "saved", secretRef: "secret-ref:<32 hex>"}`, `{status: "saved", file}` /
  `{status: "saved", files: {name: path}}` (owner-only files; `fields` and `value` always use files),
  or `{status: declined|cancelled|timed_out, note}` with `SECRET_REQUEST_UNSAVED_NOTE`. Clients
  answer with RPC `secrets.answerRequest {threadId, turnItemId, answer: {type: save, secret} |
  {type: save, values} | {type: decline}}`; errors `{_tag: SecretRequestError, reason}`.

### 2.2b `html_preview`, `html_render` (HTML1)

T3: `apps/server/src/mcp/toolkits/html/{tools,handlers}.ts`, `apps/server/src/htmlRender/{HtmlRender,headlessChrome}.ts`,
`packages/shared/src/htmlRender.ts`. Kiln: `crates/kiln-html` (the logic and the browser), `kiln-mcp/src/html_tools.rs`.

- Both are thread-only (`hiddenFromOutsideClients`). `html_preview` is `readsAsCaller`, `html_render` is `actsAsCaller`.
  The definitions in `definitions.json` come from T3's tool source registered with Effect 4.1.6's `McpServer` and
  `advertisedJsonSchema` (fixture `kiln-mcp/tests/fixtures/t3_html_tools.json`), since a thread token can't be minted
  against a real server from outside.
- A page is exactly one of `html` (1 to 512000 chars) or `path`. Only a `full-access` caller may pass a `path`
  (`capability_denied`: "Pass html instead of path: …"). A path must be absolute, resolve to a regular `.html`/`.htm`
  file with one hard link, be at most 25 MiB, and start with `<!doctype html` or `<html`.
- Prepare: viewport-height units (`vh`, `dvh`, `vb`, `vmax`, … in sheets, style attributes and scripts) are refused.
  `height:100%` is not refused; the client caps the fitted height at 20000. T3's bootstrap goes in first (theme sheet
  `<style id="t3-theme">` with dark, then light under `prefers-color-scheme`, then the base sheet with the 8px `html`
  gutter, and the script that posts `ui/notifications/size-changed`, links, images and shortcuts to the framing client).
  Then absolute local image paths become `data:` URLs (judged by bytes; 10 MiB each, 25 MiB per page). Kiln's
  bootstrap is T3's byte for byte (`kiln-html/assets/bootstrap.js`, tested against T3's output).
- `html_preview {path|html, width 240..1600 (728), appearance dark|light}`: headless Chrome at that width (viewport
  800 tall, scale 1), theme fragment `#t3-theme=…` with Arial-metric fonts. Answers like T3's `registerImageTool`:
  `structuredContent` `{width, contentHeight, capturedHeight, consoleMessages, missingImages?, screenshot{mimeType,
  width, height}}`, the same JSON as text, then an `image` block. A failure is `isError` with `structuredContent.error
  {_tag, operation: "preview", failureCount, message}` and the message as text. Missing images are reported, not refused.
- `html_render {path|html, title 1..200, height}`: missing images are refused (`invalid_request`). The page is stored as
  attachment `<thread segment>-<uuid>-html` (`attachments/<id>.html`) and measured at 320, 375, 430, 520, 640, 728, 860,
  1000 and 1144 (6 s; with no browser it is published without `heights`). The result is `{htmlRender: {attachmentId,
  title (trimmed, "HTML" when empty), height (clamped 80..2000, not refused), heights?}, message}`. Persistence is the
  `dynamic_tool` item's output: clients read `htmlRender` with `compactDynamicToolOutput` whatever the provider kept
  (Claude: the JSON text; Codex: the result object). T3's `recordHtmlRender` fallback for providers that drop the
  result (Antigravity) is not ported.
- Serving: `assets.createUrl {attachment, mimeType: "text/html", disposition: "inline"}` serves `text/html;
  charset=utf-8` with `Content-Security-Policy: sandbox allow-scripts allow-forms allow-popups allow-downloads`. Without
  `inline` it downloads.
- Browser: T3 downloads Chrome for Testing's headless shell and routes it through a SOCKS proxy that blocks private
  addresses. Kiln uses an installed Chrome/Chromium/Edge/Brave (`KILN_CHROME`, `/Applications`, `~/Applications`, `PATH`,
  including `chrome-headless-shell`), looked up per call, over `--remote-debugging-pipe`. The page is served from memory
  at `http://t3-page.localhost/page.html` via `Fetch`. There is no proxy yet. `--no-sandbox` is used only as root or with
  `KILN_CHROME_NO_SANDBOX=1`.
- Kiln's GPUI client can't run HTML. The card fetches the page and draws it with local headless Chrome at 728 px,
  scale 2, in the app's appearance. "Open in browser" opens the signed, sandboxed asset URL. The card isn't
  interactive: no hover, links or live resize.

### 2.3 Project toolkit (`apps/server/src/mcp/toolkits/project/tools.ts`, handlers `project/handlers.ts:226-671`)

| Tool                | Access | Input | Output |
| ------------------- | ------ | ----- | ------ |
| `t3_project_list`   | `reads` | `{ environmentId?, cursor?, limit? ≤100 }` | `{ projects: Project[], nextCursor }` |
| `t3_project_read`   | `reads` | `{ environmentId?, projectId }` | `Project` |
| `t3_project_create` | `writesEnvironment` (linked callers allowed) | `{ environmentId?, …ProjectCreatePayload, workspaceRoot? }`. Without `workspaceRoot` it creates a git repo with a README, an icon and a first commit. `createWorkspaceRootIfMissing` creates the folder. | `Project & { commitError? }` |
| `t3_project_update` | `writesEnvironment` | `{ environmentId?, projectId, …ProjectUpdatePayload }` | `Project` |
| `t3_project_delete` | `writesEnvironment` | `{ environmentId?, projectId, force? }` | `Project`. The folder on disk is kept. |
| `t3_project_clone`  | `writesEnvironment` (linked callers allowed) | `{ environmentId?, …SourceControlCloneRepositoryInput }` | `SourceControlCloneRepositoryResult`. Register the clone afterwards with `t3_project_create`. |
| **`t3_thread_launch`** | `startsThreads(…, "stamped")` | see below | `{ threadId, link?, projectId, modelSelection, runId|null, status|null }` |

`t3_thread_launch` input (`project/tools.ts:108-151`):

```
{ environmentId?, projectId?, scratch?, title (required), generateTitle?, modelSelection?,
  runtimeMode?, interactionMode?,
  workspaceStrategy?: {type:"root",branch?} | {type:"existing_worktree",worktreePath,branch?}
                    | {type:"worktree",baseRef,branch?,startFromOrigin?},
  message? ≤120k (omit for an idle thread), attachments? ≤8, outputSchema?, clientRequestId?,
  delegatedFrom?: {environmentId, threadId, title},  // set by a peer for remote delegation
  workflowRun? }
```

The `workspaceStrategy` union is defined at `packages/contracts/src/orchestrationV2.ts:785-800`.
This is the tool outside clients and peers use to start work. Remote `delegate_task` is built on
it.

### 2.4 Worktree toolkit (`apps/server/src/mcp/toolkits/worktree/tools.ts`, schemas `packages/contracts/src/worktreeMcp.ts`)

- **`t3_worktree_handoff`** (`actsAsCaller`, thread-only): moves *this* thread into a new git
  worktree on a new branch.
  - Input: `{ branch, baseRef?, startFromOrigin?, runSetupScript? (default true), continuationPrompt? }`.
  - Output: `{ worktreePath, branch, baseRef, startedFromOrigin, setupScript: started{scriptName,terminalId}|no-script|skipped|failed{detail}, continuation: scheduled{delivery}|skipped|failed{detail}, note }`.
  - The move ends the live provider session. The continuation prompt runs on the next turn.
  - Implemented in `WorktreeMcpService` (`apps/server/src/mcp/WorktreeMcpService.ts`).
- **`t3_worktree_status`** (`readsAsCaller`, thread-only). No `parameters`: it must advertise
  `{type:"object"}`, because an empty Struct serializes to `anyOf`, which breaks clients
  (`worktree/tools.ts:36-40`).
  - Output: `{ attached, worktreePath|null, branch|null, projectWorkspaceRoot, defaultStartFromOrigin }`.
- **`t3_worktree_list`** (`reads`, forwardable): `{ environmentId?, threadId?, query?, cursor?, limit?, refKind?, includeMatchingRemoteRefs? }` → `VcsListRefsResult`.

### 2.5 Thread toolkit (`apps/server/src/mcp/toolkits/thread/tools.ts`, handlers `thread/handlers.ts`)

| Tool | Access | Notes |
| ---- | ------ | ----- |
| `t3_thread_organize` | `writesThreads` | `{ environmentId?, threadId?, action: pin|unpin|snooze|unsnooze|settle|unsettle|archive|unarchive|mark_unread, snoozedUntil? }` → `DispatchCommandResult \| {settlesWhenTurnEnds:true}` (`tools.ts:34-60`) |
| `t3_queue` | `either` | Queued messages: list, read (`reads`); edit, cancel, reorder, promote_to_steer (`writesThreads`). `beforeRunId: null` means "to the end"; T3 0.1.14 advertises it as a plain string (as we do), 0.1.15 as nullable. |
| `t3_pending_request` | `either` | Pending user questions: list, read, respond. Cannot approve permission requests. |
| `t3_thread_configure` | `either` | `{ environmentId?, threadId?, modelSelection? }`. Without `modelSelection`: `{threadId, modelSelection, runtimeMode, interactionMode}`. With it: sets provider, model and options (`{sequence}`); another instance dispatches `provider.switch`. |
| `t3_thread_transfer` | `either` | fork, merge_back, status (context transfer): `status` is `reads`, `fork` and `merge_back` are `writesThreads` over `[threadId, targetThreadId]` (`handlers.ts:165-216`). Specs: #47, #48. |
| `t3_thread_search` | `reads` | Search by title, branch, PR, project, then message text. |
| `run_scheduled_task_now` | `writesEnvironment` | Starts a scheduled task now and returns its thread. |
| `t3_submit_output` | `actsAsCaller` | Returns structured output against an `outputSchema`. |

### 2.6 Remaining toolkits (lower priority)

| Toolkit (dir) | Tools | Access |
| ------------- | ----- | ------ |
| environment | `t3_environment_read` (identity, preferences, machine load) | `reads` |
| | `t3_environment_preferences_update` | `writesEnvironment` |
| attachment | `t3_attachment_prepare_upload`, `t3_attachment_discard` | `writes` |
| | `t3_thread_send_attachments` | `writesThreads` |
| message | `send_to_user` | `actsAsCaller` |
| html | `html_preview` | `readsAsCaller` |
| | `html_render` | `actsAsCaller` |
| preview | `preview_*` (12 tools) | `readsAsCaller` or `actsAsCaller` |
| previewControls | `t3_preview_list` | `readsAsCaller` |
| | `t3_preview_close` | `actsAsCaller` |
| device | `device_list`, `device_screenshot` | `readsAsCaller` |
| | `device_open`, `device_close` | `actsAsCaller` |
| pullRequests | `link_*`, `unlink_*`, `watch_*`/`unwatch_pull_request` | `writesThreads` |
| | `pull_request_read`, `pull_request_list`, `list_thread_pull_requests`, `read_pull_request_guide` | `reads` |
| | `pull_request_create`, `pull_request_update`, `pull_request_respond`, `pull_request_review`, `pull_request_merge`, `write_pull_request_guides`, `ci_logs`, `ci_rerun` | `writesWithCapability` |
| issues | `list_issues`, `read_issue`, `list_thread_issues` | `reads` |
| | `create_issue`, `comment_on_issue`, `set_issue_state` | `writesWithCapability` |
| | `link_issue`, `unlink_issue` | `writesThreads` |
| theme | `t3_theme_read` | `reads` |
| | `t3_theme_set` | `writesEnvironment` |
| workflow | `t3_workflow` | `either` |
| feedback | `t3_feedback` | `writes` |
| toolSearch | `tool_search` | `readsAsCaller` |
| (raw) | `tool_call` | thread-only (`McpHttpServer.ts:1670`) |

The full set is assembled in `layerTools` (`McpHttpServer.ts:1607-1624`). MCP *events*
(SEP-3415 milestones: poll, stream, webhooks) are offered to outside clients only
(`McpHttpServer.ts:1858-1881`).

---

## 3. Peer links (`apps/server/src/peer/`)

### 3.1 Model

A **link** is one-way. Environment A ("linking") signs in to B's `/mcp` as an OAuth outside
client using a pairing code that B minted. A's agents then call B's T3 tools with A's link token.
B enforces both the link's access and the calling agent's modes (`packages/contracts/src/peerLink.ts:6-23`).

- **Stored link (A side):** `PeerLink { environmentId, label, urls[], access, linkedAt, expiresAt, lastReachedAt, lastError }`.
  - The row lives in the SQLite table `peer_environment_links` (migrations
    `apps/server/src/persistence/Migrations/070_PeerLinks.ts`, `071_PeerLinkFence.ts`).
    Columns: `environment_id, secret_name, label, urls_json, access, linked_at, expires_at, last_reached_at, last_error, fenced`.
  - The token itself is in the server secret store under `peer-link-<hex>` (`PeerLinks.ts:259-263, 572-608`).
- **Status** is computed when listed: `reachable | unreachable | expired` (`peerLink.ts:25-33`).
- **Link failure reasons:** `unreachable, not_a_t3_environment, incompatible, self, pairing_rejected, expired, unknown_link, storage, disabled` (`peerLink.ts:73-90`).
- **Feature gate:** `settings.linkedEnvironmentsEnabled` (Settings → Labs). It must be on at
  **both** ends.

### 3.2 Establishing a link (`PeerLinks.linkWith`, `PeerLinks.ts:510-610`)

Input is `PeerLinkCreateInput { url, alternateUrls?, pairingCode, access, expectedEnvironmentId?, expectedLabel? }` (`peerLink.ts:45-61`).

1. **Normalize each URL to its origin.** Plain `http` is allowed only for loopback or a Tailscale
   host; otherwise https is required (`peerOrigin`, `PeerLinks.ts:177-201`). Redirects are
   disabled (`redirect:"manual"`), so credentials never follow a redirect (`265-269`).
2. **Probe `GET /.well-known/t3/environment`** (descriptor,
   `packages/contracts/src/environmentHttp.ts:590`). The timeout is 3 s on loopback and 10 s
   otherwise, with one retry (`PeerLinks.ts:51-55, 277-291`).
   - With `expectedEnvironmentId`, only URLs that answer as that environment are kept.
3. **Refuse** self-links (`self`). Refuse a peer whose descriptor lacks
   `capabilities.mcpModeLimitHeader && capabilities.linkFence` (`incompatible`)
   (`PeerLinks.ts:242-243, 546-557`; `packages/contracts/src/environment.ts:186-194`). Refuse an
   address that answers as an already-linked peer at a different URL.
4. **OAuth sign-in without a browser** (`signIn`, `PeerLinks.ts:330-449`):
   1. `POST /oauth/mcp/register` with
      `{ client_name: "T3 Code · <my label>", redirect_uris: ["http://127.0.0.1/t3code-peer-link"], software_id: "t3code-peer-link" }`.
      Nothing listens on that redirect URI; the code comes back in the JSON response.
   2. Generate a PKCE verifier (32 random bytes, base64url) with an S256 challenge, a `state`,
      and `resource = <origin>/mcp`.
   3. `POST /oauth/mcp/decision` with
      `{ authorization: { response_type:"code", client_id, redirect_uri, code_challenge, code_challenge_method:"S256", state, resource }, decision: { _tag:"pairing-code", access, code: pairingCode } }`.
      The response is `{ redirectTo }`. Parse `code` from it and check `state`.
   4. `POST /oauth/mcp/token` with
      `{ grant_type:"authorization_code", code, redirect_uri, client_id, code_verifier, resource }`.
      The response is `{ access_token, expires_in, … }`.
5. **Store the token** in the secret store and upsert the row with
   `expiresAt = now + expires_in` and `fenced = 1`. The previous secret is removed.

On B's side, the session is an MCP client session flagged `peerLink: true` (from `p:1` in the
signed client_id). Its label is the `T3 Code · …` name, and it appears in B's Connections.

### 3.3 Expiry and renewal

- B issues the session with a 30-day TTL (`EnvironmentAuth.ts:88`).
- **Every authenticated use renews it.** `renewPeerLinkSession` moves the expiry to `now + 30d`
  when it is at least one day short of that (`PEER_LINK_RENEWAL_STEP`, `EnvironmentAuth.ts:91, 1639-1660`).
- B returns the new expiry in `T3-Link-Expires-At`. A records it with `recordExpiry`, which only
  ever moves it later (`PeerMcpClient.ts:129-146`, `PeerLinks.ts:810-814`).
- Net effect: links expire after 30 days *of inactivity* (`docs/user/remote-access.md:78`). An
  expired link must be linked again with a new pairing code.

### 3.4 Agent-initiated linking (`t3_environment_link`, `PeerLinkRequests.ts`)

1. **`request`** (`PeerLinkRequests.ts:186`) dispatches `link_request.record`, which puts a
   `link_request` turn item (a card) in the calling thread. The card id is
   `turn-item:link-request:<thread>:<requestNamespace>:<clientRequestId>` (`418-421`).
   - It returns `{status:"pending", turnItemId}` right away.
   - A retry with the same `clientRequestId` returns the card's current outcome.
2. **The user answers in the client.** The answer arrives through the WebSocket RPC
   `peerLinks.answerRequest` with
   `PeerLinkRequestAnswerInput { threadId, turnItemId, answer: {type:"link", environmentId?, label?, urls[], access, pairingCode} | {type:"use-existing", environmentId} | {type:"decline"} }`
   (`peerLink.ts:232-253`).
   - The pairing code goes straight to `PeerLinks.link`. It never enters the transcript.
3. **The agent is woken** (`PeerLinkRequests.ts:349-406, 455-492`). The card is updated, and a
   **wake message** with a notification is queued in the thread:
   `{ source: {kind:"background_task"}, outcome: completed|failed|cancelled, summary }`. The text
   is, for example,
   `"The user linked X with auto access. Pass environmentId <id> to act there."`.
   This wake path is the same one other background notifications use.

Details that matter for compatibility (all implemented in Kiln, LINK1: `kiln-domain`
`decide/link.rs`, `kiln-server` `peer/link_requests.rs`, `kiln-app` `ui/link_card.rs`):

- **Order of checks in `request`:** a thread caller is required; Linked environments must be on
  (`capability_denied`, `LINKED_ENVIRONMENTS_OFF`; the tool is also hidden from `tools/list` while
  off); `url` and `environmentId` together are `invalid_request` ("Pass either environmentId or
  url, not both. Pass neither to let the user pick the machine."); an unexpired link to the named
  `environmentId` answers `{status:"linked", environmentId, label, access}` at once (and, with a
  `clientRequestId`, closes that request's still-pending card as linked without waking anyone);
  a retry with the same `clientRequestId` returns the card's current outcome (`resultOf`); there
  must be an active run with a root node (`parent_not_active`, "Asking to link an environment
  requires an active run owned by this MCP provider session.").
- **Card id** `turn-item:link-request:<enc thread>:<enc requestNamespace>:<enc key>` where the key
  is the `clientRequestId` or a fresh UUID. **Command ids**:
  `command:mcp:<enc ns>:link-pending:<enc key>` to open it, `link-request:<card>:<linkStatus>` to
  answer, `link-request:<card>:linked-on-retry` to close it on a retry.
- **`link_request.record`** (internal: `orchestration.dispatchCommand` refuses it as an unknown
  variant) carries `{threadId, runId, nodeId, turnItemId, url?, reason, environmentId?, label?,
  hint?, requestedAccess?, linkStatus, linkedEnvironmentId?, linkedLabel?, linkedAccess?,
  failure?, answeringTurnItemIds?, wake?: {messageId, text, notification}}`. A new card needs its
  run's current root and a live run; an answer may land after the run ended. An answered card
  stays answered (the command records nothing). The item's `status` is `waiting` / `completed`
  (linked) / `failed` / `cancelled` (declined or cancelled); its `title` is `label ?? url ??
  "Link an environment"`. A **linked** answer also cancels older pending cards that asked for the
  same machine and access (`askedForLinkedMachine`: same `requestedAccess`, and the same
  `environmentId`, or the same `url`, or a non-empty `hint` equal to the linked label), except
  cards in `answeringTurnItemIds`. The wake is dispatched as a `message.dispatch`
  (`queue_after_active`, `createdBy: agent`, `creationSource: server`, the same `commandId`) in the
  same commit, never into an archived or deleted thread.
- **`thread.stop`, `thread.settle`, `thread.archive`** cancel the thread's pending link cards
  without waking anyone (`closePendingLinkRequests`).
- **Answer (`peerLinks.answerRequest`, `access:write`):** errors are
  `{_tag:"PeerLinkRequestError", reason: load_failed|not_found|already_answered|record_failed}`.
  A link the other environment refuses is not an error: the card closes `failed` with the link
  error's message. A `link` answer with an `environmentId` to a card that has both `url` and
  `environmentId` fails ("This request is from before an update. Ask for the link again.").
  `use-existing` needs an unexpired link ("That environment is no longer linked here, or its link
  expired. Link it again.").
- **Wake texts** (`outcomeNotice`; `target = url ?? environmentId ?? "a machine"`):
  linked `"The user linked <label> with <access> access. Pass environmentId <id> to act there."`
  (summary `Linked <label>`, outcome `completed`); failed `"Linking <target> failed: <failure>.
  Call t3_environment_link again if the user still wants it."` (`Could not link <target>`,
  `failed`); declined/cancelled `"The user declined to link <target>."` (`Declined to link
  <target>`, `cancelled`). The wake message id is `message:link-request:<card>`.
- **T3's card** (`apps/web/src/components/chat/LinkRequestCard.tsx`) heads "Link a machine to this
  environment" / "Link {target} to this environment" with the reason, Decline and "Choose
  machine…"/"Review link…", which opens a two-step wizard (machine, access) with an address field
  (`https://machine.tailnet.ts.net`), a pairing code field and "Use this link" for an existing
  link. Kiln's card does the same in one panel above the composer: existing unexpired links
  (preselected by `environmentId`, else by a hint that matches a label; none when the agent named
  an address) or "Another machine" with address, masked pairing code and access, then Link / Use
  this link / Decline.

### 3.5 Forwarded MCP calls (`PeerForwarding.ts`, `PeerMcpClient.ts`)

`McpToolAccess.routed` hands a call that names another environment to `PeerForwarding.call`
(`PeerForwarding.ts:266-295`):

- **`requireEnabled`**: no new work starts over links while they are off. Following running
  tasks still works.
- **`forwardingCaller`** (`127-133`): the caller is checked here, and **work started by a link
  may not use this environment's links**. Links do not chain.
- **`forward`** (`168-217`):
  - Encodes the params and drops `environmentId`.
  - Refuses a `runtimeMode` above the link's access (`assertWithinLinkAccess`, `151-166`).
  - Refuses attachments.
  - Rewrites `clientRequestId` to `fwd:<sha256(requestNamespace + "\n" + id)>`, so two agents
    here sharing the one link session never collide there (`139-143`).
  - Adds `sender = { environmentId, threadId, title }` of the calling thread.
- **`t3_thread_wait`** is clamped to ≤45 s per forwarded call (`232-247`).

`PeerMcpClient.call` (`PeerMcpClient.ts:192-322`):

1. Resolve the link (`PeerLinks.resolve`, `730-790`). The token is sent only to a URL that still
   answers as that environment.
2. **Keep one MCP session per (environment, url).** A new session is opened with
   `POST /mcp { initialize, protocolVersion:"2025-06-18", clientInfo:{name:"t3code-peer",version:"1"} }`
   followed by `notifications/initialized`. The handshake has the probe timeout; tool calls have
   none (`148-190`).
3. Send `tools/call` with headers `authorization`, `T3-Mode-Limit`, `T3-Sender-Thread`,
   `mcp-session-id`, `mcp-protocol-version`, and
   `accept: application/json, text/event-stream`.
4. **Error mapping** (`239-257`):
   - `404` (the peer restarted and sessions are in memory): reopen the session and retry once.
   - `401`: `capability_denied` ("no longer accepts this link").
   - `403`: Linked environments is off there.
   - Any other non-200: `orchestration_error`.
5. Decode the text content as JSON of the tool's success schema. When `isError` is set, decode
   `{code,message}` and keep the peer's own code (`259-307`).
6. Record the outcome on the link (`lastError`, `lastReachedAt`) (`309-321`).

**On B's side**, the call comes in as an OAuth client with `linked: true`:

- The modes are the narrower of the link's access and `T3-Mode-Limit`.
- Everything the call starts is stamped with
  `linkOrigin = { sessionId, label, access }` (`McpToolAccess.startsThreads` →
  `linkOrigin.ts:19-29`).

### 3.6 `linkOrigin` fencing (`apps/server/src/mcp/linkOrigin.ts`)

A link is **fenced** unless its access is `full-access` (`packages/contracts/src/orchestrationV2.ts:126-140`).
A fenced caller is either the link session itself, or a thread whose `linkOrigin` was stamped by
that link (`callerLinkOrigin`).

A fenced caller:

- **May change only threads its own link started**: `assertSameLink` compares
  `target.linkOrigin.sessionId` (`linkOrigin.ts:47-55`). `McpToolAccess.writesThreads` applies it
  to every target thread.
- **Cannot change the environment**: projects, settings, scheduled tasks, or links
  (`assertNotLinked`, `58-63`). It cannot reach full access either (`assertFullAccessNamingLink`).
  - Exceptions are `writesEnvironment(…, {linkedCallers:"allowed"})`: `t3_project_create` and
    `t3_project_clone` add things without touching existing ones.
- Is not restricted on reads.
- Skips project setup scripts (`docs/user/remote-access.md:80`). **UNVERIFIED** where in code.

Threads started by a link may not use the receiving environment's own links
(`PeerForwarding.ts:121-133`).

### 3.7 Remote delegation (`RemoteDelegation.ts`)

`delegate_task` with `target.environmentId` (`RemoteDelegation.ts:269-466`):

1. **Requires an active parent run**, as for a local task. `isolation:"worktree"` is refused,
   because the commit may not exist there (`294-303`): the forwarded `t3_thread_launch` below
   carries no `workspaceStrategy`, so the thread there runs in the project's checkout. (Kiln
   lifts this for Kiln peers only: §3.11 *Remote worktree tasks*.)
2. **Picks provider, model and options.** They inherit when the provider is the same. Agent-mode
   picks are stripped unless both the parent and the link are full-access. Runtime and
   interaction modes are sent only if explicitly requested.
3. **Resolves the remote project**: the given `target.projectId`, or the one with the same
   repository (`resolveRemoteProject`, `184`).
4. **Forwards `t3_thread_launch`** to the peer with
   `{ projectId, title, modelSelection, runtimeMode?, interactionMode?, message: task, clientRequestId: "delegate:<parentThread>:<key>", delegatedFrom: { environmentId: here, threadId: parent, title } }`
   (`367-386`). The remote thread is then marked as a subagent of the parent thread here.
5. **Records the task here** with `delegated_task.remote.request { parentThreadId, parentRunId, parentNodeId, task, driver: "remote", modelSelection, remoteChild: {environmentId, threadId, label, title, runId?}, completionWake }`
   (`403-417`). The local task has `childThreadId: null` and `remoteChild` set. If recording
   fails, the remote thread is stopped.
6. **A follower fiber** (`followOne`, forked into `followers`) waits on the remote thread. It
   loops on forwarded
   `t3_thread_wait { untilDelegatedWorkSettled: true, timeoutMs: FOLLOW_WAIT_MS (10 min, clamped to 45 s by PeerForwarding) }`
   and backs off exponentially up to 5 min while the peer is unreachable (`56-75, 798-980`).
   - When the run settles, it reads the last reply (`lastReply`, `635`) and dispatches
     `delegated_task.remote.complete { status, result }` (`557-575`).
   - That completion runs the same delegated-completion delivery as a local child (§4), so the
     parent wakes the same way.
7. **On restart**, `start()` re-follows every open remote task (`1068-1092`).
8. **Follow-ups and cancel.**
   - `t3_thread_send` to the remote child, followed by `followUp` (`467-556`), records a new
     task (`delegated_task.remote.request`, `495`). Kiln does the same (TASK1, §5.1).
   - `task_cancel` becomes `cancel`, which forwards `t3_thread_interrupt {stop:true}` to the peer
     and records `delegated_task.remote.stop`.

### 3.8 Reading a linked thread live (`PeerThreadRelay`, `linkThreadHttp.ts`)

So that A's UI can follow B's thread without pairing directly with B:

**B serves three link-only HTTP routes** (`apps/server/src/peer/linkThreadHttp.ts`; route
constants at `packages/contracts/src/peerLink.ts:106-114`):

- `GET /api/links/thread/stream?thread=<id>`: SSE (`data: <json>\n\n`, `: ping` every 20 s,
  `apps/server/src/eventStreamResponse.ts`) carrying `OrchestrationV2ThreadStreamItem` with a
  bounded snapshot. The same items the owner's subscription would see.
- `GET /api/links/thread/history?thread=<id>&cursor=<c>`: returns `OrchestrationV2ThreadHistoryPage`.
- `GET /api/links/thread/item?thread=<id>&item=<itemId>`: returns `OrchestrationV2GetTurnItemResult`.

Admission (`admitLink`, `linkThreadHttp.ts:45-85`):

- No `Origin` header.
- The bearer must verify as an MCP client session (verifying renews it).
- The session must be `peerLink` (`403 not_a_link_session` otherwise).
- Links must be enabled (`403 linked_environments_off` otherwise).
- The thread must exist (`404 thread_not_found` otherwise).
- Every access level may read. Open streams re-check every 30 s and end on revoke (`28`).
- Responses carry `T3-Link-Expires-At`.

**A relays to its own clients** with `PeerThreadRelay` (`apps/server/src/peer/PeerThreadRelay.ts`)
over the WebSocket RPCs `peerLinks.subscribeThread` (stream), `peerLinks.threadHistoryPage` and
`peerLinks.threadItem` (`packages/contracts/src/rpc.ts:1007-1024`).

- A stream silent for 75 s counts as dead (`PeerThreadRelay.ts:32-36`).
- Errors become `PeerLinkThreadReadError { reason: disabled|unknown_link|expired|rejected|unreachable|thread_not_found|incompatible, label, message }`.
  A `404` without a `thread_not_found` code means "incompatible: old version" (`80-110`).

### 3.9 Other link routes and RPCs

**WebSocket RPCs** (`packages/contracts/src/rpc.ts:608-617, 982-1061`):

| RPC | Payload → result |
| --- | ---------------- |
| `peerLinks.list` | `{}` → `{ links: PeerLinkSummary[] }` |
| `peerLinks.names` | `{}` → `{ links: {environmentId,label}[] }`. Needs thread-read access only. |
| `peerLinks.link` | `PeerLinkCreateInput` → `PeerLink` |
| `peerLinks.unlink` | `{environmentId}` → `{removed, endedThere?}` |
| `peerLinks.answerRequest` | see §3.4 |
| `peerLinks.subscribeThread`, `peerLinks.threadHistoryPage`, `peerLinks.threadItem` | see §3.8 |
| `peerLinks.pairClient` | `{environmentId}` → `PeerLinkClientPairingResult` |
| `peerLinks.pairLink` | `{environmentId, access}` → `PeerLinkClientPairingResult` |

`pairClient` and `pairLink` ask the linked environment, over the link, for a one-time pairing
credential. `pairClient` gives the user's client a credential for "Connect to interact".
`pairLink` gives a pairing code for linking a third environment. The result is either
`{type:"credential", environmentId, label, urls, credential, expiresAt}` or
`{type:"unsupported", reason: link_access|version|refused|unreachable, …}` (`peerLink.ts:163-210`).
Both require a full-access link.

**HTTP**: `POST /api/peer-link/client-pairing` with
`PeerLinkClientPairingRequest { scopes, clientLabel, link?: {access} }` returns
`{ credential, expiresAt }` (`packages/contracts/src/environmentHttp.ts:1066-1075`,
`apps/server/src/peer/http.ts`, `apps/server/src/peer/PeerClientPairing.ts`). It accepts only a
peer-link session.

**Unlink** (`PeerLinks.ts:699-728`) deletes the row and the secret, then calls the peer's
`POST /oauth/mcp/revoke {token}` (`endedThere`).

**CLI**: `t3 environment link <addr> --pairing-code <code> --access <mode>` and
`--from <file>` (`docs/user/cli.md:39`).

### 3.10 What the UI shows (from `docs/user/remote-access.md:72-90`, `docs/user/subagents.md`)

- **Settings → Environments → Linked environments → Link.** There is also drag-to-link on the
  Environments map, and "Link several…".
  - An "Also link … back" checkbox makes a two-way link.
  - Each link shows its status (reachable, unreachable, expired) with access, expiry and the
    last error.
  - A link can be forgotten here.
- **Settings → Sharing & access** on B lists the link's session (`T3 Code · <A label>`) and can
  revoke it.
- **An agent-requested link** appears as a `link_request` card in the thread: pick a machine and
  access, then paste a pairing code or choose an existing link.
- **A remote delegated task** shows as a subagent card. Opening it shows the remote thread live
  and read-only in the right panel via the relay. "Connect to interact" pairs directly, in one
  click when the link has Full access.
- **On B**, the thread shows `delegatedFrom` (the remote parent, with a way back), and messages
  from A carry the `T3-Sender-Thread` name.
- `@`-mentions can reference threads on linked machines.

### 3.11 Kiln-only extensions (LINK1–LINK3): machines, linking both ways, discovery, access requests, remote worktree tasks

**None of this is T3 wire.** Every route and RPC here is new and namespaced `kiln`; a real T3 peer
answers 404 / unknown method and Kiln degrades to T3's one-way behaviour. Nothing T3 sends or
expects changed.

T3 itself offers "Also link … back" only from a client connected to **both** machines with
`access:write` sessions (`packages/client-runtime/src/linkBatch.ts` `linkBackOffer`: the client
mints a code on the source with its own session and calls `peerLinks.link` on the target). Kiln
adds a server-to-server path for the common case where the client only knows one side.

#### Machines: environments and links (LINK3, app only)

Two different things connect machines, and the app keeps them apart in plain words:

- An **environment** ("In this app"): this app connects to that machine's server as a client
  (pairing link or code, `oauth/token`), so its projects and threads appear in this app. Nothing
  changes on either server's links.
- A **link**: server to server (§3.1), so agents on one machine can use the other. One-way; the
  two directions are two links, each with its own access: "Agents here can use it" (this
  computer's server → it) and "Its agents can use this machine" (it → this computer).

Settings → Connections shows one **Machines** list, a row per environment id, merging the saved
environments, the links this computer's server holds (`peerLinks.list`), the links each saved
environment holds (its `peerLinks.list`, read with this app's session there when it has
`access:read`: that is how "Its agents can use this machine" is known; for a machine not in this
app it is shown as not known), and found machines. Each row has a switch per part with a
one-line explanation, its access and status, Kiln/T3, and reachability.

- **Turning a link on directly** is T3's `linkWithMintedCode`
  (`packages/client-runtime/src/linkBatch.ts`, minting in `state/peerPairingCode.ts`): with this
  app's session on the machine linked **to**, `POST /api/auth/pairing-token {label: "T3 Code link",
  access, purpose: "peer-link"}` (needs `access:write`, and its descriptor's
  `peerLinkPairingCodes`; the answer must be a peer-link code at that access), then `peerLinks.link`
  on the other with the addresses the app has for it (`directEndpoints`, this computer's network
  addresses, the app's own base URL; loopback last), `expectedEnvironmentId` and `expectedLabel`.
  Only T3 wire, so it works with T3 machines (`kiln-client::peer_links`). Offered when the app is
  connected to both with `access:write` (from `GET /api/auth/session`), as T3's `linkBackOffer`.
  Otherwise the row says why and offers an access request (found Kiln) or a link code.
- **Turning off** asks first: "Agents here can use it" → `peerLinks.unlink` here; "Its agents can
  use this machine" → `peerLinks.unlink {environmentId: <this computer>}` on it through the app's
  session there; "In this app" → remove the saved environment.
- **Live:** the lists are read when Settings opens, when an environment connects, after each
  change the app makes, and whenever an access request settles (a sent one is answered or
  finished; one here is answered, collected, or linked back): the app re-reads links, every
  machine's links and scopes, and devices.

#### Link both ways

- **On A:** `kiln.peerLinks.linkBack {environmentId, access}` (`access:write`, and the caller must
  hold `access`'s scopes, as `peerLinks.pairLink`). A mints a one-use link pairing code for itself
  at `access` (the reverse direction: what B's agents may do on A), then `POST
  /api/kiln/peer-link/link-back` on B with the link's bearer token and
  `{environmentId, label, port, pairingCode, access}`. The minted code is revoked afterwards
  whether or not B used it. Result: `{type:"linked", link}` (B's link to A, as B stored it) or
  `{type:"unsupported", reason: disabled|unknown_link|link_access|unreachable|storage|version|refused, message}`.
  The forward link stands either way.
- **On B:** the route admits only the bearer of a link session (no `Origin`), only while Linked
  environments is on (`403 linked_environments_off`), and only for a **full-access** link
  (`403 not_a_full_access_link`). B links to `http://<request source address>:<port>` with
  `expectedEnvironmentId` = the id A gave, so only an address that answers as that environment is
  kept, and all of `PeerLinks.link`'s checks apply (http only on loopback/tailnet, descriptor
  capabilities, not self). A link B already holds to that environment is returned unchanged,
  never replaced. Failures are `422 {error:"link_failed", linkError}`.
- **Why full access:** a link below full access is fenced and may not change B's links (§3.6);
  the same rule T3 uses for minting pairing codes over a link (`POST /api/peer-link/client-pairing`).
  A full-access link's agents could already link B anywhere themselves, so this adds no power.
- **404 / 405** (T3, or an older Kiln): "The other machine doesn't support linking back; link it
  from there."
- **App:** Settings → Connections → Link with a code has a *Link both ways* toggle with the reverse access;
  after `peerLinks.link` succeeds the app calls `kiln.peerLinks.linkBack` and shows the outcome
  under the links. It does **not** also add each side to the other's saved environments: a saved
  environment needs a client credential with scopes on the other machine, which T3 hands out only
  through an explicit "Connect to interact" (`peerLinks.pairClient`, full-access links). Doing it
  silently would give this app's user a client session on B that nobody asked for.

#### Discovery (`kiln-client::discovery`)

- **Sources:** Tailscale peers from `tailscale status --json` (online peers, first IPv4 Tailscale
  address, else the MagicDNS name; the CLI is behind a seam, never run in tests), and hosts from
  `~/.ssh/config` plus `~/.ssh/known_hosts`, read as T3's desktop app reads them for SSH
  environments (`packages/ssh/src/config.ts`: `Host` aliases without patterns, `HostName` with
  `%h`, `Include` with `~` and globs relative to `~/.ssh`, a `Match` block making later values
  uncertain; known hosts not already named by an alias, skipping hashed entries and patterns).
- **Probe:** `GET /.well-known/t3/environment` on ports 3773 and 3774 of each host, 1.5 s timeout,
  all at once, no redirects. A machine whose `GET /api/kiln/peer-link/access-requests`
  (below) answers Kiln's `{kiln: true}` is Kiln; otherwise T3 (a current real T3 answers that
  path with its web app's page, `200 text/html`, not `404`). One row per environment id (Tailscale first), this machine left
  out. The app marks rows Linked (this computer's server has a link) or Saved (an environment this
  app connects to). mDNS is not used (deferred).

#### Access requests

- `GET /api/kiln/peer-link/access-requests` → `{kiln: true, acceptsAccessRequests, version: 2}`
  (setting and Linked environments both on; LINK1 Kilns omit `version`, meaning 1).
  Unauthenticated; says nothing else.
- `POST /api/kiln/peer-link/access-requests` `{environmentId, label, requestedAccess, version?: 2,
  parts?}` → `{requestId, pollToken, expiresAt}`. Version 2 `parts` (named from the requester A's
  side, each `{access}`, at least one): `environment` (show B in A's app), `link` (A → B),
  `linkBack` (B → A). Without `version: 2` + `parts` the request is the link at
  `requestedAccess` (version 1). Refusals: `403 origin_not_allowed` (any `Origin` header),
  `403 access_requests_off`, `403 source_not_allowed`, `400 invalid_request`, `429 rate_limited`,
  `429 too_many_pending`.
- `GET /api/kiln/peer-link/access-requests/<id>` with `authorization: Bearer <pollToken>` →
  `{status: pending|denied|expired|collected}` or, once, `{status:"approved", parts (granted),
  pairingCode?, access? (the link), client?: {credential, access, expiresAt}, linkBack?:
  {access}}`. Unknown id or wrong token: `404`. Responses are `no-store`.
- **Granting** (B): each part at most as asked (unticked → not granted; access never raised; an
  answer granting nothing is a denial). `link` mints a one-use peer-link code at its access.
  `environment` mints a one-use client pairing credential (request TTL) with scopes by access:
  read-only → `orchestration:read, diagnostics:read, terminal:read, filesystem:read`; full access →
  T3's standard set; anything between → those plus `orchestration:operate, terminal:operate,
  filesystem:write, preview:operate, source-control:write` (no settings or access scopes).
  `linkBack` records a one-use **allowance** for that request. The answering session must hold the
  scopes it hands out.
- **On A:** the link as before; the client pairing is kept (not in the snapshot) until the
  session that sent the request calls `kiln.accessRequests.collect {requestId}` → `{environmentId,
  label, url, credential, access, expiresAt}` (once), and the app pairs with it as Add environment
  would; `linkBack` runs link-back (below) over the new (or existing) link at the granted access,
  even below full access. The outgoing entry carries `parts: {<part>: {status:
  pending|done|ready|collected|denied|failed|unsupported, message?}}` and `status: linked` (the
  link was made), `approved` (something else was), `denied`, `expired` or `failed`.
- **Old versions:** A reads the `GET` first. A version 1 Kiln gets a version 1 request for the
  link only (other parts `unsupported`; with no link asked for A refuses up front). A version 1 A
  asking a version 2 B is a link request as before, and its answer keeps `pairingCode` / `access`.
- WebSocket RPCs: `kiln.accessRequests.subscribe` (`access:read`, stream of `{enabled, incoming,
  outgoing}`; incoming entries carry `parts`, `granted`, `collected`, `linkedBack`),
  `.setEnabled {enabled}`, `.answer {requestId, approve, parts? | access?}` (approving needs the
  scopes handed out), `.request {url, environmentId?, parts? | access}` (A sends and follows the
  request; on approval it calls `PeerLinks.link` with `expectedEnvironmentId` = the id discovery
  saw, so the code is only spent on that environment), `.collect {requestId}` (`access:write`,
  the asking session only).
- **Link-back under an approval:** B's link-back route admits a link session below full access
  only for an approved request's allowance whose environment id and source address match the
  link-back request, at no more than the approved access; the allowance is spent once used and
  lapses after twice the request TTL.
- **Design: polling, not a callback.** B never connects to A and A exposes no new route; only the
  holder of the 256-bit poll token can collect the code, once.
- **Limits:** off by default (`<home>/access-requests.json`); Linked environments must be on;
  sources limited to loopback, private LAN (`10/8`, `172.16/12`, `192.168/16`, `169.254/16`,
  `fc00::/7`, `fe80::/10`) and Tailscale (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`); 5 requests per
  source address per 10 minutes; at most 5 waiting; each expires after 5 minutes (the minted code
  has the same TTL); labels and ids are trimmed to 80 characters. Turning the setting off denies
  what is waiting. Never auto-approved.
- **App:** a prompt over the window for the oldest waiting request (label and id *as claimed*,
  source address and Tailscale node name, then one checkbox per part asked — "Show this machine in
  its app", "Let its agents use this machine", "Let agents here use it" — each with an access
  picker starting at, and never above, what was asked; Approve / Deny), and Settings → Sharing &
  access → *Allow access requests* with the same list. *Request access…* on a found Kiln that
  takes requests opens a form with "Show it in this app", "Agents here can use it" and "Its agents
  can use this machine" (the last needs the link this way, asked now or already there), each with
  an access.

#### Remote worktree tasks (LINK2)

T3 refuses `delegate_task {isolation:"worktree", target:{environmentId}}`
(`RemoteDelegation.ts:294-303`, quoted in §3.7). Its workaround, `t3_thread_launch` with
`environmentId` and a worktree `workspaceStrategy`, starts a top-level thread there that is not a
task here: no `delegated_task.remote.request`, so no follower, no subagent card and no wake.
Kiln runs the task in a worktree of its own when the other machine is a Kiln:

- **Capability.** A Kiln's descriptor advertises `capabilities.kilnRemoteWorktreeTasks: true`
  (dropped with `ServerOptions::kiln_peer_extensions = false`, the tests' T3 stand-in). The parent
  reads it from the peer's descriptor (`PeerLinks::resolve`) before launching.
- **Wire.** The forwarded `t3_thread_launch` is T3's (§3.7 step 4) plus the Kiln-only field
  `kilnIsolation: "worktree"`. Kiln's validator accepts that one extra argument on
  `t3_thread_launch` without listing it in `tools/list`; any other value is `-32602`. A real T3's
  strict argument validation would refuse it as an unknown argument, which is why it is only sent
  to a peer with the flag.
- **There.** Without a `workspaceStrategy`, `kilnIsolation:"worktree"` becomes
  `{type:"worktree", baseRef:"<primary remote>/<its default branch>", startFromOrigin:true}`
  (default branch: `refs/remotes/<remote>/HEAD`, else `main`/`master` there), so the worktree
  branches from a freshly fetched default branch on a new `kiln/…` branch, as `t3_thread_launch`
  would by hand. A project with no remote branches from its checkout's `HEAD`. Everything a local
  worktree thread gets follows: the worktree under that machine's `<home>/worktrees` and setup
  scripts. The parent's local commits are **not** there: the task starts from the remote's origin,
  so push first if the task needs them. A caller-chosen base is not offered (deferred).
- **Here.** Nothing else changes: the task is recorded with `remoteChild`, followed, listed by
  `task_status`, shown as a subagent card, completes and wakes the parent exactly once, and
  `task_cancel` stops the thread there. `target.projectId` resolves as before.
- **No flag** (T3, older Kiln): refused before anything starts, `invalid_request`: "<label> does
  not support tasks in a worktree of their own (it is a T3 Code server or an older Kiln), so a task
  there runs in that project's checkout. Omit isolation, or use t3_thread_launch with
  environmentId (<id>) and a worktree workspaceStrategy (that thread is not a task: its completion
  will not wake you)." An unreachable peer fails as the forwarded call would.
- **Cleanup.** As for a local delegated worktree task: nothing removes the worktree when the task
  finishes, settles or is cancelled (T3 leaves it to storage cleanup, orchestration.md §5.2;
  Kiln has no storage-cleanup pass yet). It stays on the other machine for review or handoff.
- **Power.** A linked agent may already launch a worktree thread there with `workspaceStrategy`;
  `kilnIsolation` only lets the other side pick the base, so it adds no reach.

#### Threat model (access requests and link-back)

| Threat | Mitigation |
| ------ | ---------- |
| Anyone on the internet spams prompts or probes for machines | Off by default; only loopback/LAN/tailnet sources; per-address rate limit; at most 5 waiting; the GET reveals only "Kiln, accepting or not". |
| A web page in the user's browser POSTs a request (CSRF to `localhost`/LAN) | Any `Origin` header is refused; the request is JSON and still needs the user's approval. |
| A requester lies about its label or environment id | The prompt labels them as claimed and shows the source address and Tailscale node name (the network's word); the user picks the access; nothing is approved automatically. |
| Someone else collects the pairing code | The code is only returned to the holder of the poll token, once, and expires with the request. On plain-http LAN it travels unencrypted (as T3's pairing does): prefer Tailscale; A can only link over http to loopback or tailnet addresses anyway (`peerOrigin`). |
| An approved request links the wrong machine on A's side | A links with `expectedEnvironmentId` = the id it discovered, so the code is only used against an address that answers as that environment. |
| A compromised link uses link-back to plant a link on B | Only full-access links (which already control B) may ask; B never replaces an existing link; B probes the address and requires the claimed environment id; the new link is listed in B's Settings and can be forgotten. |
| Link-back leaves a usable code on A | A revokes the minted code after B answers, used or not. |
| A requester gains more than the user here meant | Every part is listed separately and can be unticked or lowered; nothing beyond what was asked is granted; the answering session must hold what it hands out. A client pairing below full access carries no settings or access scopes. |
| Someone else collects the client pairing on A | It never appears in the snapshot; only the session that sent the request can collect it, once; it expires with the request. |
| A different link session uses an approved link-back allowance | The allowance is bound to the request's environment id and source address, spent once, capped at the approved access, and lapses with the request; B still probes the address for that environment id. Anything else below full access is refused as before. |
| Toggles in the app link machines nobody asked for | Direct linking needs a click on that row and this app's own `access:write` sessions on both machines (T3's `linkBackOffer` rule); turning off asks first. |
| A huge or malformed request | Fields are length-limited and parsed strictly; failures are `400`. |

---

### 3.12 Kiln-only extension: Terminal threads

**None of this is T3 wire** (`kiln-protocol/src/terminal_thread.rs` has the types). A Terminal thread runs the provider's own CLI
in its reserved terminal `agent`. To a T3 client it is an ordinary thread that refuses messages, rewinding and another model.

- **Capability.** A Kiln that can run a CLI advertises `capabilities.kilnTerminalThreads: {drivers: [..], except?: [instance ids]}`.
- **RPCs**, whose errors are `KilnTerminalThreadError {message}`:
  - `kiln.terminalThreads.launch`: as `orchestration.launchThread`, with an optional `initialMessage`; answers
    `{threadId, resumed, startError?}` once the CLI was started. It goes on when the client leaves. The same `commandId` again waits
    for it and starts nothing: `resumed: true`, with the `startError` if the CLI did not start.
  - `kiln.terminalThreads.surface`: `{threadId}` to `{surface: "chat" | "terminal"}`. No T3 record says what a thread runs in.
  - `kiln.terminalThreads.resume`: starts a CLI that ended again, in its last conversation; answers `{alreadyRunning}`.
- **Requests.** One that only the terminal can answer has `responseCapability: {type: "not_resumable", reason}`. For an approval, T3
  web shows our reason, with its own "Provider process is gone. …" under it and no buttons. For a question it shows **no reason**:
  the options are greyed and the button says "Submitting…" for as long as it waits.

---

## 4. Delegation lifecycle in orchestration

**Relationship.** A delegated child is a separate thread. Its parent is recorded through:

- `parentThreadId` and `relationshipToParent: "subagent"` on the child thread;
- a **subagent row** in the parent: `OrchestrationV2Subagent` with `id` (the taskId, a NodeId),
  `origin: "app_owned"`, `runId` (the parent run that spawned it), `childThreadId` or
  `remoteChild`, `status`, `result`, `completionWake`, and
  `completionDelivery { state: pending|claimed|delivered|acknowledged|disposed, observedByRunId }`.

A delegated child never appears in thread lists (`isListedThreadLineage` is false for `relationshipToParent: "subagent"`); it is shown inside its parent. Details and citations: `orchestration.md` §1.4a.

The child runs with the parent's modes or narrower. A child is itself a thread caller with
`subagent: true` and may delegate further.

**Commands:**

- `delegated_task.request`
- `delegated_task.wake-policy`
- `delegated_task.completion-delivery.acknowledge` / `.dispose`
- `delegated_task.remote.request` / `.remote.complete` / `.remote.stop`
- `subagent.stop`

**Work state** (`OrchestratorMcpService.ts:1912-1985`) combines the child's runs and its own
children:

- `working`: the child's latest run is not terminal.
- `waiting_for_children`: the child's turn finished, but its own delegated, background or child
  work is still live (`delegatedTaskAwaitsWork`). This is "a finished turn with live child work
  is not done".
- `result_available`: terminal, and nothing left pending.

`status` is `starting` until the provider actually starts the turn.

**How the parent wakes** (`apps/server/src/orchestration-v2/Orchestrator.ts`,
`ProviderContinuationService.ts`):

1. **The child reaches terminal / `result_available`.** `planDelegatedCompletionDelivery`
   (`Orchestrator.ts:15236-15420`) decides what to do:
   - The result was already acknowledged, delivered or disposed: nothing.
   - The parent is archived or deleted: dispose.
   - `completionWake == "settled_only"` and the parent run is still live: nothing, because the
     blocking `mode:"wait"` call delivers it.
   - Otherwise the task is **claimed** into the parent run's `delegatedCompletion` cohort
     `{ disposition:"open", nextGeneration, delivery: { generation, messageId, taskIds } }`.
     Siblings finishing together join the same queued wake message.
2. **The wake is offered** through `offerDelegatedCompletionDelivery` (`Orchestrator.ts:2162-2220`),
   which calls `continuationRequests.offer({ threadId, providerThreadId, delivery: "message_text", delegatedCompletion: {parentRunId, generation, messageId} })`.
3. **`ProviderContinuationService` dispatches a synthetic user message** into the parent thread
   (`ProviderContinuationService.ts:163-190`):

   ```
   message.dispatch {
     messageId: delivery.messageId,
     text: "Delegated task <id> reached a terminal state. Use task_status with taskId <id> to read the result.",
     dispatchMode: { type: "queue_after_active" },
     createdBy: "agent", creationSource: "server",
     delegatedCompletion: { parentRunId, generation, taskIds }
   }
   ```

   - `queue_after_active` starts a **new parent run** when the parent is idle, or queues it after
     the active run.
   - Some providers take it as a steer through a mailbox (`isUndeliveredMailboxSteer`).
     **UNVERIFIED** which ones.
4. **The orchestrator rewrites the text** with the results inline
   (`delegatedCompletionWakeDetail`, `Orchestrator.ts:971-994`), up to 16 KB in total:

   ```
   Delegated task <id> (<title>) in child thread <childId> [completed]:
   <result>
   ```

   A result that does not fit is replaced by the "Use task_status…" line.

   That text is the **message's** text only, which is what the provider gets. The run's turn item
   is not a `user_message`: `notificationTurnItem` (`provider-core/src/server/notification.ts`)
   swaps it for a `notification` item (same id, ordinal and times; no `messageId`, `text`,
   `createdBy`, `creationSource`), so clients show one line, not the report:

   - `source`: `{kind: "delegated_task", taskIds, childThreadId?}`, where `childThreadId` is set
     only for a single task.
   - `outcome`: `failed` if any task failed, else `cancelled` if any was cancelled or interrupted,
     else `completed` if all completed, else `unknown`.
   - `summary`: for one task, `Delegated task "<label>" finished|failed|stopped`. For several,
     `<n> delegated tasks <verb>: <label>, <label>`, where `<n>` reads `2 of 3` when the parent
     run delegated more app-owned tasks than this wake carries. `<label>` is the title (trimmed),
     falling back to the prompt, then cut to the first line and 80 UTF-16 units (`…`).

   Kiln: `kiln_domain::completion_notification`, applied in `build::user_turn_item`. The fixture
   `kiln-protocol/tests/fixtures/delegated_completion_notice.json` was generated by running T3's
   function.
5. **Acknowledgement.** When the parent reads the result via `task_status` or `t3_thread_read`
   on the child, `delegated_task.completion-delivery.acknowledge` stops redelivery. When the wake
   run ends, the cohort's tasks become `delivered` (`finalizeDelegatedCompletionDelivery`,
   `Orchestrator.ts:15975-16040`: `pending` only for a `cancelled` wake). A wake that **failed**
   (e.g. on a usage limit) was still handed to the provider and is never offered again;
   re-offering it starts a run that fails the same way, in a loop (ORC5). Kiln
   (`kiln_domain::wake_settled`): completed or failed → `delivered`; interrupted or cancelled →
   `pending` and offered in a fresh wake (T3 disposes an interrupted wake's tasks on the stop path
   instead). Settling is idempotent, so a restart's replay never wakes a delivered result twice.
6. **Stopping the parent** stops its delegated children. Archiving requires them to be finished
   or cancelled (`docs/user/subagents.md:16-18`).

Remote tasks follow the same path from step 1, triggered by `delegated_task.remote.complete`
from the follower (§3.7).

Related: `McpProviderSessionConfig.hasPendingWake` (`packages/provider-core/src/server/mcpSession.ts:32-33`)
lets an adapter know that a wake is coming, so it does not end the session early.

---

## 5. Recommended minimal Rust implementation

### 5.1 MCP server crate

**Decision (MCP1): hand-rolled, not `rmcp`.** `crates/kiln-mcp` implements the JSON-RPC subset
itself (about 450 lines in `server.rs`). Every request needs its own headers, caller context and
upstream's exact status codes and error bodies, which an SDK service would hide; the Effect
`McpServer` behaviour is the contract. The rest of this section is the original (superseded)
`rmcp` plan, kept for the requirements list.

**Original recommendation: `rmcp`** (official `modelcontextprotocol/rust-sdk`). Use its Streamable HTTP
server (`transport::streamable_http_server::StreamableHttpService` + `LocalSessionManager`)
mounted at `/mcp` in the axum app the tokio server already runs. The feature names (`server`,
`transport-streamable-http-server`, `macros`) and the current version are **UNVERIFIED**; pin
whatever is current and check the features against docs.rs.

Requirements that must match T3, whichever library is used:

- `2025-06-18` stateful sessions (`Mcp-Session-Id`), with `DELETE` support.
- `202` for notifications.
- Accept JSON or single-message SSE answers.
- Reject a browser `Origin` with `403`.
- **Auth as an axum middleware layer** before the MCP service. It resolves:
  1. a per-thread provider token (in-memory sha256 map, 24 h idle);
  2. an OAuth session token.

  It then puts an `InvocationScope` into request extensions.
- **Read `T3-Mode-Limit` and `T3-Sender-Thread` per request,** not per session: one peer
  session carries calls for many agents. In rmcp, tool handlers can reach the `http::request::Parts`
  through `RequestContext.extensions` (**UNVERIFIED**; if they cannot, use a hand-rolled
  transport).
- **Tool results:** `structuredContent` = encoded result, and `content[0].text` =
  `JSON.stringify(result)`. Failures: `isError: true` with text
  `{"_tag":"OrchestratorMcpFailure","code":…,"message":…}`. Peers parse the **text**, not
  `structuredContent`.
- **Input schemas:** compact JSON Schema with top-level `type:"object"`, never a bare `anyOf`
  (`worktree/tools.ts:36-40`). Generate them with `schemars` from serde structs that use
  `#[serde(rename_all="camelCase")]` and optional fields. Accept union inputs that may arrive as
  JSON strings (`target`, `schedule`).
- **Fallback:** if rmcp's session or header access gets in the way, a hand-rolled JSON-RPC
  handler is small. It needs `initialize`, `notifications/initialized`, `tools/list`,
  `tools/call` and `ping`, answering JSON, plus a session map. This is likely under 500 lines
  using `rmcp::model` types only.

**Peer client:** reuse `rmcp`'s client transport, or (simpler and exactly like T3) a
`reqwest`-based `PeerMcpClient` that POSTs `initialize` once per (env, url), caches the session
id, retries once on `404`, and parses JSON or SSE `data:` lines.


**MCP2 notes (delegation as built).**

- Domain (`kiln-domain::delegation`): `delegated_task.request` is decided against the *parent*
  (pass the target provider's `Caps`); it emits the child thread, the parent's node, subagent row
  and turn item, and the child's first run in one plan. The server then calls `child_settled`
  after each commit on a delegated child (queues the wake, 16 KB inline), `wake_settled` after a
  parent run ends (wake run completed -> `delivered`; interrupted -> offered again), and decides
  `completion-delivery.acknowledge|dispose` / `wake-policy` on the parent. `task_cancel` = dispose
  + `thread.stop` on the child (+ cancel its queued runs). Not modelled: context transfers, remote
  tasks.
- **Follow-ups (ORC2, `recordSubagentFollowup`).** After deciding a `message.dispatch` on a
  delegated child, the server (holding the parent's lock, then the child's) runs
  `kiln_domain::subagent_follow_up` and commits its events with the message. When the message
  starts a run or attempt, comes from the parent / a user / a wake (`mayStartSubagentFollowup`),
  and the original task already has its result: a wake adopts the child's latest open follow-up;
  otherwise a new task `delegated_task_node(commandId)` is recorded on the parent's
  `followUpOwnerRun` (latest active run, else the last that ran) with node, subagent row and turn
  item, `completionWake: always`, delivery `pending`, and the child run gets `delegatedTaskId`; a
  `stopped` cohort on the owner reopens (`reopenedAfterStop`). A run the child queues for itself
  (or a restart continuation) inherits `delegatedTaskId` (`continuedTaskId`, `build::new_run`).
  Each task settles from its own runs (`task_view` = `delegatedTaskRuns`; the original sees the
  whole child), so `child_settled`, `task_status` and `task_cancel` work on a follow-up id. In a
  follow-up's view a run that ended before it started (the provider never launched) still settles
  the task when it is the view's first run, as T3's `delegatedTaskResultRun` keeps it; the whole
  child's `ordinal === 1` rule alone left such a follow-up Working forever (TASK1).
  `t3_thread_send` returns the run's `delegatedTaskId` as `taskId`, omitted when absent (as T3).
- `T3Api` (`kiln-mcp`): the wait loop lives in the tool layer (`delegate.rs`), so an implementation
  only provides `delegate_task`, `task_status` (read + acknowledge), `task_wait`,
  `task_wake_always`, `task_cancel`.
- Thread-only tools (`delegate_task`, `task_*`, `create_threads`, `t3_worktree_*`) are hidden from
  OAuth clients, so `tools/list` against a stock `t3 serve` omits them. `definitions.json` was
  captured from a copy of the app bundle patched to show every tool (recipe in
  `crates/kiln-mcp/tests/oracle.rs`); `t3_worktree_status`'s input schema is
  `{type:"object",additionalProperties:false}`.
- Argument violations use Effect Schema's wording (`Missing key`, `Expected "a" | "b"`,
  `at ["x"][0]`), verified by the oracle test; optional fields add ` | null` to type errors.

### 5.2 Build order

1. **Injected-agent plumbing.**
   - `McpSessionRegistry`: issue tokens and write the provider config (Claude `mcpServers["t3-code"]`
     `type:"http"` with an Authorization header; Codex `http_headers`).
   - `/mcp` with auth middleware.
   - The access-wrapper enum (`Reads | ReadsAsCaller | ActsAsCaller | Writes | WritesThreads | StartsThreads | WritesEnvironment`)
     applied in one place, around dispatch, so no tool can skip it.
2. **Read tools:** `orchestrator_capabilities`, `t3_thread_list`, `t3_thread_read`,
   `t3_project_list`, `t3_project_read`, `t3_worktree_status`, `t3_worktree_list`.
3. **Thread control:** `t3_thread_launch`, `t3_thread_send`, `t3_thread_wait` (30 s default,
   45 s cap, `next` hint), `t3_thread_interrupt`, `create_threads`, `t3_thread_organize`.
4. **Delegation:**
   - `delegate_task` (async first, then `wait`), `task_status`, `task_cancel`.
   - The subagent row with `completionWake` and `completionDelivery`.
   - The **wake**: on a child terminal, enqueue a server-created user message
     `queue_after_active` into the parent with the inline result, plus acknowledge on read.
   - Then `isolation:"worktree"` (resolve the parent `HEAD`, new worktree from it).
5. **OAuth for outside clients.**
   - Well-known metadata, `/oauth/mcp/{register,authorize,approval,decision,token,revoke}`, PKCE
     S256, stateless signed `client_id`.
   - Pairing-code decisions.
   - 30-day sessions with the access→scope mapping, the `T3-Mode-Limit` narrowing, and the
     managed ceiling.
6. **Peer links.**
   - The `PeerLinks` store (SQLite row plus keychain or secret file for the token): link,
     resolve, unlink with revoke, `recordExpiry`.
   - Descriptor capabilities `peerLinks`, `mcpModeLimitHeader`, `linkFence` and
     `linkThreadStream`. Upstream refuses to link to a peer that lacks `mcpModeLimitHeader` and
     `linkFence`, so Kiln must advertise them.
   - `environmentId` routing in the dispatcher, with `fwd:` request-id scoping, and
     `t3_environment_links`, `t3_environment_unlink`.
   - Server side: peer-link sessions (`software_id == "t3code-peer-link"`), renew-on-use with
     `T3-Link-Expires-At`, and `linkOrigin` stamping and fencing.
   - Then remote `delegate_task` (forward `t3_thread_launch` with `delegatedFrom`, follower task
     looping `t3_thread_wait untilDelegatedWorkSettled`, `delegated_task.remote.complete` into
     the same wake path).
   - Then `t3_environment_link` cards and `peerLinks.answerRequest`.
   - Then the `/api/links/thread/*` relay.
7. **Later:** scheduled tasks, PR and issue tools, preview, device and html tools, `tool_search`
   and `tool_call` deferral, MCP events, and elicitation.

### 5.3 Compatibility checklist

- [ ] Header names are lower-case on the wire: `t3-mode-limit`, `t3-sender-thread`,
      `t3-link-expires-at`, `t3-tool-exposure`.
- [ ] Error bodies:
  - [ ] `401 {"error":"invalid_mcp_credential"}` with `WWW-Authenticate`.
  - [ ] `400 {"error":"invalid_mode_limit"}`.
  - [ ] `403 {"error":"linked_environments_off"}`.
- [ ] `OrchestratorMcpFailure.code` values exactly as in §2.1.
- [ ] Waits never exceed 45 s per call.
- [ ] Idempotency: `clientRequestId` scoped per caller namespace. Command ids are derived
      stably from it (`stableCommandId`).
- [ ] Thread links: `t3-thread://v2/<env>/<thread>` in Markdown form.
- [ ] Wire shapes in camelCase, from the schemas in `packages/contracts/src/orchestratorMcp.ts`.
      Optional fields are **omitted**, not `null`, unless the schema says `NullOr`.

**PEER1 notes (peer links as built).**

- **Receiving.** `kiln-server/src/oauth/` serves `/.well-known/oauth-*`, `/oauth/mcp/{register,authorize,
  approval,decision,token,revoke}` and a minimal `/connect-agent` page. Literal replies were captured
  from `t3 serve` 0.1.13 and are asserted in `tests/oauth.rs`: token and revoke take **form** bodies
  (JSON gets `415 Unsupported content-type: application/json`), register/decision take JSON, redirects
  are `302`, decision problems are `400 {"_tag":"AuthMcpApprovalError","message"}`. `client_id` is
  `base64url({"v":1,"n":name,"r":[uris],"p":1?}).<hmac>`.
- **Sessions.** `mcp-client` sessions (30 days) live in `auth.sqlite` (`sessions.runtime_mode_ceiling`,
  `peer_link`); token claims carry `rtc` (access) and `plk:1`. A peer link's token has no deadline of
  its own: the row does, and every use moves it back to 30 days when a day short (`T3-Link-Expires-At`).
  Such sessions are refused by the HTTP API and the WebSocket.
- **Link codes.** A plain pairing code (standard scopes) links at any level its scopes cover. `POST
  /api/auth/pairing-token {access, purpose:"peer-link"}` or `kiln-server environment link-code` mints a
  code bound to one level (subject `mcp-approval:peer-link:<access>`); `{access}` alone mints an app
  approval code `AUTO-…`, which may never link. Real `t3 environment link` accepts our codes.
- **Fencing.** `CallerContext.link_origin()` is the stamp for threads a link starts; `kiln_mcp::fence`
  has `assert_same_link` / `assert_not_linked`. `OrchestratorApi` stamps `thread.create`, checks
  `thread_send`, and gives provider tokens the thread's `linkOrigin`. Any new tool that changes a
  thread or the environment must call these (or use `Access::WritesEnvironment`).
- **Linking.** `kiln-server/src/peer/`: `PeerLinks` (probe, register→decision→token, list, unlink with
  revoke, resolve), `LinkStore` (`peer-links.sqlite` + `secrets/peer-link-<hex>`, mode 0600),
  `PeerMcpClient` (a `kiln_mcp::PeerForwarder`), `PeerThreadRelay` (`peerLinks.subscribeThread`,
  `.threadHistoryPage`, `.threadItem`) and the `peerLinks.{list,names,link,unlink}` RPCs. Forwarding
  rules live in `kiln-mcp/src/forward.rs`. https peers work through
  `reqwest`'s `rustls` feature (enabled on kiln-server only); plain http is for loopback and tailnet hosts.
- **Review follow-ups not done:** `T3-Sender-Thread` is parsed into `ClientCaller.sender_thread` but the
  orchestrator does not yet credit the sending thread; `linkedEnvironmentsEnabled` is a
  `ServerOptions` flag (default on), not a persisted setting.
- **Not built after PEER1** (see the PEER2 notes for what has since landed): the
  `t3_environment_link` card and `peerLinks.answerRequest`.
- **Oracle tests** (`tests/oracle_peers.rs`, `#[ignore]`) run both directions against `t3 serve`. They
  found one wire bug of ours: `t3_project_list` omitted the required `deletedAt`. A forwarded answer
  must fit the tool's `outputSchema` or the linking T3 refuses it; `tests/peers.rs` validates ours.

**PEER2 notes (remote delegation, pairing, app).**

- **Remote `delegate_task`.** `kiln_mcp::delegate::check_remote_target` applies the forwarding
  rules (links on, `assert_not_linked`, no `isolation:"worktree"`); the server does the rest in
  `kiln-server/src/peer/remote_delegation.rs` (`RemoteDelegation`). It picks instance/model (inherit,
  or `target.driverKind` via the peer's `orchestrator_capabilities`), the project (named, the
  parent's own id there, or the peer's only project; **no repository-identity matching**), then
  forwards `t3_thread_launch` with `delegatedFrom` and `clientRequestId: delegate:<thread>:<key>`.
  Inherited provider options travel only between full-access ends. It records the task with
  `kiln_domain::remote_request` (`delegated_task.remote.request`, driver `remote`, `childThreadId`
  null, `remoteChild {environmentId, threadId, label, title, runId}`), and starts a follower.
- **Follower.** One tokio task per open task: loops forwarded `t3_thread_wait {timeoutMs: 45000,
  untilDelegatedWorkSettled: true}`, backing off 2 s → 5 min while the peer is unreachable. A
  terminal run's answer is the last `assistant_message` of that run (`t3_thread_read`, newest page
  first, then earlier ones; a failed run prefers its `error` item from the activity view). It ends
  the task with `kiln_domain::remote_complete`, which shares `record_result` with `child_settled`, so
  the wake is exactly a local child's. Final refusals (`capability_denied`, `thread_not_found`,
  `run_not_found`, unknown link) fail the task. All state is the stored `Subagent`: `Store::
  open_remote_tasks` + `RemoteDelegation::resume` follow open tasks again after a restart; followers
  stop with the server's shutdown signal.
- **`task_status` / `task_cancel`.** `read_task` builds a remote task's JSON from the row alone
  (`remoteChild` instead of `childThreadId`; fits `delegate_task`'s `outputSchema`). Cancel disposes
  the delivery (so no wake), forwards `t3_thread_interrupt {stop:true}`, and ends the task as
  `cancelled`. A remote task's `link` names the machine it runs on
  (`t3-thread://v2/<remoteChild.environmentId>/<threadId>`, T3's
  `formatThreadLink(task.remoteChild, …)`, `OrchestratorMcpService.ts:2270`), never this one.
  **Not built:** the stop owed to a peer that was unreachable (`stoppedThere`, `stopCount`; a
  failed stop is only logged).
- **Follow-ups to a finished remote task (TASK1, `RemoteDelegation.followUp`, `467-556`).** A
  forwarded `t3_thread_send` runs `T3Api::thread_sent_there` afterwards (T3's
  `McpToolAccess.afterForwarding`, `handlers.ts:177-194`). When the caller is a thread, the
  delivery is `started` or `queued`, and a task of the caller's names that thread there and has a
  result, `RemoteDelegation::follow_up` records `delegated_task.remote.request` with command id
  `command:remote-followup:<parent>:<environment>:<messageId>` (a retried send records once), the
  finished task's title, driver, instance and model, `remoteChild {environmentId, threadId, label,
  runId: sent.runId}`, `completionWake: always`, follows it, and returns the reply with `taskId`.
  The domain binds it to `followUpOwnerRun` (the parent's latest active run, else the last that
  ran) instead of requiring an active run (`Orchestrator.ts:10705-10716`). A record that fails
  answers `orchestration_error` with T3's "The message was sent, but its task was not recorded; …".
- **`t3_thread_interrupt`** was missing from our MCP server (it is in the reference source, not in
  the 0.1.13 oracle, so the oracle tests skip it). Definition from `orchestratorMcp.ts`; the handler
  checks target modes and the link fence like `t3_thread_send`; `stop` dispatches `thread.stop`.
- **Local children inherit `linkOrigin`**: `child_thread` clones the parent thread, so the child (and
  its agent's token) stays in the link; a test pins it. `delegatedFrom` is cleared on children.
- **History.** Threads are always sent whole in the first snapshot (`hasMoreHistory` is never set),
  so `/api/links/thread/history` answers any cursor with the empty last page instead of a 500. Real
  paging needs a bounded snapshot first.
- **Pairing through a link.** `POST /api/peer-link/client-pairing` (link session, full access only,
  no `Origin`) mints a 3-minute standard-scope credential for the client (scopes ∩ standard) or, with
  `link:{access}`, a link code. `peerLinks.pairClient` / `.pairLink` (`access:write`) ask over the
  link and answer `credential` or `unsupported {link_access|version|refused|unreachable}`. The
  descriptor advertises `linkClientPairing` and `linkPairingForLink`. Missing: the managed-policy
  `maxRuntimeMode` check (we have no managed policy) and the client's own name (fixed "T3 Code client").
- **App.** Settings → "Linked environments" (`crates/kiln-app/src/ui/settings.rs`): rows with status
  dot, access, last error and Unlink; a form (link URL or host, code, access level) → `peerLinks.link`.
  View-model in `model/links.rs`; backend maps to `peerLinks.list/link/unlink` on this computer's server.
  **Not built:** opening relayed linked threads (read-only) from the sidebar: there is no list of a
  peer's threads to show, and the natural entry (a remote task card) needs the transcript to render
  `remoteChild` tasks and a `peerLinks.subscribeThread` consumer in `kiln-client`.
- **Tests.** `kiln-domain/tests/remote_delegation.rs`; `kiln-server/tests/remote_delegation.rs` (two
  in-process servers: wake with result, wait mode, cancel, restart, refusals, link-origin
  inheritance, output schemas); `peers.rs` (history route, pairing); `oracle_peers.rs` (ignored):
  our agent delegates to a real `t3 serve` (`T3_ORACLE_RUN_AGENT=1` also runs a real one-word task
  on `claude-haiku-5-5` and checks our task completes with its reply).
- **Cross-machine smoke** (macOS ↔ `office-yoga`, tailnet): `kiln-server` built on Linux from the
  branch; `kiln-server --home H serve --host <tailnet-ip> --port 3795` there, `environment link-code
  --access auto --base-url http://<tailnet-ip>:3795` printed a code, `kiln-server environment link
  http://<tailnet-ip>:3795 --pairing-code <code> --access auto` on the Mac linked, `environment list`
  showed `Reachable`, and the link token got `403 not_a_full_access_link` from the pairing route and
  `404 thread_not_found` from the history route across the network. No agent CLI was installed, so
  no thread ran there; the delegate flow is covered by the in-process and oracle tests.

**SV5 notes (peer-link review fixes).**

- **`peerLinks.pairLink` scopes.** `clientRpcRequiredScopes` (`clientRpcPermissions.ts:133-136`)
  requires `[access:write, ...mcpClientScopes(input.access)]`: handing out access takes holding it.
  The handler calls `RpcContext::require_scopes(input.access.scopes())` and fails with the same
  `EnvironmentAuthorizationError` as the method-level check (`requiredPermission` names the first
  missing scope). `require_scopes` is the hook for any payload-dependent rule.
- **Other payload-dependent rules.** In `clientRpcPermissions.ts` the rest (`git.preparePullRequestThread`,
  `git.runStackedAction`, `guestShare.create`, `server.checkSecretSource`) name methods this server does
  not have yet: add them with `require_scopes` when the methods land. `RpcAuthorization.ts` adds more,
  **not built**: `projects.mutate` with `scripts` also needs `settings:write`
  (`requiredScopesForProjectMutation`), a `/logout` prompt (`message.dispatch`, `launchThread`'s
  `initialMessage`, `queued-run.edit`, `delegated_task.request`) also needs `providers:manage`,
  `server.updateSettings` (by patch key), `secrets.answerRequest` with a reference answer, and
  `assets.createUrl` / `server.retryResourceTelemetry`.
- **Restart replay.** `settle_delegations_after_restart` also visits the parents of remote tasks that
  have a result but are not `delivered`/`disposed` (`Store::threads_with_finished_remote_tasks`), so a
  wake that ended as the process died is marked delivered without a second wake.
- **Deferred: `peerLinks.answerRequest`** (`rpc.ts:612`). It is the answer half of the agent-initiated
  link card (§3.4), which needs the missing half first: the `t3_environment_link` MCP tool, a
  `link_request.record` command and `link_request` turn item (card id
  `turn-item:link-request:<thread>:<namespace>:<clientRequestId>`), the answer outcomes (`link` →
  `PeerLinks.link`, `use-existing`, `decline`; errors `PeerLinkRequestError` `load_failed | not_found |
  already_answered | record_failed`), and the `background_task` wake with the outcome summary
  (`PeerLinkRequests.ts`, ~500 lines). Not a small addition, so it is built as one ticket.
