// Builds docs/reference/fixtures/* from T3 Code's own schemas and test fixtures. Every payload is
// encoded with Schema.toCodecJson (the codec RpcSerialization.layerJson and HttpApi use) and decoded
// back, so a fixture that drifts from the contracts fails here instead of in a Rust test.
// Setup: as generate-protocol-schemas.mjs, plus
//   mkdir -p packages/client-runtime/src/state node_modules/@t3tools
//   cp <t3code>/packages/client-runtime/src/state/orchestrationV2TestFixtures.ts packages/client-runtime/src/state/
//   ln -s ../../packages/contracts node_modules/@t3tools/contracts; cp -R <t3code>/packages/shared packages/
//   ln -s ../../packages/shared node_modules/@t3tools/shared
// Usage: node build-protocol-fixtures.mjs <docs/reference/fixtures>
import * as Schema from "effect/Schema";
import * as DateTime from "effect/DateTime";
import * as Redacted from "effect/Redacted";
import * as Exit from "effect/Exit";
import * as Rpc from "effect/rpc/Rpc";
import * as RpcSchema from "effect/rpc/RpcSchema";
import fs from "node:fs";
import path from "node:path";
import * as C from "@t3tools/contracts";
import { DEFAULT_SERVER_SETTINGS } from "@t3tools/contracts/settings";
import * as F from "./packages/client-runtime/src/state/orchestrationV2TestFixtures.ts";

const out = process.argv[2];
fs.mkdirSync(path.join(out, "http"), { recursive: true });
fs.mkdirSync(path.join(out, "ws"), { recursive: true });

/** Encode with the wire codec, then prove the result decodes again. */
const wire = (schema, value) => {
  const codec = Schema.toCodecJson(schema);
  const encoded = JSON.parse(JSON.stringify(Schema.encodeSync(codec)(value)));
  Schema.decodeUnknownSync(codec)(encoded);
  return encoded;
};
/** Decode a hand-written wire value (proves it is accepted), return it unchanged. */
const accepts = (schema, encoded) => {
  Schema.decodeUnknownSync(Schema.toCodecJson(schema))(encoded);
  return encoded;
};
const rpcOf = (tag) => C.WsRpcGroup.requests.get(tag);
const payloadOf = (tag, encoded) => accepts(rpcOf(tag).payloadSchema, encoded);
const chunkValues = (tag, values) => {
  const r = rpcOf(tag);
  const item = RpcSchema.getStreamSchemas(r.successSchema).value.success;
  return values.map((v) => wire(item, v));
};
const exitOf = (tag, exit) => wire(Rpc.exitSchema(rpcOf(tag)), exit);
const write = (rel, value) =>
  fs.writeFileSync(path.join(out, rel), typeof value === "string" ? value : JSON.stringify(value, null, 2) + "\n");

const ENV_ID = C.EnvironmentId.make("7d4f0f8e-2b0c-4b8e-9a51-2f1f3c5d8e01");
const now = DateTime.makeUnsafe("2026-06-20T00:00:00.000Z");

// ---------- HTTP ----------
const descriptor = {
  environmentId: ENV_ID,
  label: "workstation",
  platform: { os: "darwin", arch: "arm64", machine: "laptop" },
  serverVersion: "0.1.13",
  orchestrationProtocolVersion: 2,
  capabilities: { repositoryIdentity: true, connectionProbe: true, attachmentUploads: true },
};
write("http/get-well-known-t3-environment.200.json", wire(C.ExecutionEnvironmentDescriptor, descriptor));

write("http/post-oauth-token.bootstrap-bearer.request.http",
  "POST /oauth/token HTTP/1.1\r\nHost: workstation.tailnet.ts.net\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\n" +
  new URLSearchParams({
    grant_type: C.AuthTokenExchangeGrantType,
    subject_token: "Q8RZ3NWD5KTC",
    subject_token_type: C.AuthEnvironmentBootstrapTokenType,
    requested_token_type: C.AuthAccessTokenType,
    client_label: "iPhone",
    client_device_type: "mobile",
    client_os: "iOS",
  }).toString() + "\n");
accepts(C.AuthTokenExchangeRequest, {
  grant_type: C.AuthTokenExchangeGrantType, subject_token: "Q8RZ3NWD5KTC",
  subject_token_type: C.AuthEnvironmentBootstrapTokenType, requested_token_type: C.AuthAccessTokenType,
  client_label: "iPhone", client_device_type: "mobile", client_os: "iOS",
});
write("http/post-oauth-token.200.bearer.json", wire(C.AuthAccessTokenResult, {
  access_token: "<opaque base64url(payload).base64url(hmac)>",
  issued_token_type: C.AuthAccessTokenType, token_type: "Bearer", expires_in: 2591999,
  scope: C.AuthStandardClientScopes.join(" "),
}));
write("http/post-oauth-token.200.dpop.json", wire(C.AuthAccessTokenResult, {
  access_token: "<opaque base64url(payload).base64url(hmac)>",
  issued_token_type: C.AuthAccessTokenType, token_type: "DPoP", expires_in: 3599,
  scope: C.AuthStandardClientScopes.join(" "),
}));
write("http/post-oauth-token.dpop-renewal.request.http",
  "POST /oauth/token HTTP/1.1\r\nHost: workstation.tailnet.ts.net\r\nContent-Type: application/x-www-form-urlencoded\r\nDPoP: <proof: htm=POST htu=https://workstation.tailnet.ts.net/oauth/token, no ath>\r\n\r\n" +
  new URLSearchParams({
    grant_type: C.AuthTokenExchangeGrantType,
    subject_token: "<current DPoP access token>",
    subject_token_type: C.AuthAccessTokenType,
    requested_token_type: C.AuthAccessTokenType,
  }).toString() + "\n");
write("http/post-api-auth-websocket-ticket-rpc.200.json", wire(C.AuthWebSocketTicketResult, {
  ticket: Redacted.make("<opaque base64url(payload).base64url(hmac)>"),
  expiresAt: DateTime.makeUnsafe("2026-06-20T00:05:00.000Z"),
}));
const authDescriptor = {
  policy: "remote-reachable", bootstrapMethods: ["one-time-token"],
  sessionMethods: ["browser-session-cookie", "bearer-access-token", "dpop-access-token"],
  sessionCookieName: "t3_session", serverUpdateScope: "environment:maintain",
};
write("http/get-api-auth-session.200.authenticated.json", wire(C.AuthSessionState, {
  authenticated: true, auth: authDescriptor, ...C.authScopeResponse([...C.AuthStandardClientScopes]),
  sessionMethod: "bearer-access-token", sessionId: C.AuthSessionId.make("session-1"),
  expiresAt: DateTime.makeUnsafe("2026-07-20T00:00:00.000Z"),
}));
write("http/get-api-auth-session.200.anonymous.json", wire(C.AuthSessionState, { authenticated: false, auth: authDescriptor }));
write("http/error.401.auth-invalid.json", wire(C.EnvironmentAuthInvalidError,
  new C.EnvironmentAuthInvalidError({ code: "auth_invalid", reason: "invalid_credential", dpopFailureReason: "replay", traceId: "4bf92f3577b34da6a3ce929d0e0e4736" })));
write("http/error.403.insufficient-scope.json", wire(C.EnvironmentScopeRequiredError,
  new C.EnvironmentScopeRequiredError({ code: "insufficient_scope", ...C.authScopeRequiredResponse("filesystem:read"), traceId: "4bf92f3577b34da6a3ce929d0e0e4736" })));
write("http/get-ws.426.orchestration-protocol-incompatible.json", {
  code: "orchestration_protocol_incompatible",
  message: `Update this client to one that supports orchestration protocol ${C.ORCHESTRATION_PROTOCOL_VERSION}.`,
  orchestrationProtocolVersion: C.ORCHESTRATION_PROTOCOL_VERSION,
});
write("http/get-api-orchestration-shell.200.json", wire(C.OrchestrationV2ShellHttpSnapshot, F.v2ShellSnapshot));
const bounded = { snapshotSequence: 5, projection: F.v2Projection, historyCursor: null, hasMoreHistory: false, latestLocalTurnOrdinal: null };
write("http/get-api-orchestration-thread-bounded.200.json", wire(C.OrchestrationV2ThreadBoundedSnapshot, bounded));

// ---------- WebSocket ----------
const serverConfig = {
  environment: descriptor,
  auth: authDescriptor,
  cwd: "/Users/dev",
  keybindingsConfigPath: "/Users/dev/.t3/keybindings.json",
  keybindings: [], issues: [], providers: [], availableEditors: [],
  observability: { logsDirectoryPath: "/Users/dev/.t3/logs", localTracingEnabled: false, otlpTracesEnabled: false, otlpMetricsEnabled: false, otlpLogsEnabled: false },
  settings: DEFAULT_SERVER_SETTINGS,
  serverTime: "2026-06-20T00:00:00.000Z",
};
const encodedConfigEvent = chunkValues("subscribeServerConfig", [{ version: 1, type: "snapshot", config: serverConfig }]);
write("ws/server-config-snapshot.event.json", encodedConfigEvent[0]);

const mobileConfigPayload = payloadOf("subscribeServerConfig", {
  usageLimitSources: true, hostPressure: true, usageLimitsCommand: true, providerCatalogsOnDemand: true,
  providerCatalogDigests: true, providerStatusDeltas: true, workspaceSnapshotsOnDemand: true,
});
const pendingApproval = {
  id: C.RuntimeRequestId.make("request-1"), nodeId: C.NodeId.make("node-1"), providerTurnId: null, nativeRequestRef: null,
  kind: "command", status: "pending",
  responseCapability: { type: "live", providerSessionId: C.ProviderSessionId.make("provider-session-1") },
  createdAt: now, resolvedAt: null,
};
const approvalEvent = {
  kind: "event", sequence: 6,
  event: { id: C.EventId.make("event-request-1"), type: "runtime-request.updated", threadId: F.v2ThreadId, occurredAt: now, payload: pendingApproval },
};
const session = [
  { dir: "c2s", note: "First frame mobile sends after the socket opens (client-runtime rpc/session.ts). Request ids are JSON numbers from a process-wide counter; headers are [name,value] pairs (often empty).",
    frame: { _tag: "Request", id: 0, tag: "subscribeServerConfig", payload: mobileConfigPayload, headers: [] } },
  { dir: "s2c", note: "Stream item(s) ride in Chunk.values (non-empty array). The first must be a snapshot; the client is not 'ready' until it decodes it.",
    frame: { _tag: "Chunk", requestId: 0, values: encodedConfigEvent } },
  { dir: "c2s", note: "Client acknowledges each Chunk once consumed. The TS server sends the next Chunk of that stream only after this Ack (subscribeServerConfig/subscribeShell/subscribeThread allow up to 8 un-acked chunks; terminal streams 8 chunks/64 KiB).",
    frame: { _tag: "Ack", requestId: 0 } },
  { dir: "c2s", note: "Connection probe (unary).", frame: { _tag: "Request", id: 1, tag: "server.probe", payload: payloadOf("server.probe", {}), headers: [] } },
  { dir: "s2c", note: "Unary result: Exit with Success.", frame: { _tag: "Exit", requestId: 1, exit: exitOf("server.probe", Exit.succeed({ serverTime: "2026-06-20T00:00:01.000Z" })) } },
  { dir: "c2s", note: "Client keepalive (mobile every 10 s; Effect default 5 s).", frame: { _tag: "Ping" } },
  { dir: "s2c", note: "Reply to Ping. The TS server ALSO sends an unsolicited Pong every 20 s as a heartbeat.", frame: { _tag: "Pong" } },
  { dir: "c2s", note: "Lifecycle ('welcome') stream, opened automatically per environment (client-runtime state/server.ts).",
    frame: { _tag: "Request", id: 2, tag: "subscribeServerLifecycle", payload: payloadOf("subscribeServerLifecycle", {}), headers: [] } },
  { dir: "s2c", note: "Replays the retained lifecycle events in sequence order (normally the welcome; 'ready' after a restart), then live ones.",
    frame: { _tag: "Chunk", requestId: 2, values: chunkValues("subscribeServerLifecycle", [
      { version: 1, sequence: 1, type: "welcome", payload: { environment: descriptor, cwd: "/Users/dev", projectName: "dev" } },
      { version: 1, sequence: 2, type: "ready", payload: { at: "2026-06-20T00:00:00.000Z", environment: descriptor } }]) } },
  { dir: "c2s", frame: { _tag: "Ack", requestId: 2 } },
  { dir: "c2s", note: "Shell (project + thread list) subscription. Without afterSequence the server sends a full snapshot first.",
    frame: { _tag: "Request", id: 3, tag: "orchestration.subscribeShell", payload: payloadOf("orchestration.subscribeShell", { requestCompletionMarker: true }), headers: [] } },
  { dir: "s2c", note: "Snapshot, then (because requestCompletionMarker) a 'synchronized' marker, then live project/thread updates.",
    frame: { _tag: "Chunk", requestId: 3, values: chunkValues("orchestration.subscribeShell", [{ kind: "snapshot", snapshot: F.v2ShellSnapshot }, { kind: "synchronized" }]) } },
  { dir: "c2s", frame: { _tag: "Ack", requestId: 3 } },
  { dir: "c2s", note: "Live thread view. Mobile also sends the accept* opt-ins; a server may ignore every one of them.",
    frame: { _tag: "Request", id: 4, tag: "orchestration.subscribeThread", payload: payloadOf("orchestration.subscribeThread", { threadId: F.v2ThreadId, requestCompletionMarker: true, acceptDedupedBodies: true }), headers: [] } },
  { dir: "s2c", frame: { _tag: "Chunk", requestId: 4, values: chunkValues("orchestration.subscribeThread", [{ kind: "snapshot", snapshotSequence: 5, projection: F.v2Projection }, { kind: "synchronized" }]) } },
  { dir: "c2s", frame: { _tag: "Ack", requestId: 4 } },
  { dir: "s2c", note: "A live domain event: an approval request is now pending.", frame: { _tag: "Chunk", requestId: 4, values: chunkValues("orchestration.subscribeThread", [approvalEvent]) } },
  { dir: "c2s", frame: { _tag: "Ack", requestId: 4 } },
  { dir: "c2s", note: "Approve it.",
    frame: { _tag: "Request", id: 5, tag: "orchestration.dispatchCommand", headers: [], payload: payloadOf("orchestration.dispatchCommand", {
      type: "runtime-request.respond", commandId: "cmd-approve-1", threadId: F.v2ThreadId, requestId: "request-1", decision: "accept" }) } },
  { dir: "s2c", note: "dispatchCommand acks that the intent was committed (not that the provider acted).", frame: { _tag: "Exit", requestId: 5, exit: exitOf("orchestration.dispatchCommand", Exit.succeed({ sequence: 7 })) } },
  { dir: "c2s", note: "Send a message to an idle thread. traceId/spanId/sampled are optional span-propagation fields an Effect client adds when it traces; the T3 server runs with disableTracing and ignores them.",
    frame: { _tag: "Request", id: 6, tag: "orchestration.dispatchCommand", headers: [], traceId: "4bf92f3577b34da6a3ce929d0e0e4736", spanId: "00f067aa0ba902b7", sampled: true, payload: payloadOf("orchestration.dispatchCommand", {
      type: "message.dispatch", createdBy: "user", creationSource: "mobile", commandId: "cmd-send-1", threadId: F.v2ThreadId,
      messageId: "message-2", text: "Run the tests", attachments: [], dispatchMode: { type: "start_immediately" } }) } },
  { dir: "s2c", frame: { _tag: "Exit", requestId: 6, exit: exitOf("orchestration.dispatchCommand", Exit.succeed({ sequence: 8 })) } },
  { dir: "c2s", note: "Stop the thread's turn.",
    frame: { _tag: "Request", id: 7, tag: "orchestration.dispatchCommand", headers: [], payload: payloadOf("orchestration.dispatchCommand", {
      type: "thread.stop", commandId: "cmd-stop-1", threadId: F.v2ThreadId }) } },
  { dir: "s2c", frame: { _tag: "Exit", requestId: 7, exit: exitOf("orchestration.dispatchCommand", Exit.succeed({ sequence: 9 })) } },
  { dir: "c2s", note: "Unsubscribe from the thread (client stream interrupted).", frame: { _tag: "Interrupt", requestId: 4 } },
  { dir: "s2c", note: "Server ends the interrupted stream with an Interrupt cause.", frame: { _tag: "Exit", requestId: 4, exit: exitOf("orchestration.subscribeThread", Exit.interrupt(1)) } },
];
for (const step of session) if (step.note === undefined) delete step.note;
write("ws/mobile-session.json", session);
write("ws/mobile-session.frames.jsonl", session.map((s) => `${s.dir === "c2s" ? ">" : "<"} ${JSON.stringify(s.frame)}`).join("\n") + "\n");

const authzError = new C.EnvironmentAuthorizationError({ message: "The authenticated token is missing required scope: terminal:operate.", requiredScope: "terminal:operate", requiredPermission: "terminal:operate" });
write("ws/exit-encodings.json", {
  success_unary: { _tag: "Exit", requestId: 7, exit: exitOf("server.probe", Exit.succeed({})) },
  success_stream_end: { _tag: "Exit", requestId: 8, exit: exitOf("orchestration.subscribeShell", Exit.void) },
  typed_failure: { _tag: "Exit", requestId: 9, exit: exitOf("terminal.write", Exit.fail(authzError)) },
  dispatch_failure: { _tag: "Exit", requestId: 10, exit: exitOf("orchestration.dispatchCommand", Exit.fail(new C.OrchestrationV2DispatchCommandError({ commandId: C.CommandId.make("cmd-send-1"), commandType: "message.dispatch", message: "Thread thread-v2 is archived." }))) },
  defect_unknown_method: { _tag: "Exit", requestId: 11, exit: exitOf("server.probe", Exit.die("Unknown request tag: no.such.method")) },
  interrupted: { _tag: "Exit", requestId: 12, exit: exitOf("server.probe", Exit.interrupt(1)) },
  connection_defect: { _tag: "Defect", defect: "Unknown request tag: Bogus" },
});
console.log("fixtures written to", out);
