"""Structural $ref pass for generate-protocol-schemas.mjs output.

The document's top-level properties are "<rpc method>" / "<METHOD path>" entries plus one
"type:<ExportName>" entry per exported contracts schema. Every inline subtree that is identical to
exactly one named type's schema becomes {"$ref": "#/$defs/<ExportName>"}; the type entries are then
moved into $defs. Tiny shapes (plain strings, ids) and shapes shared by several names are left
inline, since no single name is right for them.
Usage: python3 -I postprocess-schema.py <in.json> <out.json>
"""
import json, sys

doc = json.load(open(sys.argv[1]))
props = doc["schema"]["properties"]
defs = doc["definitions"]
canon = lambda v: json.dumps(v, sort_keys=True, separators=(",", ":"))

candidates = {}
for key, value in props.items():
    if not key.startswith("type:") or "$ref" in value:
        continue
    c = canon(value)
    if len(c) < 80:
        continue
    candidates.setdefault(c, []).append(key[5:])
by_canon = {c: names[0] for c, names in candidates.items() if len(names) == 1 and names[0] not in defs}

def walk(node, skip_root_canon=None):
    if isinstance(node, dict):
        c = canon(node)
        if c != skip_root_canon and c in by_canon:
            return {"$ref": "#/$defs/" + by_canon[c]}
        return {k: walk(v) for k, v in node.items()}
    if isinstance(node, list):
        return [walk(v) for v in node]
    return node

new_defs = {k: walk(v, canon(v)) for k, v in defs.items()}
for c, name in by_canon.items():
    new_defs[name] = walk(json.loads(c), c)
type_refs = {}
new_props = {}
for key, value in props.items():
    if key.startswith("type:"):
        name = key[5:]
        if "$ref" in value:
            type_refs[name] = value["$ref"]
        elif name not in new_defs:
            new_defs[name] = walk(value, canon(value))
        continue
    new_props[key] = walk(value)
doc["schema"]["properties"] = new_props
doc["schema"]["required"] = [k for k in doc["schema"].get("required", []) if k in new_props]
doc["definitions"] = dict(sorted(new_defs.items()))
# Export names whose schema is another def under a different name.
doc["x-t3-type-aliases"] = {k: v for k, v in sorted(type_refs.items()) if v != "#/$defs/" + k}
json.dump(doc, open(sys.argv[2], "w"), separators=(",", ":"))
print(f"{len(new_props)} entries, {len(doc['definitions'])} defs, {len(by_canon)} structural names")
