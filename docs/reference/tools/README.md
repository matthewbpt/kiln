# Regenerating the protocol reference

These scripts regenerate `../schemas/*`, `../rpc-catalogue.md` and `../fixtures/*` from a T3 Code
checkout. They load T3 Code's real `packages/contracts` under Node's type stripping (Node ≥ 22.18),
using a scratch copy and only the `effect` npm package. Nothing runs inside the T3 Code checkout.

```sh
T3=/path/to/t3code                  # read-only
REF=/path/to/t3-rust/docs/reference
EFFECT=$(grep -E '^  effect:' "$T3/pnpm-workspace.yaml" | awk '{print $2}')   # 4.1.6 at the pinned commit

python3 -I "$REF/tools/mobile-reachability.py" "$T3" "$REF/schemas/mobile-reachable-methods.json"

WORK=$(mktemp -d) && cd "$WORK"
echo '{"type":"module","private":true}' > package.json
npm install --ignore-scripts --no-audit --no-fund "effect@$EFFECT"
mkdir -p packages/client-runtime/src/state node_modules/@t3tools
cp -R "$T3/packages/contracts" "$T3/packages/shared" packages/
cp "$T3/packages/client-runtime/src/state/orchestrationV2TestFixtures.ts" packages/client-runtime/src/state/
ln -s ../../packages/contracts node_modules/@t3tools/contracts
ln -s ../../packages/shared node_modules/@t3tools/shared
cp "$REF"/tools/*.mjs .

node generate-protocol-schemas.mjs "$T3" "$REF/schemas/mobile-reachable-methods.json" "$REF"
for f in ws-rpc http-api; do
  python3 -I "$REF/tools/postprocess-schema.py" "$REF/schemas/$f.schema.json" "$REF/schemas/$f.schema.json"
done
python3 -I "$REF/tools/render-catalogue.py" "$REF"
node build-protocol-fixtures.mjs "$REF/fixtures"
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
