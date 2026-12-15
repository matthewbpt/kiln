# MCP1: Sign in to MCP servers from a thread

Crates: `kiln-protocol`, `kiln-providers`, `kiln-server`, `kiln-client`, `kiln-app`.
Slices: MCP1 (Claude, server side), MCP2 (the sign-in card), MCP3 (Codex).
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

## MCP1: server side, Claude

1. Parse MCP server statuses from `system/init` and `mcp_server_status`; raise one `system_notice`
   with `mcpSignIn` per run and server for `needs-auth`, honouring `dismissedMcpSignIns`.
2. Add optional `mcp_sign_in {start, complete, reconnect}` to the provider trait; implement for Claude
   with the control requests above. Providers without it fail with "This agent can't sign MCP servers in".
3. Serve `provider.mcpSignIn.start` / `.complete` in `kiln-server`, resolving the live session from
   `providerThreadId`. A stopped session gives "The agent session has ended. Send a message, then sign in again."
4. Tests: replay fixtures of the control requests (copy shapes from the TS tests where they exist),
   and a real-T3-oracle frame comparison for the RPC payloads.

## MCP2: the sign-in card

Depends on MCP1. In `kiln-client` and `kiln-app`: render the `system_notice` `mcpSignIn` item as a
"Sign in to <server>" card. Button opens `authorizationUrl` in the browser and shows a dialog with a
"paste the address from your browser" field that calls `complete`. The card settles into a quiet
"Signed in to <server>" row. Follow the UI accessibility rules in `CLAUDE.md` (names, Click action,
verify with `agent-desktop`).

## MCP3: Codex

Depends on MCP1. Same flow for Codex (app-server): `mcpServerStatus/list`, the login/OAuth request and
`mcpServer/oauthLogin/completed`-style notifications. Research the exact methods in the TS
`CodexAdapterV2.ts` and `docs/reference/providers.md` first; correct the docs where wrong.
