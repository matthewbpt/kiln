// Regenerates docs/reference/schemas/* and docs/reference/rpc-catalogue.md from a T3 Code checkout.
//
// Setup (never inside the T3 Code checkout itself):
//   mkdir work && cd work && echo '{"type":"module","private":true}' > package.json
//   npm install --ignore-scripts effect@<version pinned in t3code pnpm-workspace.yaml catalog>
//   mkdir packages && cp -R <t3code>/packages/contracts packages/
//   cp <this file> . && node generate-protocol-schemas.mjs <t3code> <mobile-methods.json> <docs/reference>
// mobile-methods.json comes from mobile-reachability.py. Then run postprocess-schema.py on both
// schema files and render-catalogue.py (see docs/reference/tools/regenerate.sh).
import * as Schema from "effect/Schema";
import * as RpcSchema from "effect/rpc/RpcSchema";
import fs from "node:fs";
import path from "node:path";

const [root, mobilePath, outDir] = process.argv.slice(2);
const contractsDir = "./packages/contracts/src";

// 1. Name every exported contracts schema so shared shapes become $defs (docs only; mutates AST annotations).
// Effect's own schemas (Schema.String, ...) are shared by aliases such as `IsoDateTime = Schema.String`;
// naming those would rename every plain string. Never name an AST Effect itself exports.
const builtinAsts = new Set(Object.values(Schema).filter((v) => Schema.isSchema(v)).map((v) => v.ast));
const seenAst = new Set();
const namedTypes = {}; // export name -> schema, for the structural $ref pass in postprocess-schema.py
for (const f of fs.readdirSync(contractsDir).filter((f) => f.endsWith(".ts") && !f.includes(".test.") && !f.includes("testkit")).sort()) {
  const mod = await import("./" + path.join(contractsDir, f));
  for (const [name, v] of Object.entries(mod)) {
    if (!Schema.isSchema(v) || seenAst.has(v.ast) || builtinAsts.has(v.ast)) continue;
    seenAst.add(v.ast);
    namedTypes[name] = v;
    if (!v.ast.annotations?.identifier) v.ast.annotations = { ...(v.ast.annotations ?? {}), identifier: name };
  }
}
const typeFields = {};
for (const [name, v] of Object.entries(namedTypes)) {
  try { Schema.toJsonSchemaDocument(v); typeFields[`type:${name}`] = Schema.optionalKey(v); } catch { /* not JSON-representable */ }
}
const rpc = await import(contractsDir + "/rpc.ts");
const o2 = await import(contractsDir + "/orchestrationV2.ts");
const auth = await import(contractsDir + "/auth.ts");
const http = await import(contractsDir + "/environmentHttp.ts");
const mobile = JSON.parse(fs.readFileSync(mobilePath, "utf8"));

const keyOf = {};
for (const [k, v] of Object.entries(rpc.WS_METHODS)) keyOf[v] = `WS_METHODS.${k}`;
for (const [k, v] of Object.entries(o2.ORCHESTRATION_V2_WS_METHODS)) keyOf[v] = `ORCHESTRATION_V2_WS_METHODS.${k}`;

const lineOf = (text, index) => text.slice(0, index).split("\n").length;
const defLine = {};
for (const rel of ["packages/contracts/src/rpc.ts", "packages/contracts/src/orchestrationV2.ts"]) {
  const text = fs.readFileSync(path.join(root, rel), "utf8");
  for (const m of text.matchAll(/Rpc\.make\(\s*(WS_METHODS|ORCHESTRATION_V2_WS_METHODS)\.(\w+)/g))
    defLine[`${m[1]}.${m[2]}`] = `${rel}:${lineOf(text, m.index)}`;
}
const scopeConst = Object.fromEntries(Object.entries(auth).filter(([k, v]) => /^Auth\w+Scope$/.test(k) && typeof v === "string"));
const scopeOf = {};
for (const rel of ["apps/server/src/auth/RpcAuthorization.ts", "packages/contracts/src/clientRpcPermissions.ts"]) {
  const text = fs.readFileSync(path.join(root, rel), "utf8");
  for (const m of text.matchAll(/\[(WS_METHODS|ORCHESTRATION_V2_WS_METHODS)\.(\w+)\]:\s*(Auth\w+Scope)/g)) {
    const k = `${m[1]}.${m[2]}`;
    scopeOf[k] ??= { scope: scopeConst[m[3]], at: `${rel}:${lineOf(text, m.index)}` };
  }
}
// Payload-dependent extra scopes: apps/server/src/auth/RpcAuthorization.ts requiredScopesForRpcCall
// and packages/contracts/src/clientRpcPermissions.ts clientRpcRequiredScopes.
const dynamic = new Set(["server.retryResourceTelemetry", "assets.createUrl", "server.updateSettings", "device.simlockIdentity",
  "device.easAccount", "server.listTextGeneratorModels", "secrets.answerRequest", "projects.mutate", "git.preparePullRequestThread",
  "git.runStackedAction", "peerLinks.pairLink", "guestShare.create", "server.checkSecretSource", "orchestration.dispatchCommand",
  "orchestration.launchThread"]);

// 2. WebSocket RPC schemas: one document, shared $defs.
const rpcFields = {};
const rows = [];
for (const [tag, r] of rpc.WsRpcGroup.requests) {
  const stream = RpcSchema.isStreamSchema(r.successSchema);
  const ss = stream ? RpcSchema.getStreamSchemas(r.successSchema).value : undefined;
  const errors = [...new Set([r.errorSchema, ...(stream ? [ss.error] : []), ...[...r.middlewares].map((m) => m.error)])];
  rpcFields[tag] = Schema.Struct({ payload: r.payloadSchema, success: stream ? ss.success : r.successSchema, error: Schema.Union(errors) });
  const ref = keyOf[tag];
  rows.push({ method: tag, constant: ref, kind: stream ? "stream" : "unary", requiredScope: scopeOf[ref]?.scope ?? null,
    scopeDeclaredAt: scopeOf[ref]?.at ?? null, scopeDependsOnPayload: dynamic.has(tag), definedAt: defLine[ref] ?? null,
    mobileReachable: Boolean(mobile[ref]) });
}
const rpcDoc = Schema.toJsonSchemaDocument(Schema.Struct({ ...rpcFields, ...typeFields }));

// 3. HTTP API schemas.
const httpFields = {};
const httpRows = [];
const asArr = (v) => (v === undefined ? [] : v instanceof Set ? [...v] : v instanceof Map ? [...v.values()].flatMap((entry) => (entry?.schemas ? [...Object.values(entry.schemas)] : asArr(entry))) : [v]);
for (const [group, g] of Object.entries(http.EnvironmentHttpApi.groups)) {
  for (const [name, e] of Object.entries(g.endpoints)) {
    const parts = {};
    for (const k of ["params", "query", "headers"]) if (e[k]) parts[k] = e[k];
    const payload = asArr(e.payload);
    if (payload.length) parts.payload = payload.length === 1 ? payload[0] : Schema.Union(payload);
    const success = asArr(e.success);
    if (success.length) parts.success = success.length === 1 ? success[0] : Schema.Union(success);
    const error = asArr(e.error);
    if (error.length) parts.error = Schema.Union(error);
    const key = `${e.method} ${e.path}`;
    for (const [k, v] of Object.entries(parts)) {
      try { Schema.toJsonSchemaDocument(v); } catch (err) { console.warn(`skip ${key} ${k}: ${err.message}`); delete parts[k]; }
    }
    httpFields[key] = Schema.Struct(parts);
    httpRows.push({ group, name, method: e.method, path: e.path,
      payloadContentTypes: e.payload instanceof Map ? [...e.payload.keys()] : [],
      middlewares: [...(e.middlewares ?? [])].map((m) => m.key ?? "?") });
  }
}
const httpDoc = Schema.toJsonSchemaDocument(Schema.Struct({ ...httpFields, ...typeFields }));

fs.mkdirSync(path.join(outDir, "schemas"), { recursive: true });
fs.writeFileSync(path.join(outDir, "schemas", "ws-rpc.schema.json"), JSON.stringify(rpcDoc) + "\n");
fs.writeFileSync(path.join(outDir, "schemas", "http-api.schema.json"), JSON.stringify(httpDoc) + "\n");
fs.writeFileSync(path.join(outDir, "schemas", "ws-rpc-index.json"), JSON.stringify(rows, null, 1) + "\n");
fs.writeFileSync(path.join(outDir, "schemas", "http-api-index.json"), JSON.stringify(httpRows, null, 1) + "\n");

// 4. The Markdown catalogue is rendered by render-catalogue.py after postprocess-schema.py.
console.log(`${rows.length} RPCs, ${httpRows.length} HTTP endpoints, ${Object.keys(rpcDoc.definitions).length} rpc defs`);
