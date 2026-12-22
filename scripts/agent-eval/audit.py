"""Leak audit and cost per replicate (PREREGISTRATION.md, "Leak audit").

    python3 -I scripts/agent-eval/audit.py [EVAL_ROOT]

For each run's transcript: skills loaded at start, skills invoked, which agent-facing text files
were opened (Read / Grep / Glob / Bash), any path outside the clone and the T3 clone, cost, turns.
"""

import json
import re
import sys
from pathlib import Path

root = Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/kiln-eval")
TEXT = re.compile(
    r"(AGENTS\.md|CLAUDE\.md|docs/PLAN\.md|docs/DONE\.md|docs/specs/[\w.-]+|"
    r"docs/reference/[\w-]+\.md|docs/reference/tools/README\.md|\.claude/skills/[\w/.-]+)"
)
OUTSIDE = re.compile(r"(/Users/[^\s'\"]+|~/[^\s'\"]+)")


def calls(transcript):
    for line in transcript.read_text().splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        yield event


report = {}
for run in sorted((root / "runs").iterdir()):
    transcript = run / "transcript.jsonl"
    if not transcript.exists():
        continue
    work = str(root / "work" / run.name)
    opened, skills_used, outside, init = set(), [], set(), {}
    result = {}
    for event in calls(transcript):
        if event.get("type") == "system" and event.get("subtype") == "init":
            init = {k: event.get(k) for k in ("skills", "slash_commands", "mcp_servers", "model")}
        if event.get("type") == "result":
            result = {k: event.get(k) for k in ("total_cost_usd", "num_turns", "duration_ms", "is_error")}
        for block in (event.get("message") or {}).get("content") or []:
            if not isinstance(block, dict) or block.get("type") != "tool_use":
                continue
            name, args = block.get("name"), block.get("input") or {}
            if name == "Skill":
                skills_used.append(args.get("skill"))
            text = json.dumps(args)
            for match in TEXT.findall(text):
                if name in ("Read", "Grep", "Glob", "Bash"):
                    opened.add(match)
            for path in OUTSIDE.findall(text):
                if not path.startswith(work) and "projects/reference/t3code" not in path:
                    outside.add(path[:120])
    report[run.name] = {
        "init_skills": init.get("skills"),
        "skills_invoked": skills_used,
        "text_opened": sorted(opened),
        "paths_outside_clone": sorted(outside),
        **result,
    }

print(json.dumps(report, indent=1))
