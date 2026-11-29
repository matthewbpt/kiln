import json, os, re, sys
ROOT = sys.argv[1]
CR = os.path.join(ROOT, "packages/client-runtime")
exports = json.load(open(os.path.join(CR, "package.json")))["exports"]
def exp_file(spec):
    sub = "." + spec[len("@t3tools/client-runtime"):] if spec != "@t3tools/client-runtime" else "."
    e = exports.get(sub)
    if e is None: return None
    p = e["default"] if isinstance(e, dict) else e
    return os.path.normpath(os.path.join(CR, p))
imp_re = re.compile(r'''(?:import|export)\s[^;]*?from\s+["']([^"']+)["']|import\(\s*["']([^"']+)["']\s*\)''', re.S)
meth_re = re.compile(r'(ORCHESTRATION_V2_WS_METHODS|WS_METHODS)\.([A-Za-z0-9]+)')
def resolve(base, spec):
    if spec.startswith("@t3tools/client-runtime"): return exp_file(spec)
    if spec.startswith("."):
        p = os.path.normpath(os.path.join(os.path.dirname(base), spec))
        for c in [p, p+".ts", p+".tsx", os.path.join(p,"index.ts")]:
            if os.path.isfile(c): return c
    return None
def walk(starts, within):
    seen=set(); stack=list(starts); meths={}
    while stack:
        f=stack.pop()
        if f is None or f in seen or not os.path.isfile(f): continue
        if ".test." in f: continue
        seen.add(f)
        src=open(f).read()
        for m in meth_re.finditer(src):
            meths.setdefault(m.group(1)+"."+m.group(2), set()).add(os.path.relpath(f, ROOT))
        for m in imp_re.finditer(src):
            spec=m.group(1) or m.group(2)
            r=resolve(f, spec)
            if r and (r.startswith(within) or r.startswith(CR)): stack.append(r)
    return seen, meths
mobile_src=os.path.join(ROOT,"apps/mobile/src")
starts=[]
for dp,_,fs in os.walk(mobile_src):
    for fn in fs:
        if fn.endswith((".ts",".tsx")) and ".test." not in fn: starts.append(os.path.join(dp,fn))
seen, meths = walk(starts, mobile_src)
out={k: sorted(v) for k,v in sorted(meths.items())}
json.dump(out, open(sys.argv[2],"w"), indent=1)
print(len(seen), "files;", len(out), "method refs")
