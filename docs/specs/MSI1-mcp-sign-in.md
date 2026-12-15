# MSI1: Sign in to MCP servers from a thread

Crates: `kiln-protocol`, `kiln-providers`, `kiln-server`, `kiln-client`, `kiln-app`.
Slices: MSI1 (Claude, server side), MSI2 (the sign-in card), MSI3 (Codex).
Wire-compatible with T3: the T3 mobile app and real T3 servers must work with these RPCs and items.

## Problem

An MCP server that needs OAuth is unusable in Kiln for the whole session. The only workaround is to
sign in from a terminal `claude` session, then start a new thread. Kiln does not read MCP server
status, offer a sign-in or reconnect a server.

## How T3 does it (reference: `/Users/matthew/Projects/reference/t3code`)

The agent keeps its own credential. T3 asks the **live provider session** to run the OAuth flow
and shows the result in the thread.

1. **Detect.** The Claude CLI reports each server's status (`system/init` `mcp_servers[{name,status}]`
   and the `mcp_server_status` control request). `status == "needs-auth"` becomes a `system_notice`
   turn item carrying `mcpSignIn` (`docs/reference/orchestration.md` §turn items; adapter at
   `apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts:10094`, `:15358`).
2. **Start.** RPC `provider.mcpSignIn.start {threadId, providerThreadId, server}` ->
   `{authorizationUrl: string|null, signedInAt: iso|null}`. Claude: control request
   `{subtype:"mcp_authenticate", serverName}` -> `{requiresUserAction, authUrl}`
   (`ClaudeAdapterV2.ts:2298`, `:16747`). `null` URL means the server needs no sign-in any more.
3. **Complete.** RPC `provider.mcpSignIn.complete {…, callbackUrl}` -> `{signedInAt}`. First check
   `mcp_server_status`: if the server is already `connected`, the CLI's own localhost callback
   finished it. Otherwise send `{subtype:"mcp_oauth_callback_url", serverName, callbackUrl}`
   (paste fallback for a browser on another machine).
4. **Reconnect** the server in the same live session (`mcp_reconnect` control request), so no new
   thread is needed.
5. Errors are `ProviderMcpSignInError {server, detail}`. Never put URLs, codes or tokens in `detail`.

Contracts: `packages/contracts/src/provider.ts:44-83`. RPC names and auth: `docs/reference/rpc-catalogue.md`
(`provider.mcpSignIn.*`, scope `providers:manage`). Adapter interface: `docs/reference/providers.md:80`.
Notice dedupe and "dismissed" setting: `apps/server/src/mcp/McpSignInNotices.ts`, `dismissedMcpSignIns`.

Out of scope: T3's Labs MCP gateway (T3 holding tokens itself) and Settings -> Tools.

## MSI1: server side, Claude

1. Parse MCP server statuses from `system/init` and `mcp_server_status`; raise one `system_notice`
   with `mcpSignIn` per run and server for `needs-auth`, honouring `dismissedMcpSignIns`.
2. Add optional `mcp_sign_in {start, complete, reconnect}` to the provider trait; implement for Claude
   with the control requests above. Providers without it fail with "This agent can't sign MCP servers in".
3. Serve `provider.mcpSignIn.start` / `.complete` in `kiln-server`, resolving the live session from
   `providerThreadId`. A stopped session gives "The agent session has ended. Send a message, then sign in again."
4. Tests: replay fixtures of the control requests (copy shapes from the TS tests where they exist),
   and a real-T3-oracle frame comparison for the RPC payloads.

### What MSI1 built (for MSI2 and MSI3)

Verified against a real T3 server (`cargo test -p kiln-server --test mcp_sign_in_oracle -- --ignored --nocapture`)
and the installed `claude` 2.1.347 (which has `mcp_status`, `mcp_authenticate`,
`mcp_oauth_callback_url` and `mcp_reconnect`; the TS method `mcpServerStatus` sends `mcp_status`,
and its reply is `{mcpServers: [{name, status, scope?}]}`).

- **Notice item.** A `system_notice` turn item, `status: "completed"`, `title: "MCP server <s> needs a
  sign-in"`, `message: "The <s> MCP server needs a sign-in before Claude can use it."`,
  `mcpSignIn: {"server": "<s>"}` (no `requested`, no `level`). Id derives from
  `mcp-sign-in:<providerTurnId>:<server>`. One per Claude session and server until the server reports
  `connected`. It belongs to the turn that was running (or the next one to start) when the status
  was seen. The wire type `McpSignIn` in `kiln-protocol` still has no `requested` field (T3's
  gateway-only `requested: true`).
- **`provider.mcpSignIn.start`** `{threadId, providerThreadId, server}` ->
  `{authorizationUrl: string|null, signedInAt: iso|null}`. `signedInAt` is set only when
  `authorizationUrl` is null. Take `providerThreadId` from the thread's `providerThreads[]` (the
  item's own `providerThreadId` is null in Kiln, so the client picks the thread's active provider
  thread: `thread.activeProviderThreadId`).
- **`provider.mcpSignIn.complete`** `{…same, callbackUrl}` -> `{signedInAt: iso}`. `callbackUrl` may
  omit `http://`. Succeeds at once if the CLI's own localhost page already connected the server.
- **Errors** are the typed failure `{_tag: "ProviderMcpSignInError", server, detail}` (at
  `cause[0].error` in the exit). Details the UI can show verbatim: "The agent session has ended.
  Send a message, then sign in again." (known thread, no live session: the thread was idle long
  enough to be released or the server restarted), "This agent can't sign MCP servers in from T3
  Code." (T3's wording, not the shorter one above), "That isn't an address. Paste the whole address
  from your browser.", "Claude didn't accept that address. …", "Signed in, but <s> didn't reconnect.
  Restart the agent session to use it.", and "Couldn't start|finish the sign-in to <s>." (also what an
  unknown thread gets). A blank `server` is a defect, as in T3.
- **Settings.** `dismissedMcpSignIns: string[]` is now in the default server settings. A server in it
  gets no notice; a sign-in that succeeds removes the server from it. There is no RPC to dismiss: the
  client patches it with `server.updateSettings`.
- **Provider trait (MSI3).** Implement `ProviderSession::mcp_sign_in_start/complete/reconnect` and
  return `ProviderError::McpSignIn(detail)` for failures whose text is safe to show
  (`SessionClosed` becomes the "session has ended" detail, `Unsupported` the "can't sign in" one),
  and emit `TurnItemKind::SystemNotice { message, mcp_sign_in }` events for the notice.

Deferred: T3 also raises the notice for a `failed` server its gateway must sign in again; the
gateway is out of scope. No periodic status refresh while idle: statuses are read from `system/init`,
and `mcp_status` once more while a server is `pending`.

## MSI2: the sign-in card

Depends on MSI1. In `kiln-client` and `kiln-app`: render the `system_notice` `mcpSignIn` item as a
"Sign in to <server>" card. Button opens `authorizationUrl` in the browser and shows a dialog with a
"paste the address from your browser" field that calls `complete`. The card settles into a quiet
"Signed in to <server>" row. Follow the UI accessibility rules in `CLAUDE.md` (names, Click action,
verify with `agent-desktop`).

## MSI3: Codex

Done. Codex (app-server) implements the trait methods with `mcpServerStatus/list`,
`mcpServer/oauth/login`, the `mcpServer/oauthLogin/completed` notification and
`config/mcpServer/reload`; the notice comes from `mcpServer/startupStatus/updated`. The exact
methods, shapes and rules are in `docs/reference/providers.md` §Codex MCP sign-in.

Deferred: T3 also raises a "failed to start" notice for servers that fail for other reasons and
for gateway sign-ins; Kiln raises it only for sign-ins. A `thread/resume` of an unloaded thread
before sign-in (T3's `withLoadedThread`) is not needed: Kiln's session keeps its thread loaded.
A sign-in's completion notification that arrives before `start` returns is dropped (T3 has the
same gap; a person takes seconds to approve).
