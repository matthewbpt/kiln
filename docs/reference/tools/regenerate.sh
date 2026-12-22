#!/usr/bin/env bash
# Regenerates ../schemas/*, ../rpc-catalogue.md and ../fixtures/* from a T3 Code checkout:
#
#   docs/reference/tools/regenerate.sh /path/to/t3code      # the checkout is only read
#
# It loads T3's real packages/contracts under Node's type stripping (Node >= 22.18), in a scratch
# folder with only the `effect` npm package; nothing runs inside the checkout.
#   mobile-reachability.py      the RPC methods reachable from apps/mobile (file-level, over-approximates)
#   generate-protocol-schemas   JSON Schema (wire form) for every RPC and HTTP endpoint, plus indexes
#   postprocess-schema.py       inline subtrees equal to one named contracts type become $refs
#   render-catalogue.py         writes rpc-catalogue.md from the index and the processed schema
#   build-protocol-fixtures     HTTP and WS fixtures, each encoded and decoded back with the real
#                               schema, so a fixture that drifts from the contracts fails here
set -euo pipefail

T3="$(cd "${1:?usage: $0 /path/to/t3code}" && pwd)"
TOOLS="$(cd "$(dirname "$0")" && pwd)"
REF="$(dirname "$TOOLS")"
EFFECT=$(grep -E '^  effect:' "$T3/pnpm-workspace.yaml" | awk '{print $2}')

python3 -I "$TOOLS/mobile-reachability.py" "$T3" "$REF/schemas/mobile-reachable-methods.json"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"
echo '{"type":"module","private":true}' > package.json
npm install --ignore-scripts --no-audit --no-fund "effect@$EFFECT"
mkdir -p packages/client-runtime/src/state node_modules/@t3tools
cp -R "$T3/packages/contracts" "$T3/packages/shared" packages/
cp "$T3/packages/client-runtime/src/state/orchestrationV2TestFixtures.ts" packages/client-runtime/src/state/
ln -s ../../packages/contracts node_modules/@t3tools/contracts
ln -s ../../packages/shared node_modules/@t3tools/shared
cp "$TOOLS"/*.mjs .

node generate-protocol-schemas.mjs "$T3" "$REF/schemas/mobile-reachable-methods.json" "$REF"
for f in ws-rpc http-api; do
  python3 -I "$TOOLS/postprocess-schema.py" "$REF/schemas/$f.schema.json" "$REF/schemas/$f.schema.json"
done
python3 -I "$TOOLS/render-catalogue.py" "$REF"
node build-protocol-fixtures.mjs "$REF/fixtures"
