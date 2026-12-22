# Regenerating the protocol reference

These scripts regenerate `../schemas/*`, `../rpc-catalogue.md` and `../fixtures/*` from a T3 Code
checkout. They load T3 Code's real `packages/contracts` under Node's type stripping (Node ≥ 22.18),
using a scratch copy and only the `effect` npm package. Nothing runs inside the T3 Code checkout.

```sh
docs/reference/tools/regenerate.sh /path/to/t3code
```

| script | does |
|---|---|
| `mobile-reachability.py` | Walks `apps/mobile/src` imports, including `@t3tools/client-runtime/*` package exports. It lists every `WS_METHODS.*` / `ORCHESTRATION_V2_WS_METHODS.*` reference in reachable files. The result is file-level, so it over-approximates. |
| `generate-protocol-schemas.mjs` | `Schema.toJsonSchemaDocument` (wire/encoded form) for every RPC in `WsRpcGroup` and every `EnvironmentHttpApi` endpoint. Every exported contracts schema is included as a `type:<Name>` entry. It also writes per-method scope, stream kind and definition-site indexes. |
| `postprocess-schema.py` | Replaces inline subtrees that equal exactly one named contracts type with `$ref`s. Effect's JSON codec drops identifiers on rebuilt nodes, for example structs containing dates. The script then moves the types into `$defs`. |
| `render-catalogue.py` | Writes `rpc-catalogue.md` from the index and the processed schema. |
| `build-protocol-fixtures.mjs` | Writes HTTP and WS fixtures. Every value is encoded **and decoded back** with `Schema.toCodecJson` of the real schema. A fixture that drifts from the contracts fails here. |

Effect's RPC framing (`effect/rpc`: `RpcMessage`, `RpcServer`, `RpcClient`, `RpcSerialization`) was
read from the same npm tarball's `src/` (`effect@<version>/src/rpc/*.ts`).
