# T3 Code wire protocol

This spec lets Kiln talk to T3 Code peers over the wire without reading the TypeScript:

- the T3 Code mobile app and other T3 Code clients must connect to the Rust server exactly as they
  connect to the TS server, and
- the Rust client must connect to real T3 Code servers.

**Source pin.** T3 Code `1068d8a6c6902353630c825fb45878b9c0ac43f1` (2026-11-28), read-only clone at
`~/projects/reference/t3code`. Effect `4.1.6` (`pnpm-workspace.yaml:72`), whose RPC
layer is `effect/rpc`. References to T3 Code source are `path:line` from the repo root. References to
Effect are `effect@4.1.6 src/<path>:line`, from the npm tarball's `src/`. Anything marked
**UNVERIFIED** was inferred rather than read in the source, or not exercised.

**Companion files** (all generated from the real schemas by [`tools/`](./tools/README.md)):

| file | what it is |
|---|---|
| [`rpc-catalogue.md`](./rpc-catalogue.md) | All 261 WebSocket RPC methods: kind, required scope, mobile reachability, payload/success type, definition site. |
| [`schemas/ws-rpc.schema.json`](./schemas/ws-rpc.schema.json) | JSON Schema (draft 2020-12) of the **wire** form of every RPC's payload, success item and error. Each method is at `schema.properties["<method>"]`. Its types are in `$defs`, named after the contracts export. |
| [`schemas/http-api.schema.json`](./schemas/http-api.schema.json) | The same for the 59 `HttpApi` endpoints, keyed `"<METHOD> <path>"`, with `params`/`query`/`headers`/`payload`/`success`/`error`. |
| [`schemas/ws-rpc-index.json`](./schemas/ws-rpc-index.json), [`schemas/http-api-index.json`](./schemas/http-api-index.json) | Machine-readable method and route indexes. |
| [`fixtures/`](./fixtures) | Literal frames and HTTP bodies. Each one is encoded and then decoded again with T3 Code's own codecs, so it is exactly what the contracts accept. |

The JSON Schemas are suitable for Rust codegen (for example `typify`) or for validating fixtures in
tests. They describe the *encoded* side, the JSON on the wire, not the TS runtime types.

---

## 1. Transport

### 1.1 Base URLs

An environment is addressed by one origin, for example `https://host:3773`. Clients derive two bases
from it (`packages/shared/src/remote.ts:79-134`):

- `httpBaseUrl` is the origin with path `/` and `http:`/`https:` (`ws:` maps to `http:`, `wss:` to `https:`).
- `wsBaseUrl` is the same origin with `ws:`/`wss:`.

A bare host with no scheme gets `https://` (`packages/shared/src/remote.ts:89-91`). The mobile pairing
UI is the exception: it picks `http://` for an IP literal and `https://` otherwise
(`apps/mobile/src/features/connection/pairing.ts:33-47`).

The server builds request URLs from the `Host` header. It treats the request as `https` when
`X-Forwarded-Proto: https` is present (`apps/server/src/requestUrl.ts:9`). This matters for DPoP
`htu` matching behind TLS-terminating proxies such as Tailscale Serve (§4.5).

### 1.2 HTTP routes

All routes are mounted in `apps/server/src/server.ts:906-934`. A global middleware holds **every**
request until server startup has reached "command ready" (`apps/server/src/server.ts:898`).

**`HttpApi` endpoints.** These are declared in `packages/contracts/src/environmentHttp.ts:589-1113`,
and their JSON Schema is in `schemas/http-api.schema.json`. Under "Auth", "session" means an
authenticated environment session sent as a cookie, `Authorization: Bearer …`, or
`Authorization: DPoP …` with a `DPoP:` proof header (§4).

| Method & path | Auth | Purpose | Mobile uses |
|---|---|---|---|
| `GET /.well-known/t3/environment` | none | `ExecutionEnvironmentDescriptor` (identity, version, capabilities) (`:590`) | **yes**: before pairing and before every connect |
| `GET /api/auth/session` | optional | `AuthSessionState`; unauthenticated → `{authenticated:false, auth}` (`:597`) | yes |
| `POST /api/auth/browser-session` | credential in body | Browser cookie session from a pairing credential (`:604`) | no (web) |
| `POST /oauth/token` | credential in form body, optional `DPoP` | Bootstrap→access-token exchange, and DPoP renewal (`:611`) | **yes** |
| `POST /api/auth/websocket-ticket` | session | Legacy WS ticket, valid for any use (`:619`) | fallback |
| `POST /api/auth/websocket-ticket/:use` (`rpc`\|`media`) | session | WS ticket bound to one use (`:626`) | **yes** (`rpc`) |
| `POST /api/auth/pairing-token` | session + `access:write` (+ every granted scope) | Mint a pairing link/code (`:634`) | yes ("pair another device") |
| `POST /api/auth/pairing-links/revoke` | session + `access:write` | (`:642`) | yes |
| `POST /api/auth/clients/revoke` | session + `access:write` | (`:650`) | yes |
| `POST /api/auth/connect-devices/approve` / `revoke` | session + `access:write` | T3 Connect device trust (`:658`, `:666`) | yes |
| `POST /api/auth/clients/revoke-others` | session + `access:write` | (`:674`) | yes |
| `GET /.well-known/oauth-protected-resource[/mcp]`, `GET /.well-known/oauth-authorization-server`, `POST /oauth/mcp/register`, `GET /oauth/mcp/authorize`, `POST /oauth/mcp/approval`, `POST /oauth/mcp/decision`, `POST /oauth/mcp/token`, `POST /oauth/mcp/revoke` | varies | MCP OAuth for outside agents (`:681-737`) | approval/decision only (approving agent sign-ins) |
| `GET /api/orchestration/shell` | session + `orchestration:read`; header `x-t3-orchestration-protocol: 2` | Shell snapshot over gzip-able HTTP (`:775`) | **yes** |
| `GET /api/orchestration/threads/:threadId` | same | Full thread snapshot (`:783`) | client-runtime has it; mobile uses `bounded` |
| `GET /api/orchestration/threads/:threadId/transcript` | same | (`:791`) | yes (export) |
| `GET /api/orchestration/threads/:threadId/bounded` | same | Bounded thread window (`:799`) | **yes** |
| `GET /api/orchestration/threads/:threadId/history` | same | Older history page (`:808`) | **yes** |
| `POST /api/pull-requests/diff` | session | (`:835`) | yes |
| `GET /api/projects`, `POST /api/projects/mutate` | session | (`:819`, `:826`) | not referenced by client-runtime |
| `/api/voice/*` (14 routes) | session | Speech-to-text (`:854-994`) | yes (voice input) |
| `/api/connect/*`, `POST /api/t3-connect/health`, `POST /api/t3-connect/mint-credential` | session / relay proof | T3 Connect (`:996-1066`) | only for T3 Connect (§6.3) |
| `POST /api/peer-link/client-pairing` | peer-link session | Environment-to-environment (`:1070`) | no |
| `POST\|PUT\|PATCH\|GET /api/hooks/:hookId/:token` | path token | Scheduled-task webhooks (`:1094-1101`) | no |

**Raw routes** (not `HttpApi`):

| Method & path | Purpose | Mobile uses |
|---|---|---|
| `GET /ws` | **The RPC WebSocket** (`apps/server/src/ws.ts:3853`) | **yes** |
| `GET /ws/voice` | Live transcription socket (`packages/contracts/src/speech.ts:340`, `apps/server/src/speech/stream.ts:121`) | yes (voice) |
| `GET /api/assets/*` | Signed asset URLs. The URL comes from RPC `assets.createUrl`, e.g. `/api/assets/<token>.<sig>/<name>` (`apps/server/src/http.ts:520`, `packages/contracts/src/rpc.test.ts:16`) | yes (images, files) |
| `POST /api/attachments/upload/*` | Upload target from RPC `attachments.createUploadUrl` (`apps/server/src/http.ts:579`) | yes |
| `GET /api/preview-stream/{ws,download,upload}` | Server-hosted headless browser stream (`apps/server/src/preview/ServerBrowserStream.ts:30`) | yes (preview) |
| `GET /api/preview/tunnel` | Desktop loopback tunnel (`apps/server/src/preview/PreviewTunnel.ts:217`) | no |
| `* /api/device-hub/*` | Device simulator hub proxy (`apps/server/src/device/DeviceHubProxy.ts:270`) | yes (devices) |
| `/api/guest/{redeem,messages,stream,session,render,item,history,command-output,attachment,media}` | Guest share links (`apps/server/src/guest/http.ts:108-339`) | no (browser guests) |
| `GET /api/links/thread/{stream,history,item}` | Peer-link thread relay (`apps/server/src/peer/linkThreadHttp.ts:96-141`) | no |
| `POST /api/observability/v1/traces` | OTLP proxy (`apps/server/src/http.ts:74`, `:439`) | UNVERIFIED |
| `GET /.well-known/t3/desktop-readiness` | Desktop launch proof (`packages/shared/src/desktopReadinessProof.ts:6`) | no |
| `/mcp` | MCP server (`apps/server/src/httpCors.ts:16`) | no |
| `GET *` | Static web app / dev proxy (`apps/server/src/http.ts:849`) | no |

**Common HTTP conventions.**

- JSON bodies are encoded with the same canonical JSON codec as RPC (§2.10).
- `/oauth/token` and `/oauth/mcp/token` take `application/x-www-form-urlencoded`
  (`packages/contracts/src/auth.ts:231-242`).
- Errors are JSON objects with a `_tag`, sent with the class's status code
  (`packages/contracts/src/environmentHttp.ts:161-343`):

  | `_tag` | HTTP status | Body fields |
  |---|---|---|
  | `EnvironmentRequestInvalidError` | 400 | `code:"invalid_request"`, `reason` |
  | `EnvironmentAuthInvalidError` | 401 | `code:"auth_invalid"`, `reason: "missing_credential"\|"invalid_credential"`, optional `dpopFailureReason` |
  | `EnvironmentScopeRequiredError` | 403 | `code:"insufficient_scope"`, `requiredScope`, `requiredPermission` |
  | `EnvironmentConnectApprovalPendingError` | 403 | |
  | `EnvironmentOperationForbiddenError` | 403 | |
  | `EnvironmentResourceNotFoundError` | 404 | `reason:"thread_not_found"` |
  | `EnvironmentInternalError` | 500 | `reason`, optional `detail` |

  Every one of these bodies carries a `traceId`. See `fixtures/http/error.*.json`.
- Credential responses carry `cache-control: no-store` and `pragma: no-cache`
  (`apps/server/src/auth/http.ts:45`).
- A 401 for a DPoP request carries `www-authenticate: DPoP` (`apps/server/src/auth/http.ts:52-69`).
- The orchestration snapshot routes require the request header `x-t3-orchestration-protocol: 2`,
  validated as a literal (`packages/contracts/src/environmentHttp.ts:106-110`).
- CORS (browser-hosted web only) allows the headers `authorization`, `b3`, `traceparent`,
  `content-type`, `dpop` and `x-t3-orchestration-protocol` (`apps/server/src/httpCors.ts:4`). Mobile
  does not need CORS.

### 1.3 The RPC WebSocket: `GET /ws`

**URL.** The client builds `wss://host/ws?<params>`. It sets the path to `/ws` when the base URL
has none (`packages/client-runtime/src/authorization/remote.ts:271`). Query parameters:

| param | required | value / meaning | source |
|---|---|---|---|
| `orchestrationProtocol` | **yes** | Must equal `2` | `packages/contracts/src/environment.ts:13-15`, `apps/server/src/ws.ts:814-819` |
| `clientCapabilities` | no | Comma list. The current client sends `settingsSecretReferences,httpUsageLimitSources` | `packages/client-runtime/src/connection/compatibility.ts:51-59`, `apps/server/src/ws.ts:821-827` |
| `wsTicket` | for bearer/DPoP clients | Ticket from `POST /api/auth/websocket-ticket/rpc` | `packages/client-runtime/src/authorization/remote.ts:279-310` |
| `dpop` | for DPoP-bound tickets | DPoP proof for the upgrade (§4.5) | `packages/client-runtime/src/authorization/remote.ts:312-361` |
| `frameParts` | no | `1` = client can reassemble split frames (§2.8) | `packages/client-runtime/src/rpc/session.ts:265`, `apps/server/src/ws.ts:3974` |
| `clientSurface`, `clientAppVersion`, `clientDeviceType`, `clientOs`, `clientOsMajorVersion`, `clientDeviceModel`, `clientWebDeployment`, `clientBrowser`, `connectionMethod`, `clientOwner`, `clientDevice` | no | Analytics only, validated and clamped (`clientOwner`/`clientDevice` must be telemetry hashes) | `packages/client-runtime/src/authorization/remote.ts:65-114`, `apps/server/src/ws.ts:837-905` |

Mobile sends `clientSurface=mobile`, `clientDeviceType=phone|tablet`, `clientOs=iOS|Android`, etc. A
Rust server may ignore every analytics parameter.

**Upgrade handling** (`apps/server/src/ws.ts:3851-4008`), in order:

1. If `orchestrationProtocol` is missing or not `2`, the server answers **HTTP 426** with JSON
   `{"code":"orchestration_protocol_incompatible","message":"…","orchestrationProtocolVersion":2}`
   (`fixtures/http/get-ws.426.orchestration-protocol-incompatible.json`).
2. It authenticates (`apps/server/src/auth/EnvironmentAuth.ts:1584-1637`):
   - If `wsTicket` is present and non-blank, it verifies the ticket. The ticket's `aud`, if any, must
     be `rpc`. If the ticket is DPoP-bound (`jkt`), the proof comes from the `DPoP` header or, failing
     that, from the `dpop` query parameter, and is verified with `ath = hash(ticket)`.
   - Otherwise it authenticates the request exactly like HTTP: cookie, `Authorization: Bearer`, or
     `Authorization: DPoP` plus a `DPoP` header (§4.3).
   - On failure the server answers **HTTP 401** with an `EnvironmentAuthInvalidError` body. A 500
     carries an `EnvironmentInternalError` body. MCP-client sessions are always rejected.
3. For `desktop-bootstrap` sessions only, it strips `Sec-WebSocket-Extensions`, which disables
   permessage-deflate (`apps/server/src/ws.ts:3882`).
4. It upgrades. **No subprotocol is negotiated**: the clients pass none and the server checks none.
   The iOS app's native socket offers `permessage-deflate`
   (`apps/mobile/modules/t3-web-socket/ios/T3WebSocketModule.swift:16`). A Rust server should support
   it, but it is optional. Whether Android offers it is **UNVERIFIED**.
5. The session is marked connected for the socket's lifetime. If the session is revoked or expires,
   the server **closes the socket** (`apps/server/src/ws.ts:3990-4003`). DPoP sessions that renew in
   place survive (§4.6).
6. Authorization happens per RPC, using the session's scopes (§4.7). The upgrade itself grants
   nothing extra.

Other WebSocket endpoints (`/ws/voice`, `/api/preview-stream/ws`) are feature-specific and are not
needed for the minimal subset.

---

## 2. RPC framing (Effect RPC over WebSocket, JSON serialization)

The server is `RpcServer.make(ServerWsRpcGroup, { disableTracing: true, disableFatalDefects: true })`
over `RpcServer.makeProtocolWithHttpEffectWebsocket` with `RpcSerialization.layerJson`
(`apps/server/src/ws.ts:3830-3833`, `:3891-3926`). The client is `RpcClient.makeProtocolSocket` with
`RpcSerialization.layerJson` (`packages/client-runtime/src/rpc/session.ts:279-310`).

### 2.1 Serialization

- **One WebSocket text message is one JSON value.** The value is a single message object, or an
  array of message objects as a batch. Decoding accepts both. Encoding writes one object per frame.
  Neither TS peer ever sends a batch, but both accept one (effect@4.1.6
  `src/rpc/RpcSerialization.ts:147-158`).
- Binary frames are not used.
- An undecodable frame on the server produces a `Defect` frame. A frame over 16 MiB closes the socket
  with code 1009 (effect@4.1.6 `src/rpc/RpcServer.ts:1825-1846`).
- The server **prepends the HTTP upgrade request's headers** to every incoming `Request.headers`
  (effect@4.1.6 `src/rpc/RpcServer.ts:1837`). Handlers can read them. T3 handlers do not depend on
  them (**UNVERIFIED**, not exhaustively checked).

### 2.2 Client → server messages

Shapes are from effect@4.1.6 `src/rpc/RpcMessage.ts:76-206`.

```jsonc
// Request: starts a unary call or a stream
{"_tag":"Request","id":0,"tag":"server.probe","payload":{},"headers":[]}
//   id:       string | number. The TS client sends JSON numbers from a process-wide counter starting
//             at 0 (effect@4.1.6 src/rpc/RpcClient.ts:208). Echo it back with the same JSON type.
//   tag:      method name, e.g. "orchestration.subscribeThread"
//   payload:  method payload in wire form (§2.10). Methods with an empty payload take {}
//   headers:  array of [name, value] string pairs (usually [])
//   optional: "traceId", "spanId", "sampled" (span propagation; the T3 server ignores them),
//             "discard": true (fire and forget: the server acks with Exit Success(null) once the handler
//             starts), "isNotification": true (no reply). T3 clients do not use discard/notification
//             on this socket (UNVERIFIED).
{"_tag":"Ack","requestId":0}        // consumed one Chunk of stream requestId (flow control, §2.5)
{"_tag":"Interrupt","requestId":3}  // cancel an in-flight request or unsubscribe
{"_tag":"Ping"}                     // keepalive (§2.7)
{"_tag":"Eof"}                      // "no more requests": server ends the client after in-flight ones finish; T3 clients do not send it (UNVERIFIED)
```

The server **drops** a `Request` whose `id` is already in flight on that socket: no reply, and the
running request is unaffected (`handleRequest` returns `Effect.interrupt` for the duplicate,
effect@4.1.6 `src/rpc/RpcServer.ts:267`).

### 2.3 Server → client messages

```jsonc
{"_tag":"Chunk","requestId":0,"values":[ /* ≥1 stream items, each in wire form */ ]}
{"_tag":"Exit","requestId":1,"exit":{"_tag":"Success","value": /* unary result; null for a stream's end */ }}
{"_tag":"Exit","requestId":9,"exit":{"_tag":"Failure","cause":[ /* see §2.4 */ ]}}
{"_tag":"Defect","defect": /* any JSON */ }  // connection-level failure: the client fails ALL in-flight requests
{"_tag":"Pong"}                              // reply to Ping, and the server's own 20 s heartbeat (§2.7)
```

`ClientProtocolError` exists in the TS types but is produced locally by the client and never sent
(effect@4.1.6 `src/rpc/RpcMessage.ts:335`, `:472-476`). An `Exit` is terminal for its `requestId`. So
is a `Defect`, for every request.

### 2.4 Exit / Cause encoding

`exit` is `Schema.Exit(success, Union(error, stream error, middleware errors), Defect)` encoded as
canonical JSON (effect@4.1.6 `src/rpc/Rpc.ts:1213-1239`, `src/rpc/RpcMessage.ts:294-318`). `cause` is
an array of reasons:

| reason | shape | when |
|---|---|---|
| Fail | `{"_tag":"Fail","error":{"_tag":"<ErrorClass>", …fields}}` | Typed error from the method's error schema. Every method can fail with `EnvironmentAuthorizationError` (scope check, §4.7). |
| Die | `{"_tag":"Die","defect": <any JSON>}` | Unknown method (`"Unknown request tag: <tag>"`, effect@4.1.6 `src/rpc/RpcServer.ts:991-996`). Payload decode failure (formatted schema-issue string, `src/rpc/RpcServer.ts:1002-1015`). Handler defect. An `Error` defect encodes as `{"name":"Error","message":"…"}`. |
| Interrupt | `{"_tag":"Interrupt","fiberId": <int or null>}` | The request was interrupted (client `Interrupt`, or the server stopped it) |

Literal encodings are in `fixtures/ws/exit-encodings.json`. Typed error classes are encoded with
their `_tag`. Every RPC's error union is in `schemas/ws-rpc.schema.json` under `…properties.error`.

### 2.5 Unary vs stream, and Ack flow control

- **Unary** method: `Request` → one `Exit`.
- **Stream** method (33 of them, listed as `stream` in `rpc-catalogue.md`): `Request` → zero or more
  `Chunk` → one `Exit` (Success `null` when the stream ends, Failure on error or interrupt). Most T3
  subscriptions never end on their own.
- **Acks are mandatory for clients talking to a TS server.** The TS server writes a stream's next
  `Chunk` only after the client has sent `Ack` for the previous one: one latch per request (effect@4.1.6
  `src/rpc/RpcServer.ts:475-505`). A client that never acks receives exactly one `Chunk` per stream.
  The TS client sends `Ack` as it consumes each chunk (`src/rpc/RpcClient.ts:575`, `:723-731`).
- T3 adds an output window in front of that latch (`apps/server/src/terminal/OutputProtocol.ts:16-33`,
  `:73-150`):
  - For `subscribeServerConfig`, `orchestration.subscribeShell` and `orchestration.subscribeThread`,
    the server acks chunks to itself while fewer than **8** are un-acked by the client.
  - For `terminal.attach` and `terminal.observe`, the limit is 8 chunks or **64 KiB**, whichever
    comes first.

  So up to 8 chunks may be in flight before the client's acks matter.
- A Rust **server** should implement the same per-stream credit (≥1, ideally 8) and ignore `Ack`s
  for unknown or finished requests. A server that never waits for acks still works with the TS client,
  but it gives up backpressure.
- A server may put several items in one `Chunk` (`values` is a batch, for example snapshot plus
  `synchronized` marker). The client treats each item independently.

### 2.6 Interrupt

The client sends `{"_tag":"Interrupt","requestId":N}` when a subscriber unmounts or a call is
cancelled. If the request is running, the server interrupts its fiber, and the fiber's exit is sent
as an `Exit` with an `Interrupt` cause. If it is not running, the server sends `Exit` Interrupt
immediately (effect@4.1.6 `src/rpc/RpcServer.ts:223-235`). The TS client has already forgotten the
request by then and ignores that `Exit`.

### 2.7 Keepalive and liveness

- **Client pings:** `{"_tag":"Ping"}` every `pingInterval`. Effect's default is 5 s
  (`src/rpc/RpcClient.ts:1464-1492`). Mobile uses **10 s** (`apps/mobile/src/connection/runtime.ts:49`).
- **Client timeout:** 15 s with no decoded frame (`packages/client-runtime/src/rpc/protocol.ts:12`).
  **Any** decoded frame counts as liveness, and Pongs are otherwise ignored
  (`src/rpc/RpcClient.ts:1335-1340`).
- **Server:** answers each `Ping` with `Pong` (`src/rpc/RpcServer.ts:1022`). It **also** writes an
  unsolicited `{"_tag":"Pong"}` every **20 s**, so reverse proxies with 60 s idle timeouts keep the
  socket open (`apps/server/src/socketHeartbeat.ts:7-27`). A Rust server should do both.
- Mobile closes and reconnects on timeout. Before reconnecting, it probes a socket it suspects with
  RPC `server.probe` (`packages/client-runtime/src/rpc/session.ts:536-553`).

### 2.8 Large-frame splitting (`frameParts=1`)

When the socket URL has `frameParts` (any value), the server splits every outgoing **text** frame
longer than 48 KiB of UTF-8 (`packages/shared/src/socketFrameParts.ts:1-80`, `apps/server/src/ws.ts:3974-3983`):

- every part **except the last** is `"\u001e"` (ASCII record separator) followed by a slice of the JSON;
- the last part is the final slice, with no prefix;
- the receiver concatenates the slices. While parts are pending, the TS client treats each prefixed
  part as a synthetic `{"_tag":"Pong"}` for liveness;
- splits never fall inside a UTF-16 surrogate pair, and each part is at most 48 KiB including the
  prefix.

A server **must not** split frames unless the client asked. Old clients do not send the parameter.
The TS client always sends it, so a Rust client talking to a TS server must reassemble parts or omit
the parameter.

### 2.9 Session gating

The TS client considers a connection *ready* only after the first `subscribeServerConfig` item has
arrived and decoded as `{"version":1,"type":"snapshot","config":{…}}` with
`config.environment.environmentId` equal to the expected environment
(`packages/client-runtime/src/rpc/session.ts:452-469`). If that first snapshot does not decode, the
connection is **blocked as incompatible**. A later undecodable update drops the session and
reconnects (`:396-430`). Until the snapshot arrives, the client sends nothing except that first
`Request`.

### 2.10 Value encoding rules (Effect `Schema.toCodecJson`)

RPC and HttpApi bodies use `Schema.toCodecJson(schema)` (effect@4.1.6 `src/rpc/RpcSerialization.ts:41`,
`src/Schema.ts:18223-18286`). For Rust serde these rules matter:

| Schema construct | Wire form | Rust guidance |
|---|---|---|
| `Schema.optionalKey(X)` | key absent or `X`. **`null` is rejected.** | `Option<X>` with `skip_serializing_if = "Option::is_none"` |
| `Schema.optional(X)` | key absent, `X`, **or `null`**. An explicit TS `undefined` encodes as `null` (e.g. `settings.favorites: null` in `fixtures/ws/server-config-snapshot.event.json`) | Accept `null` as None when decoding. Omit when encoding. |
| `Schema.NullOr(X)` | `X` or `null`, key required | `Option<X>`, always serialized |
| `DateTimeUtc`, `DateTimeUtcFromString` | ISO-8601 string with milliseconds and `Z`, e.g. `"2026-06-20T00:00:00.000Z"` | parse any RFC 3339 and emit this form |
| `IsoDateTime` (`packages/contracts/src/baseSchemas.ts:78`) | plain string, not validated | `String` |
| branded IDs (`ThreadId`, `ProjectId`, `EnvironmentId`, `CommandId`, `MessageId`, `RunId`, `RuntimeRequestId`, …) | `TrimmedNonEmptyString`: a string that is **trimmed by the codec** and must be non-blank (`packages/contracts/src/baseSchemas.ts:14-29`, `:287-375`) | newtype `String`. Trim, reject empty. IDs are client-generated where commands name them (`commandId`, `messageId`, new `threadId`): any non-blank string works. TS clients use UUIDs or prefixed strings. |
| `Schema.Int` / `NonNegativeInt` | JSON integer within the safe-integer range | `i64` / `u64` |
| `Schema.Redacted*` | plain value | |
| `Schema.Literals([...])` | one of the strings | enum with `#[serde(rename)]` |
| tagged unions | discriminated by `_tag`, `type` or `kind`, depending on the schema | `#[serde(tag = "...")]` |
| `ForwardCompatibleOptional/Nullable/Array/Union` (`packages/contracts/src/baseSchemas.ts:81-265`) | decoders **drop unknown members or values** instead of failing | Rust decoders should also tolerate unknown enum values and union tags where these wrappers are used |
| struct with extra keys | **ignored** by decoders (`additionalProperties: true` throughout) | `#[serde(deny_unknown_fields)]` must not be used |
| `Schema.Record(K, V)` | JSON object | `BTreeMap` |
| `Schema.Defect()` | any JSON. An `Error` encodes as `{name, message}` | `serde_json::Value` |

**Opt-in compact IDs (`withRecordIdTable`).** Thread snapshots, thread stream items and history pages
can carry an `ids` array. Values under `id`, `*Id` and `*Ids` keys in each record are then integer
indexes into it (`packages/contracts/src/orchestrationV2IdTable.ts:1-123`). A server sends this
**only** when the client opted in: `acceptCompactIds: true` over WS, or `compactIds=1` over HTTP.
Without an `ids` key the value decodes normally. A Rust server can ignore the opt-in. A Rust client
must not opt in unless it implements the expansion.

---

## 3. Method catalogue

### 3.1 Overview

The group is `WsRpcGroup` (`packages/contracts/src/rpc.ts:2507-2768`), with 261 methods. Names come
from `WS_METHODS` (`packages/contracts/src/rpc.ts:494-752`) and `ORCHESTRATION_V2_WS_METHODS`
(`packages/contracts/src/orchestrationV2.ts:4115-4139`). The full table, with scope, kind and types,
is **[rpc-catalogue.md](./rpc-catalogue.md)**. Groups:

| prefix | count | area |
|---|---|---|
| `orchestration.*` | 23 | threads, commands, live thread and shell streams, search, diffs |
| `server.*` | 50 | config, probe, settings, providers, updates, diagnostics, usage |
| `subscribe*` | 14 | server config, lifecycle, VCS, terminals, previews, devices, auth access, telemetry |
| `pullRequests.*`, `issues.*`, `issueTrackers.*` | 37, 11, 3 | source-control features |
| `projects.*`, `filesystem.*`, `workspace.*` | 10, 2, 6 | project and file access |
| `terminal.*` | 7 | PTYs (`terminal.attach`/`observe` are streams) |
| `vcs.*`, `git.*`, `review.*` | 9, 3, 3 | git |
| `provider.*` | 18 | provider auth and installs |
| `preview.*`, `device.*` | 9, 10 | browser previews, simulators |
| `peerLinks.*`, `workflows.*`, `scheduledTasks.*`, `sourceControl.*`, `projectClone.*`, `assets.*`, `attachments.*`, `mcpApps.*`, `agentSessions.*`, `secrets.*`, `agentFeedback.*`, `guestShare.*`, `cloud.*`, `shell.*`, `worktreeSetup.*` | rest | |

### 3.2 What the mobile app uses

The mobile app is a full client. It reuses `packages/client-runtime` for nearly every feature.
Following its imports statically (`tools/mobile-reachability.py`, output in
`schemas/mobile-reachable-methods.json`) reaches **254 of the 261** methods. Only `server.getSettings`,
`cloud.getRelayClientStatus`, `sourceControl.cloneRepository`, `projects.searchContents`,
`agentSessions.scan`, `agentSessions.import` and `device.simlockIdentity` are unreachable. This
over-approximates, because reachability is file-level, but it means "the RPCs mobile uses" is
effectively "all of them".

What the app *needs* in order to work, as opposed to what it can reach, is established from the
connect path and the core screens:

**Opened automatically on every connection:**

1. `subscribeServerConfig` (stream). This is the first frame. Mobile's payload
   (`apps/mobile/src/connection/runtime.ts:38-51`, `packages/client-runtime/src/rpc/session.ts:194-208`)
   is:
   `{"usageLimitSources":true,"hostPressure":true,"usageLimitsCommand":true,"providerCatalogsOnDemand":true,"providerCatalogDigests":true,"providerStatusDeltas":true,"workspaceSnapshotsOnDemand":true}`.
   The first item **must** be a snapshot (§2.9).
2. `server.probe` (unary, `{}` → `{serverTime?}`). Liveness and clock skew
   (`packages/client-runtime/src/rpc/session.ts:536-553`).
3. `subscribeServerLifecycle` (stream, `{}`). The "welcome" stream
   (`packages/client-runtime/src/state/server.ts:801`). The server replays retained events in
   `sequence` order, then live ones (`apps/server/src/ws.ts:3734-3753`). Event types are `welcome`
   (`{environment, cwd, projectName, bootstrap*?}`), `ready` (`{at, environment, updateOutcome?}`)
   and `legacyThreadMigration` (`packages/contracts/src/server.ts:976-1032`).
4. `orchestration.subscribeShell` (stream). The project and thread list
   (`packages/client-runtime/src/state/shell.ts:647-720`). The client usually loads
   `GET /api/orchestration/shell` first, then subscribes with `afterSequence` from that snapshot.

**Opened by screens:** `orchestration.subscribeThread` (thread view), `orchestration.dispatchCommand`
(send, approve, stop, and every other mutation), `orchestration.launchThread` (new thread), and
feature RPCs as the user opens them. Methods the server lacks answer `Exit` `Die` "Unknown request
tag". The feature fails, and the connection is unaffected (§2.4).

### 3.3 Field-level schemas for the core mobile methods

The exhaustive definitions are in `schemas/ws-rpc.schema.json` (`$defs` names below). Conventions:
`?` means optional (absent; for `optional` fields also `null`, §2.10). `T|null` means a required
nullable field.

#### `subscribeServerConfig` (stream, scope `orchestration:read`, `packages/contracts/src/rpc.ts:2323`)

- **Payload:** eight optional booleans: `environmentThemes`, `usageLimitSources`, `hostPressure`,
  `usageLimitsCommand`, `workspaceSnapshotsOnDemand`, `providerCatalogsOnDemand`,
  `providerCatalogDigests`, `providerStatusDeltas`. These are opt-ins for *extra* event kinds or
  smaller payloads. A minimal server may ignore all of them, except that it must not send event types
  the client did not ask for: `environmentThemesUpdated`, `usageLimitSourcesUpdated`,
  `hostPressureUpdated`, `providerStatusDeltas` (**UNVERIFIED** whether the client rejects them or
  ignores them).
- **Item** `ServerConfigStreamEvent` (`packages/contracts/src/server.ts:880-964`). Every variant has
  `version: 1`.

  | `type` | carries |
  |---|---|
  | `snapshot` | `config: ServerConfig` |
  | `keybindingsUpdated` | `payload: {keybindings, issues}` |
  | `providerStatuses` | `payload: {providers}` |
  | `providerStatusDeltas` | `payload: {providers: ServerProviderDelta[]}` |
  | `settingsUpdated` | `payload: {settings}` |
  | `environmentThemesUpdated` | `payload: {themes}` |
  | `usageLimitSourcesUpdated` | `payload: {sources}` |
  | `hostPressureUpdated` | `payload: HostPressure` |
- **`ServerConfig`** (`packages/contracts/src/server.ts:743-807`). Required fields:

  | field | type |
  |---|---|
  | `environment` | `ExecutionEnvironmentDescriptor` (§5) |
  | `auth` | `ServerAuthDescriptor` |
  | `cwd` | non-blank string |
  | `keybindingsConfigPath` | non-blank string |
  | `keybindings` | `ResolvedKeybindingsConfig`; `[]` is fine |
  | `issues` | `ServerConfigIssues`; `[]` |
  | `providers` | `ServerProviders`; `[]` |
  | `availableEditors` | Installed `EditorId[]` in T3 order. Empty while discovery runs or if no supported editor is installed. |
  | `observability` | `{logsDirectoryPath, localTracingEnabled, otlpTracesEnabled, otlpMetricsEnabled, otlpLogsEnabled}` |
  | `settings` | `ServerSettings`, a large struct with defaults. Encode the TS `DEFAULT_SERVER_SETTINGS` as in the fixture. |

  Optional `remoteOpenTargets` advertises SSH routes as `{kind: "tailscale" | "mdns", host, username?}[]` in preference order. Kiln serves cached discovery values for 60 s and sends a fresh `snapshot` when either result changes. See [Open in editor](open-in-editor.md).

  Optional feature flags (absent = unsupported) are `shellThreadFamilies`, `shellOlderSettled`,
  `shellResumeCompletionMarker`, `threadResumeCompletionMarker`, `threadSnapshotPagination`,
  `threadFind`, `threadLinkMetadata`, `secret*`, `featureFlags`, `serverTime` and others.
  `ServerAuthDescriptor` is `{policy, bootstrapMethods[], sessionMethods[], sessionCookieName, serverUpdateScope?}`
  (`packages/contracts/src/auth.ts:186-193`).
  **A complete, minimal, decodable snapshot is `fixtures/ws/server-config-snapshot.event.json`.**

#### `server.probe` (unary, `orchestration:read`, `packages/contracts/src/rpc.ts:766`)

Payload `{}`. Success `{"serverTime"?: string}`.

#### `orchestration.subscribeShell` (stream, `orchestration:read`, `packages/contracts/src/rpc.ts:2282`)

- **Payload** `OrchestrationV2SubscribeShellInput` (`packages/contracts/src/orchestrationV2.ts:4229-4253`):
  `afterSequence?: uint`, `httpSnapshotFallback?: true`, `knownProjectIdentities?: string`,
  `requestCompletionMarker?: bool`, `omitIdleSubagents?: bool`, `omitOlderSettled?: bool`. Mobile sends
  `{requestCompletionMarker:true}`, or `{afterSequence, requestCompletionMarker:true, …}` after an HTTP
  snapshot (`packages/client-runtime/src/state/shell.ts:703-720`).
- **Item** `OrchestrationV2ShellStreamItem`, discriminated by `kind`
  (`packages/contracts/src/orchestrationV2.ts:2603-2643`):

  | `kind` | carries |
  |---|---|
  | `snapshot` | `snapshot: OrchestrationV2ShellSnapshot`, `resolvedRepositoryIdentityRoots?` |
  | `synchronized` | nothing. Sent once after the snapshot or replay when `requestCompletionMarker`. |
  | `snapshot-required` | nothing. Sent only for a resume with `httpSnapshotFallback` that cannot be replayed. |
  | `project.updated` | `sequence`, `project: OrchestrationProjectShell` |
  | `project.removed` | `sequence`, `projectId` |
  | `thread.updated` | `sequence`, `location: "active"\|"archive"`, `thread: OrchestrationV2ThreadShell` |
  | `thread.removed` | `sequence`, `location`, `threadId` |
- Without `afterSequence`, the server sends `snapshot` first. With it, the server replays the updates
  after that sequence. `sequence` values are the server's global event sequence. Clients drop
  duplicates by sequence.
- **`OrchestrationV2ShellSnapshot`** is `{schemaVersion: int≥1, snapshotSequence: uint, threads: ThreadShell[], archivedThreads: ThreadShell[], projects: ProjectShell[], olderSettled?}`.
- **`OrchestrationProjectShell`**: required `id`, `title`, `workspaceRoot`, `scripts: ProjectScript[]`,
  `defaultModelSelection: ModelSelection|null`, `createdAt`, `updatedAt`. Optional `archivedAt`,
  `pinnedAt`, `faviconPath`, `repositoryIdentity`, `projectIcon`, `trackedFolders`, `autoPull`,
  `hasCustomTitle`, `defaultThreadEnvMode`.
- **`OrchestrationV2ThreadShell`**, the thread-list row. Required: `id`, `projectId`, `title`,
  `createdBy`, `creationSource`, `providerInstanceId`, `modelSelection`, `runtimeMode`,
  `interactionMode`, `branch|null`, `worktreePath|null`, `lineage`, `forkedFrom|null`,
  `activeProviderThreadId|null`, `latestRunId|null`, `activeRunId|null`, `status`, `pendingRuntimeRequest|null`
  (drives the "needs approval" badge), `latestVisibleMessage|null`, `latestUserMessageAt|null`,
  `hasActionableProposedPlan`, `itemCount`, `visibleItemCount`, `createdAt`, `updatedAt`,
  `archivedAt|null`, `settledOverride|null`, `settledAt|null`, `deletedAt|null`. There are about 35
  optional fields. Generate the type from `$defs.OrchestrationV2ThreadShell`.
- Examples: `fixtures/http/get-api-orchestration-shell.200.json` and the WS session fixture.

#### `orchestration.subscribeThread` (stream, `orchestration:read`, `packages/contracts/src/rpc.ts:2289`)

- **Payload** `OrchestrationV2SubscribeThreadInput` (`packages/contracts/src/orchestrationV2.ts:4350-4360`):
  - `threadId` (required)
  - `afterSequence?: uint`
  - `requestCompletionMarker?: bool`
  - `acceptBoundedSnapshot?`, `acceptDeferredWork?`, `acceptCompactTurnItems?`, `acceptDedupedBodies?`,
    `acceptCompactIds?`

  Mobile always sends `requestCompletionMarker:true` and `acceptDedupedBodies:true`. It adds the
  bounded/compact opt-ins once it has used bounded snapshots
  (`packages/client-runtime/src/state/threads.ts:1190-1216`). **All `accept*` keys are permissions,
  not demands.** A server that ignores them and sends full data is compatible.
- **Item** `OrchestrationV2ThreadStreamItem` (`packages/contracts/src/orchestrationV2.ts:4463-4487`):

  | `kind` | carries |
  |---|---|
  | `snapshot` | `snapshotSequence`, `projection: OrchestrationV2ThreadProjection`, optional `historyCursor`, `hasMoreHistory`, `latestLocalTurnOrdinal`, `turnItemsOmitLocalVisible` |
  | `synchronized` | nothing |
  | `event` | `sequence`, `event: OrchestrationV2DomainEvent` |
- Ordering on the server is: snapshot, then the `synchronized` marker if requested, then live events
  after `snapshotSequence` (`apps/server/src/ws.ts:1015-1053`). With `afterSequence`, the server
  replays persisted events instead of sending a snapshot.
- The client decodes unknown event types and unknown turn-item types as `unknown-event` and skips
  them, advancing its cursor (`packages/contracts/src/orchestrationV2.ts:4431-4461`). A Rust server
  may therefore add event types without breaking clients.
- **`OrchestrationV2ThreadProjection`** has `thread` (`OrchestrationV2AppThread`), `runs`, `attempts`,
  `nodes`, `subagents`, `providerSessions`, `providerThreads`, `providerTurns`, `runtimeRequests`,
  `messages`, `plans`, `turnItems`, `checkpointScopes`, `checkpoints`, `contextHandoffs`,
  `contextTransfers`, `visibleTurnItems` (all arrays) and `updatedAt`. A projection with empty arrays
  is valid. See `fixtures/http/get-api-orchestration-thread-bounded.200.json`.
- **Domain events** share an envelope `{id: EventId, type, threadId, occurredAt, payload}`. There are
  50 types (`packages/contracts/src/orchestrationV2.ts:2197`):
  - `thread.*`: `created`, `archived`, `unarchived`, `deleted`, `settled`, `unsettled`, `snoozed`,
    `unsnoozed`, `pinned`, `unpinned`, `auto-settle-set`, `pin-reordered`, `active-reordered`,
    `tags-updated`, `visited`, `marked-unread`, `metadata-updated`, `pull-request-synced`,
    `issue-synced`, `runtime-mode-updated`, `interaction-mode-updated`, `model-selection-updated`,
    `provider-switched`, `guest-share-updated`, `pull-request-link-updated`, `visit-recorded`
  - `run.created`, `run.updated`, `run.background-work-cancelled`, `run.output-submitted`
  - `run-attempt.created`, `run-attempt.updated`, `node.updated`, `subagent.updated`
  - `provider-session.attached`, `provider-session.updated`, `provider-session.detached`,
    `provider-thread.updated`, `provider-turn.updated`
  - **`runtime-request.updated`** (approvals and questions), **`message.updated`**,
    **`turn-item.updated`** (streaming assistant text, tool calls and so on), `plan.updated`
  - `checkpoint-scope.created`, `checkpoint.captured`, `checkpoint.rollback-requested`
  - `context-handoff.updated`, `context-transfer.created`, `context-transfer.updated`

  The `payload` is generally the full updated record, for example `OrchestrationV2RuntimeRequest` for
  `runtime-request.updated`.
- **Turn-item types** (`packages/contracts/src/orchestrationV2.ts:1914`): `notification`,
  `user_message`, `assistant_message`, `reasoning`, `proposed_plan`, `todo_list`,
  `user_input_request`, `file_change`, `command_execution`, `file_search`, `web_search`,
  `approval_request`, `checkpoint`, `run_interrupt_request`, `run_interrupt_result`, `system_notice`,
  `error`, `compaction`, `handoff`, `fork`, `thread_created`, `secret_request`, `link_request`,
  `feedback_request`, `subagent`, `dynamic_tool`.
- **`OrchestrationV2RuntimeRequest`** (`packages/contracts/src/orchestrationV2.ts:1422-1446`):

  | field | type |
  |---|---|
  | `id` | `RuntimeRequestId` |
  | `nodeId` | `NodeId` |
  | `providerTurnId` | `ProviderTurnId\|null` |
  | `nativeRequestRef` | `OrchestrationV2ProviderRef\|null` |
  | `kind` | `"command"\|"file-read"\|"file-change"\|"mcp-elicitation"\|"permission"\|"dynamic_tool_call"\|"user_input"\|"auth_refresh"` |
  | `status` | `"pending"\|"resolved"\|"expired"\|"cancelled"` |
  | `responseCapability` | `{type:"live", providerSessionId, supportsFeedback?}` \| `{type:"message"}` \| `{type:"not_resumable", reason}` |
  | `createdAt` | ISO string |
  | `resolvedAt` | ISO string\|null |
  | `decision?`, `feedback?`, `answers?` | as in `runtime-request.respond` |

#### `orchestration.dispatchCommand` (unary, `orchestration:operate`*, `packages/contracts/src/rpc.ts:2140`)

- **Payload** `OrchestrationV2Command` is a union on `type` with 59 client-dispatchable commands
  (`packages/contracts/src/orchestrationV2.ts:3321`). Server-internal command types are rejected
  (`packages/contracts/src/rpc.test.ts:44-71`). Every command carries a client-chosen `commandId`
  (idempotency key) and usually `threadId`.
- **Success** `{"sequence": uint}`: the commit sequence. It means the intent was durably committed,
  not that the provider acted (`docs/internals/01_architecture.md` in t3code).
- **Error** `OrchestrationV2DispatchCommandError` `{commandId, commandType, message, detail?, cause?}`
  (`packages/contracts/src/orchestrationV2.ts:4489`), or `EnvironmentAuthorizationError`.
- The commands mobile needs for the core flows:

  | command | fields | source |
  |---|---|---|
  | `message.dispatch` (send) | **required:** `commandId`, `threadId`, `messageId` (client-generated), `text`, `attachments: ChatAttachment[]` (may be `[]`), `createdBy: "user"\|"agent"\|"system"`, `creationSource: "web"\|"mobile"\|"mcp"\|"provider"\|"server"`, `dispatchMode` (see below). **Optional:** `context`, `modelSelection`, `titleSeed`, `deliveryIntent: "auto"\|"steer"\|"restart"`, `explicitQueue: true`, `freshContext`, `outputSchema`, several `*ContinuationOfRunId`, and others. | `packages/contracts/src/orchestrationV2.ts:3620-3666` |
  | `runtime-request.respond` (approve or answer) | `commandId`, `threadId`, `requestId: RuntimeRequestId`, `decision?: "accept"\|"acceptForSession"\|"acceptAlways"\|"decline"\|"cancel"`, `feedback?`, `answers?: Record<string, any>` (user-input questions), `attachmentsByQuestionId?` | `packages/contracts/src/orchestrationV2.ts:3757-3766`, `packages/contracts/src/providerPolicy.ts:58-64` |
  | `thread.stop` (stop the thread) | `commandId`, `threadId`, `reason?`, `stopDelegatedTasks?` | `packages/contracts/src/orchestrationV2.ts:3322-3332` |
  | `run.interrupt` (interrupt one run) | `commandId`, `threadId`, `runId`, `reason?`, `holdQueue?` | `packages/contracts/src/orchestrationV2.ts:3707-3714` |
  | `thread.user-input.dismiss` | `commandId`, `threadId`, `requestId` | `:3767-3772` |
  | `thread.archive` / `thread.unarchive` / `thread.delete` / `thread.visit` | `commandId`, `threadId` (+ small extras) | `:3380-3485` |

  `dispatchMode` is one of:

  | `dispatchMode.type` | extra fields |
  |---|---|
  | `start_immediately` | none |
  | `queue_after_active` | none |
  | `steer_active` | `targetRunId` |
  | `restart_active` | `targetRunId` |
  | `defer_start` | `workspaceStrategy?` |

  Which mode the client picks depends on whether a run is active
  (`packages/client-runtime/src/state/composer-dispatch*`, **UNVERIFIED** in detail).
- **Extra scopes depending on the payload:** a provider sign-out prompt (trimmed, lowercased
  `/logout` with no attachments) also needs `providers:manage`
  (`apps/server/src/auth/RpcAuthorization.ts`, `sendsProviderSignOutPrompt`). A `queued-run.edit`
  that omits `attachments` keeps the queued ones, so `orchestration-v2/ThreadMessageIntake.ts`
  decides that case: denied when the queued message has none.

#### `orchestration.launchThread` (unary, `orchestration:operate`*, new thread)

- **Payload** `OrchestrationV2ThreadLaunchInput` (`packages/contracts/src/orchestrationV2.ts:4186-4208`):
  `commandId`, `projectId`, `title`, `modelSelection`, `runtimeMode`, `interactionMode`,
  `workspaceStrategy`. Optional: `threadId`, `creationSource`, `reuseExistingThread`, `generateTitle`,
  `initialMessage {messageId?, text, context?, attachments[]}`.
- **Success:** `{threadId, projection, resumed, sequence?}`.

---

## 4. Authentication and authorization

### 4.1 Model

The environment issues its own sessions (`docs/internals/04_environment-auth.md` in t3code):

1. A **bootstrap credential** (pairing code) is exchanged at `POST /oauth/token` for a scoped
   **access token**.
2. The access token is presented as a bearer token, as a DPoP-bound token, or as a cookie (web).
3. Bearer and DPoP clients mint short-lived **WS tickets** over HTTP, so long-lived tokens never
   appear in socket URLs.
4. **Every RPC checks its own scope** (§4.7).

The server's auth descriptor `ServerAuthDescriptor` (`packages/contracts/src/auth.ts:186-193`) appears
in `ServerConfig.auth` and in `/api/auth/session`:

- `policy`: `desktop-managed-local`, `loopback-browser`, `remote-reachable` or `unsafe-no-auth`.
  `remote-reachable` applies whenever the bind host is not loopback
  (`apps/server/src/auth/EnvironmentAuthPolicy.ts:22-27`).
  T3's desktop app changes the bind host by relaunching (confirm dialog "T3 Code will restart");
  Kiln moves the listener in place (`RunningServer::rebind`) and the policy follows the new host.
  Clients learn the new policy when they next read `ServerConfig` or `/api/auth/session`.
- `bootstrapMethods`: `desktop-bootstrap` and/or `one-time-token`.
- `sessionMethods`: `browser-session-cookie`, `bearer-access-token`, `dpop-access-token`.
- `sessionCookieName`.
- optional `serverUpdateScope`.

### 4.2 Pairing (how a client gets a bootstrap credential)

- **Code format:** 12 characters from `23456789ABCDEFGHJKLMNPQRSTUVWXYZ` (no 0/1/I/O), uniformly
  random (`packages/contracts/src/auth.ts:293-294`, `apps/server/src/auth/PairingGrantStore.ts:361-383`).
  A code is one-time and expires after **5 minutes** by default (`PairingGrantStore.ts:326`). Desktop
  bootstrap tokens last 24 h (`:344`). Agent-approval codes are prefixed, e.g. `AUTO-Q8RZ3NWD5KTC`
  (`packages/contracts/src/auth.ts:296-325`). Those are MCP-only and irrelevant to mobile.
- **Minting:** CLI `t3 auth pairing create`, the server's startup output, or
  `POST /api/auth/pairing-token` from an existing session with `access:write`. The body is
  `{label?, scopes?: AuthGrantScope[], access?, purpose?}` (`packages/contracts/src/auth.ts:519-531`)
  and the result `{id, credential, label?, expiresAt}`. A link can only delegate scopes the minting
  session holds. With no `scopes` it delegates the standard set (§4.8).
- **Link formats.** All of them carry the code in the URL **fragment**, so it never reaches a server
  log:

  | format | example |
  |---|---|
  | Server startup URL | `https://host:port/pair#token=Q8RZ3NWD5KTC` (`apps/server/src/auth/EnvironmentAuth.ts:1541-1552`) |
  | Mobile manual entry (host + code) | `https://host/#token=CODE` (`apps/mobile/src/features/connection/pairing.ts:33-47`) |
  | Hosted pairing URL | `https://<hosted web app>/…?host=<backend url>&label=<label>#token=CODE` (`packages/shared/src/remote.ts:176-190`). The hosted domain is **UNVERIFIED**. |
  | App link (QR / deep link) | `t3code://pair?pairingUrl=<url-encoded pairing URL>` (`packages/shared/src/remote.ts:193-203`). Scheme `t3code` or `t3code-<channel>`. |

  Parsers accept `#token=` first and fall back to `?token=` (`packages/shared/src/remote.ts:148-156`).
  A QR code holds either a pairing URL or the app link
  (`apps/mobile/src/features/connection/pairing.ts:78-95`).
- **Mobile pairing sequence** (`packages/client-runtime/src/connection/onboarding.ts:125-197`):
  1. Resolve `httpBaseUrl`/`wsBaseUrl` and the code from the link (`packages/shared/src/remote.ts:205-262`).
  2. `GET /.well-known/t3/environment`. Check `environmentId` against an expected one, if any, *before*
     spending the code. Check protocol compatibility (§5).
  3. If `descriptor.capabilities.accessTokenRenewal === true` and the device can sign (mobile always
     can), do a **DPoP exchange** (§4.5). Otherwise do a **bearer exchange**.
  4. Store the token, keyed by connection id `bearer:<environmentId>:<origin>`. The connection then
     follows §4.4.

### 4.3 Token exchange: `POST /oauth/token`

The request is form-encoded, RFC 8693 style (`packages/contracts/src/auth.ts:180-242`,
`packages/client-runtime/src/authorization/remote.ts:32-171`):

```
grant_type=urn:ietf:params:oauth:grant-type:token-exchange
subject_token=<pairing code>                        # or the current DPoP access token, for renewal
subject_token_type=urn:t3:params:oauth:token-type:environment-bootstrap
                  # or urn:ietf:params:oauth:token-type:access_token (renewal; DPoP only)
requested_token_type=urn:ietf:params:oauth:token-type:access_token
scope=<space-separated scopes>     # optional; narrows the grant. Not allowed when renewing.
client_label=iPhone                # optional display metadata
client_device_type=mobile          # desktop|mobile|tablet|bot|unknown
client_os=iOS                      # optional
```

Add the header `DPoP: <proof>` for a DPoP exchange or a renewal.

The response is `{access_token, issued_token_type: "urn:ietf:params:oauth:token-type:access_token", token_type: "Bearer"|"DPoP", expires_in: <seconds>, scope: "<space-separated>"}`
(`apps/server/src/auth/EnvironmentAuth.ts:1106-1121`). See `fixtures/http/post-oauth-token.*`.

Server rules (`apps/server/src/auth/http.ts:381-466`, `apps/server/src/auth/EnvironmentAuth.ts:1143-1217`):

- A `scope` that does not parse, or that has no known grant scopes left, fails with 400 `invalid_scope`.
  Granted scopes are the intersection of the requested and the granted. If nothing is left, the code
  is **not** consumed.
- An invalid or used code fails with 401 `invalid_credential`.
- A pending T3 Connect device approval fails with 403 `connect_approval_pending`.
- **Lifetimes:**

  | token | TTL |
  |---|---|
  | Bearer | **30 days** (`apps/server/src/auth/SessionStore.ts:492`) |
  | DPoP | **1 hour** (`apps/server/src/auth/EnvironmentAuth.ts:95`, `:1179-1184`) |

  A DPoP session that comes from a plain pairing link is **renewable** within a **30-day** window
  (`:96`, `:1171-1174`). T3 Connect, CLI, desktop and peer sessions never self-renew.
- **Renewal:** `subject_token_type=…:access_token`, `subject_token=<current token>`, with a DPoP proof
  from the bound key and no `scope` (`apps/server/src/auth/http.ts:412-423`). The server returns a new
  1 h token for the same session.
- Access tokens are opaque to clients. **For the Rust server's own implementation**, TS tokens are
  `base64url(JSON claims).base64url(HMAC-SHA256)` with a 32-byte server secret
  (`apps/server/src/auth/SessionStore.ts:491-525`, `:710-725`, `apps/server/src/auth/PayloadSigner.ts:8`):
  - session claims: `{v, kind:"session", sid, sub, scopes, method, jkt?, rtc?, plk?, rnw?, iat, exp}`
    in epoch **ms**;
  - ticket claims: `{v:1, kind:"websocket", sid, aud?, jkt?, iat, exp}`.

  Clients must not depend on this format.

### 4.4 Presenting credentials

- **HTTP:** `Authorization: Bearer <token>`. For DPoP, `Authorization: DPoP <token>` plus
  `DPoP: <proof>` (§4.5). Web browsers use the cookie `sessionCookieName`: `t3_session`,
  `t3_session_<port>` or `t3_session_<hash12>` (`apps/server/src/auth/utils.ts:18-44`).
  - Precedence is cookie, then Bearer, then DPoP, then legacy cookie
    (`apps/server/src/auth/EnvironmentAuth.ts:760-788`).
  - Cookie-authenticated requests with an `Origin` must be same-origin or from a trusted origin
    (`:800-823`).
  - A DPoP-bound token presented as Bearer is rejected, as is a non-bound token under `DPoP`. An
    invalid DPoP proof never falls back to bearer (`:884-934`).
- **WS ticket:** `POST /api/auth/websocket-ticket/rpc`, empty body, `Authorization: …`. The response
  is `{ticket, expiresAt}` (`fixtures/http/post-api-auth-websocket-ticket-rpc.200.json`).
  - TTL **5 minutes** (`apps/server/src/auth/SessionStore.ts:493`).
  - A ticket is stateless: it can be reused until it expires, and verification rechecks that the
    session is still live (`:1086-1140`).
  - Only `rpc` tickets of DPoP sessions are key-bound (`jkt`). Their upgrade proof's `jti` is
    consumed, which makes them effectively single-use
    (`apps/server/src/auth/EnvironmentAuth.ts:1553-1579`, `:1602-1619`).
  - If `/:use` answers 404, the client retries the bare path `/api/auth/websocket-ticket`
    (`packages/client-runtime/src/authorization/remote.ts:193-218`).
- **Connect sequence (bearer).** Mobile, each time it connects (`packages/client-runtime/src/connection/resolver.ts:290-343`):
  1. `GET /.well-known/t3/environment`. Check `environmentId` and the protocol.
  2. `POST /api/auth/websocket-ticket/rpc`.
  3. Open `wss://host/ws?wsTicket=…&clientSurface=mobile&…&orchestrationProtocol=2&clientCapabilities=settingsSecretReferences,httpUsageLimitSources&frameParts=1`.
  4. Send `subscribeServerConfig` (§3.2).

  The TLS socket opens with a 15 s timeout (`packages/client-runtime/src/rpc/session.ts:54`).

### 4.5 DPoP (RFC 9449 subset)

**Proof JWT** (client: `packages/client-runtime/src/relay/dpopProof.ts:44-66`; server verifier:
`packages/shared/src/dpop.ts:123-205`, `apps/server/src/auth/dpop.ts:57-131`):

- Compact JWS, ES256 over P-256.
- **Header:** exactly `{"typ":"dpop+jwt","alg":"ES256","jwk":{"kty":"EC","crv":"P-256","x":"<b64url 32B>","y":"<b64url 32B>"}}`.
  A private `d` is rejected. Extra JWK members are tolerated by the decoder
  (`packages/shared/src/dpop.ts:39-50`; `d` is `optionalKey(Never)`).
- **Payload:**

  | claim | value |
  |---|---|
  | `htm` | HTTP method, upper-case |
  | `htu` | Request URL with query and fragment removed, serialized by WHATWG `URL`, e.g. `https://host:3773/oauth/token` (`packages/shared/src/dpopCommon.ts:11-20`) |
  | `jti` | UUID v4 |
  | `iat` | Integer epoch **seconds** |
  | `ath` | `base64url(SHA-256(access token or ticket))`, present **only** when presenting a token |

- **Signature:** raw `r‖s` (64 bytes), base64url, over the ASCII `header.payload`. This is standard
  JWS ES256.
- **Thumbprint (RFC 7638):** `base64url(SHA-256('{"crv":"P-256","kty":"EC","x":"…","y":"…"}'))`, keys in
  code-unit order, no whitespace (`packages/shared/src/dpop.ts:88-104`). The session stores it as `jkt`.

**Server validation, in order:**

1. The proof is present.
2. It is three segments.
3. Header and payload decode.
4. The thumbprint equals the session's `jkt`, if one is expected (`key_mismatch`).
5. `htm` equals the method, case-insensitively (`request_mismatch`).
6. `htu` equals the normalized server-side request URL, which honors `X-Forwarded-Proto: https`
   (`request_mismatch`).
7. `ath` matches, if a token is expected (`token_mismatch`).
8. The signature verifies (`invalid_proof`).
9. `|now − iat| ≤ 300 s` (`time_window`) (`packages/shared/src/dpop.ts:19`).
10. **Replay:** the key `sha256(thumbprint:jti)` must be new. The server records it in its secret store
    (`replay`) (`apps/server/src/auth/dpop.ts:86-131`). The bootstrap exchange checks the proof
    without recording it (`apps/server/src/auth/http.ts:393`).

Failures are 401 `EnvironmentAuthInvalidError` with `dpopFailureReason` set to one of
`time_window`, `key_mismatch`, `request_mismatch`, `token_mismatch`, `invalid_proof` or `replay`
(`apps/server/src/auth/dpop.ts:24-41`, `packages/contracts/src/baseSchemas.ts:68-76`).

**Where proofs go:**

| Request | `htm` | `htu` | `ath` | Carried in |
|---|---|---|---|---|
| Bootstrap exchange / renewal | `POST` | `<http base>/oauth/token` | no | `DPoP` header |
| Authenticated HTTP | method | request URL | hash(access token) | `DPoP` header, with `Authorization: DPoP <token>` |
| Ticket mint | `POST` | `<http base>/api/auth/websocket-ticket/rpc` | hash(access token) | `DPoP` header |
| WS upgrade | `GET` | `https://<host>/ws` (`http://` for `ws:`) | hash(**ticket**) | `dpop` query parameter (`packages/client-runtime/src/authorization/remote.ts:347-354`) |

**Renewal.** The client renews 60 s before expiry (`packages/client-runtime/src/connection/model.ts:145`,
`packages/client-runtime/src/authorization/service.ts:559-605`, `:785-812`). Live sockets are **not**
re-authenticated. The server moves a socket to the newest session of the same proof key, so it
survives the old token's expiry (`apps/server/src/auth/SessionStore.ts:569-571`).

### 4.6 What mobile uses

- **Direct pairing:** DPoP if the server advertises `capabilities.accessTokenRenewal: true`, bearer
  otherwise (`packages/client-runtime/src/connection/onboarding.ts:166-197`). The key is
  P-256 in the secure store or native keychain (`apps/mobile/src/features/cloud/dpop.ts`). A
  **minimal Rust server can omit `accessTokenRenewal`** and support only bearer tokens with a 30-day
  TTL. Mobile will then pair with bearer.
- **T3 Connect:** DPoP always. Not needed for the minimal subset (§6.3).
- Mobile never uses cookies.

### 4.7 Scopes and per-RPC authorization

**Scope literals** (`packages/contracts/src/auth.ts:31-72`):

| scope | |
|---|---|
| `orchestration:read` | |
| `orchestration:operate` | |
| `settings:write` | |
| `providers:manage` | |
| `environment:maintain` | |
| `preview:operate` | |
| `diagnostics:read` | |
| `terminal:read` | |
| `terminal:operate` | |
| `filesystem:read` | |
| `filesystem:write` | |
| `review:write` | Retired: decodes, grants nothing, never granted |
| `source-control:write` | |
| `access:read` | |
| `access:write` | |
| `relay:read` | |
| `relay:write` | |
| `relay:configure` | |

**Default grant** (`AuthStandardClientScopes`, `packages/contracts/src/auth.ts:156-173`): every
scope above except `review:write` and `relay:configure`. The administrative set adds
`relay:configure`.

**Legacy compatibility.** Auth responses return two fields:

- `permissions`: the exact list.
- `scopes`: only the 8 "legacy" scopes, `orchestration:read`, `orchestration:operate`,
  `terminal:operate`, `review:write`, `access:read`, `access:write`, `relay:read` and `relay:write`
  (`packages/contracts/src/auth.ts:82-100`).

Clients prefer `permissions` when it is present. Old servers send only `scopes`, and clients infer
child scopes from their parents (`:103-143`). A scope denial reports both `requiredScope`, which
falls back to the legacy parent, and `requiredPermission`, which is exact (`:116-125`).

**Per-RPC check.** Middleware `RpcScopeAuthorization` (`packages/contracts/src/rpc.ts:2502`) runs
before every handler (`apps/server/src/auth/RpcAuthorization.ts:370-382`). When the session lacks a
scope, the server answers:

```json
{"_tag":"Exit","requestId":N,"exit":{"_tag":"Failure","cause":[{"_tag":"Fail","error":{"_tag":"EnvironmentAuthorizationError","message":"The authenticated token is missing required scope: <scope>.","requiredScope":"<legacy>","requiredPermission":"<exact>"}}]}}
```

The static map is `RPC_REQUIRED_SCOPES` (`apps/server/src/auth/RpcAuthorization.ts:45-249`) merged
with `CLIENT_GUARDED_RPC_SCOPES` (`packages/contracts/src/clientRpcPermissions.ts:21-110`). It is
reproduced per method in `rpc-catalogue.md`.

**Payload-dependent extra scopes** (`apps/server/src/auth/RpcAuthorization.ts:319-364`,
`packages/contracts/src/clientRpcPermissions.ts:115-147`):

| method | condition | required scopes |
|---|---|---|
| `server.updateSettings` | always | computed from the patch |
| `projects.mutate` | `project.create` / `project.update` with `scripts` (also `[]`) | + `settings:write` |
| `assets.createUrl` | file resources | `filesystem:read` |
| `secrets.answerRequest` | `answer.type:"reference"` | + `providers:manage` |
| `server.retryResourceTelemetry` | always | `environment:maintain` + `diagnostics:read` |
| `device.easAccount`, `device.simlockIdentity`, `server.listTextGeneratorModels` | payload carries a secret reference | `settings:write` + `providers:manage` |
| `git.preparePullRequestThread` | worktree mode with a thread | + `orchestration:operate` |
| `git.runStackedAction` | PR actions with a thread | + `orchestration:read` |
| `peerLinks.pairLink` | always | + the scopes of the requested access |
| `guestShare.create` | always | `access:write` + `orchestration:read` |
| `server.checkSecretSource` | always | `settings:write` + `providers:manage` |
| `orchestration.dispatchCommand`, `orchestration.launchThread` | the prompt looks like a provider sign-out | + `providers:manage` |

---

## 5. Version and capability negotiation

There is no handshake message. Negotiation works through four channels.

1. **Orchestration protocol version.** The constant is `ORCHESTRATION_PROTOCOL_VERSION = 2`
   (`packages/contracts/src/environment.ts:13-16`).
   - The descriptor carries `orchestrationProtocolVersion`. If absent it means `1`.
   - The client blocks unless it equals 2. If the server is older and can self-update, the client
     offers an update (`packages/client-runtime/src/connection/compatibility.ts:14-49`).
   - The socket requires `?orchestrationProtocol=2`, otherwise 426 (§1.3).
   - Orchestration HTTP routes require `x-t3-orchestration-protocol: 2`.
2. **Server capabilities.** `ExecutionEnvironmentDescriptor.capabilities`
   (`packages/contracts/src/environment.ts:88-224`) has `repositoryIdentity: bool` (decodes with
   default `false`) and about 90 optional flags. **Absent means unsupported.** Clients hide features
   accordingly. The real server's set is at `apps/server/src/environment/ServerEnvironment.ts:213-300`.
   Flags the mobile connect path reads:

   | flag | effect |
   |---|---|
   | `accessTokenRenewal` | DPoP vs bearer pairing |
   | `connectionProbe` | |
   | `serverSelfUpdate` + `desktopAppUpdate` | update offer |

   Feature screens read many more, for example `attachmentUploads`, `fileAttachments.maxUploadBytes`,
   `threadForceStop` and `threadSnooze`.
3. **ServerConfig feature flags.** Optional booleans on `ServerConfig`:
   `shellThreadFamilies`, `shellOlderSettled`, `shellResumeCompletionMarker`,
   `threadResumeCompletionMarker`, `threadSnapshotPagination`, `threadFind`,
   `threadFindProgressive` and so on (`packages/contracts/src/server.ts:760-787`). Clients send the
   matching input keys only when a flag is set. For example, `threadSnapshotPagination` lets the
   thread view skip the HTTP bounded snapshot (`packages/client-runtime/src/state/threads.ts:1117-1123`).
4. **Client capabilities.** The socket's `clientCapabilities` list
   (`settingsSecretReferences`, `httpUsageLimitSources`), and per-method opt-in keys in payloads
   (`accept*`, `*OnDemand`, `requestCompletionMarker`). The server must not use a newer wire shape
   unless the client asked for it.

`serverVersion` (e.g. `0.1.13`) is informational: update UI and diagnostics. `databaseMigration` is
diagnostics.

**What mobile requires to treat a server as compatible.**

| requirement | |
|---|---|
| (a) | `GET /.well-known/t3/environment` decodes as `ExecutionEnvironmentDescriptor`, with `orchestrationProtocolVersion: 2` |
| (b) | its `environmentId` matches the saved one on reconnect (`packages/client-runtime/src/connection/resolver.ts:320`) |
| (c) | `/oauth/token` and ticket minting work |
| (d) | `/ws` accepts `orchestrationProtocol=2` |
| (e) | the first `subscribeServerConfig` item is a decodable `snapshot` whose `config.environment.environmentId` matches |

Everything after that is per-feature.

---

## 6. Environment identity, discovery, relay

### 6.1 Identity

`environmentId` is a UUID v4 generated once and persisted in the server's state directory
(`serverConfig.environmentIdPath`). Publication is atomic, so concurrent initializers agree
(`apps/server/src/environment/ServerEnvironment.ts:100-181`). It survives restarts and address
changes. Clients key everything by it: credentials, caches and connection ids. They refuse an
address that answers with a different id (`docs/internals/05_remote.md` in t3code).

`label` is derived from the host or cwd. `platform` is `{os: darwin|linux|windows|unknown, arch: arm64|x64|other, machine?}`
(`packages/contracts/src/environment.ts:25-53`).

### 6.2 Discovery

There is **no mDNS/Bonjour advertisement or browsing**. The only `mdns` in the server is a
`<hostname>.local` *open-target* hint (`apps/server/src/environment/RemoteOpenTargets.ts:77-82`).
Clients find environments by:

- pairing link, QR code or app link (§4.2);
- typing host and code;
- **T3 Connect** listing for signed-in accounts;
- SSH provisioning (desktop only).

Tailscale only supplies an address. `ServerConfig.directEndpoints` and `remoteOpenTargets` are
untrusted hints. The iOS app declares `NSLocalNetworkUsageDescription` for LAN and tailnet access
(`apps/mobile/app.config.ts:285`).

### 6.3 T3 Connect relay (brief)

A Clerk-authenticated relay (`infra/relay`) links environments to accounts and allocates managed
tunnels. Clients reach the environment's tunnel hostname **directly over the same HTTP/WS protocol**;
the relay is not in the data path (`docs/internals/06_t3-connect.md` in t3code). For a relay
connection:

1. The relay asks the environment, via `POST /api/t3-connect/mint-credential` with signed relay
   proofs, to mint a one-time bootstrap credential bound to the client's DPoP key.
2. The client redeems it at `/oauth/token` with a DPoP proof (§4.3).

**To skip the relay:**

- do not implement `/api/connect/*` or `/api/t3-connect/*`;
- leave the relay capability flags unset;
- give `relay:*` scopes no meaning.

Mobile's direct pairing path never touches the relay, and works without a T3 Connect sign-in.

---

## 7. Recommended minimal subset

**Goal:** the mobile app can pair, connect, list projects and threads, view a thread live, send a
message, approve requests and stop a turn.

**HTTP:**

| # | route | notes |
|---|---|---|
| 1 | `GET /.well-known/t3/environment` | `orchestrationProtocolVersion: 2`. `capabilities: {repositoryIdentity:true, connectionProbe:true}` (project shells carry `repositoryIdentity`, resolved from git remotes and enriched on the way out; never stored). Add `accessTokenRenewal` only once DPoP is implemented. |
| 2 | `POST /oauth/token` | Bootstrap → Bearer, form-encoded. 12-character one-time codes, 5-min TTL. 30-day opaque tokens. |
| 3 | `POST /api/auth/websocket-ticket/rpc` | Also the bare `/api/auth/websocket-ticket`. 5-minute ticket. |
| 4 | `GET /api/auth/session` | Lets the client read its permissions. |
| 5 | `GET /ws` | §1.3 and §2. |
| 6 | `GET /api/orchestration/shell`, `GET /api/orchestration/threads/:id/bounded`, `GET /api/orchestration/threads/:id/history` | Strongly recommended (see below). |

On route 6: the client falls back to a socket snapshot when the shell route fails, and when the
bounded route fails with anything **other than** a structured `EnvironmentResourceNotFoundError`
(`packages/client-runtime/src/state/shellSnapshotHttp.ts:35-40`,
`packages/client-runtime/src/state/boundedThreadSnapshotHttp.ts:59-62`). So until these exist, answer
**501 with no `_tag` body**. Reserve the structured 404 `EnvironmentResourceNotFoundError` for threads
that really do not exist, because the client treats it as "thread missing". History paging (`hasMoreHistory: false`) can be stubbed by
always returning complete projections.

**WebSocket RPC:**

| # | method | requirement |
|---|---|---|
| 1 | Effect framing | `Request`/`Chunk`/`Exit`/`Ack`/`Interrupt`/`Ping`/`Pong`/`Defect`; per-stream ack credit; 20 s heartbeat Pong; optional `frameParts` splitting. |
| 2 | `subscribeServerConfig` | Snapshot first. A minimal config like `fixtures/ws/server-config-snapshot.event.json`. Later `settingsUpdated` and `providerStatuses` as state changes. |
| 3 | `server.probe` | |
| 4 | `subscribeServerLifecycle` | One `welcome` event, then idle. |
| 5 | `orchestration.subscribeShell` | Snapshot, then `synchronized`, then `project.*`/`thread.*` updates. Honor `afterSequence` replay, or ignore it and always send a snapshot. **UNVERIFIED** whether a snapshot answer to an `afterSequence` request is accepted. The fallback-safe choice is to answer `snapshot-required` only when `httpSnapshotFallback` was set. |
| 6 | `orchestration.subscribeThread` | Snapshot, then `synchronized`, then `event`s. The core events for a live view are `message.updated`, `turn-item.updated`, `run.created`/`run.updated`, `runtime-request.updated`, `thread.metadata-updated`. |
| 7 | `orchestration.dispatchCommand` | At least `message.dispatch`, `runtime-request.respond`, `thread.stop`, `run.interrupt`, `thread.user-input.dismiss`, `thread.visit` and `thread.archive`. Other types answer `Exit Fail OrchestrationV2DispatchCommandError`. |
| 8 | `orchestration.launchThread` | New threads. |
| 9 | every other method | `Exit Die "Unknown request tag: <tag>"`. This is the same as TS for unknown methods. A typed `Fail` is nicer where the error schema allows one. |

**Rust client → real TS server** checklist:

| # | requirement |
|---|---|
| 1 | Send `orchestrationProtocol=2` on `/ws` and `x-t3-orchestration-protocol: 2` on orchestration HTTP. |
| 2 | Mint a fresh `rpc` ticket per socket. |
| 3 | **Ack every Chunk**, or streams stall. |
| 4 | Ping at least every ~15 s, and treat 15–25 s without frames as dead. |
| 5 | Omit `frameParts`, or reassemble parts. |
| 6 | Omit every `accept*` opt-in and `acceptCompactIds` unless implemented. |
| 7 | Decode with unknown-field and unknown-enum tolerance, and treat `null` as absent for `optional` fields. |
| 8 | Wait for the config snapshot before issuing other calls. |

**Test material:**

- `fixtures/ws/mobile-session.json` is an annotated, ordered frame trace of exactly this flow:
  config, probe, lifecycle, shell, thread, approval event, approve, send, stop, unsubscribe. The
  `.jsonl` version is greppable.
- `fixtures/http/*` holds the matching HTTP bodies.
- Every payload in them was encoded and decoded with T3 Code's own codecs
  (`tools/build-protocol-fixtures.mjs`). They are suitable as golden tests for serde types generated
  from `schemas/ws-rpc.schema.json`.

---

## 8. Open questions (UNVERIFIED)

| # | question |
|---|---|
| 1 | Whether the TS client tolerates unsolicited `subscribeServerConfig` event types it did not opt into (§3.3). |
| 2 | Whether a shell or thread `snapshot` answering an `afterSequence` request is accepted by the client's state machine. It is decodable, but the state machine was not checked. |
| 3 | Android WebSocket permessage-deflate offer. |
| 4 | The exact `dispatchMode` choice logic in the composer. |
| 5 | The hosted pairing page's domain. |
| 6 | Whether anything in T3 handlers reads the upgrade headers that the server merges into `Request.headers`. |

These are best settled with a protocol capture against a real server and app. Do not run it against
`~/.t3/userdata`. A recording proxy on `/ws` can diff against `fixtures/ws/mobile-session.json`.
