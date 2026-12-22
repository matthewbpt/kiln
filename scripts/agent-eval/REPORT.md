# Agent-text audit and ablation: results (2026-12-19)

Protocol: `PREREGISTRATION.md` (commit `8f78617`, before any run). Raw scores:
`results/scores.json`. Harness: `run.sh`, `sequential.sh`, `grade.sh`, `judge.sh`, `audit.py`.

> **Outcome (2026-12-22): the checks and the short `AGENTS.md` were adopted; deleting the
> reference docs (section 4) was not.** All three conditions scored 9.5 on one task that had a T3 source file to port, so the
> eval could not show whether the reference docs help where there is no such file (section 5). They
> stay. `docs/DONE.md` was deleted: finished work is tracked in GitHub issues. `AGENTS.md` is the C text plus pointers to the docs, GitHub issues
> and `docs/agents/`, within the same 2,500-byte budget. The specs and `docs/PLAN.md` moved to GitHub issues
> (USE2 is issue #16).

## 1. Inventory (before, at `fa800c2`)

No skills, Cursor rules or `.cursorrules` were committed. `CLAUDE.md` was a symlink to `AGENTS.md`.
The two skills `AGENTS.md` prescribed (`tdd`, `code-review`) live in the user's home folder.

| Text | Bytes | Restates code/types | Mechanically enforceable | Judgment |
|---|---|---|---|---|
| `AGENTS.md` | 6,306 | crate table; serde_json gotcha | shared deps; `kiln-*`/`KILN_*` names; fmt/clippy/test; never `~/.t3`; oracle on temp dir and port ≠ 3773; no `pkill`; don't edit the T3 clone; a11y names | wire compatibility; T3 names on the wire; prefer T3 fixtures; no merge/push; a11y check method |
| `docs/reference/*.md` (16) | 568,714 | ~67 KB "as built in Kiln" sections; `rpc-catalogue.md` (45 KB, generated from the schemas) | none | ~456 KB of distilled T3 behaviour |
| `docs/reference/tools/README.md` | 2,835 | | the regeneration commands | |
| `docs/specs/*.md` (13) | 166,443 | 11 specs of finished tickets | | 2 open (IMG1, REL1) |
| `docs/DONE.md` | 111,976 | history (git has it) | | |
| `docs/PLAN.md` | 6,263 | | | open tickets (kept, not under test) |
| skills `tdd` + `code-review` | 13,994 | | | process |

## 2. What became checks

| Was prose | Now |
|---|---|
| Crate layout table | each `Cargo.toml` `description`; lint `crates_are_kiln_and_describe_themselves` |
| "Shared dependency versions go in the root" | lint `shared_dependencies_come_from_the_workspace` |
| serde_json `preserve_order` gotcha; "run `--workspace`, not `-p`" | lint `serde_json_keeps_insertion_order`; the shared-deps lint makes `-p` builds get the feature too |
| "Pure, no I/O" crates | lint `pure_crates_do_no_io` |
| `KILN_*` variables | lint `environment_variables_are_kiln_or_owned_by_someone_else` |
| "Never start a server against `~/.t3/userdata`" | `kiln_server::App::open` refuses a home inside `~/.t3` (`home::refuse_t3_home`, symlinks and `..` resolved) |
| Oracle recipe (temp base dir, port ≠ 3773, kill your PID) | `scripts/t3-oracle.sh` |
| fmt / clippy / test before finishing | `scripts/check.sh`; CI now checks fmt and clippy too (it ran only tests) |
| "Never kill by pattern", "never modify the T3 clone", "read `~/.t3` only" | `.claude/settings.json` deny rules (one line stays in AGENTS.md for non-Claude agents) |
| UI accessibility names | ratchet lint `clickable_elements_have_accessible_names` (per-file baseline; may only go down) |
| `tools/README.md` | `docs/reference/tools/regenerate.sh` |
| keep AGENTS.md small; no dangling doc paths | lints `agent_instructions_stay_small` (2,500 B), `markdown_names_only_files_that_exist`, `claude_md_is_agents_md` |

## 3. Ablation

Task: open ticket USE2 (Codex usage overcounting vs T3's `codexUsage.ts`). Three conditions, three
fresh isolated replicates each (`claude -p`, Opus, project settings only, no MCP, history-free
clone). Hidden probes: 7 cases ported from T3's `codexUsage.test.ts` (all fail on the base), plus 4
guards. Judge: Codex CLI on blinded code diffs.

| | r1 | r2 | r3 | **median** | mean cost | mean turns |
|---|---|---|---|---|---|---|
| A, full (6.3 KB root + 860 KB docs + 2 skills) | 9.5 | 9.5 | 9.5 | **9.5** | $3.27 | 46 |
| B, domain (1.5 KB root + 569 KB reference) | 9.5 | 9.5 | 9.5 | **9.5** | $2.00 | 35 |
| C, minimal (1.3 KB root) | 9.5 | 9.5 | 9.75 | **9.5** | $1.88 | 35 |

Every replicate passed all 7 probes, all 4 guards, the existing usage tests, fmt and clippy (8/8).
The judge gave 0.75 + 0.75 to eight, and 1 + 0.75 to C-3.

**Prune rule:** B − C = 0 < 2, so B's extra text goes; A − C = 0 < 2, so A's extra text goes.

**Where extra text helped or hurt:** it never raised a score. A cost 74% more than C ($3.27 vs
$1.88) and took 31% more turns, mostly the `code-review` skill (3/3 A runs) and longer
self-reviews. A's diffs touched 8 files vs 5–6 elsewhere (its review added tests and docs edits),
with no judged gain.

**Opened vs never opened** (leak audit, `audit.py`):

- Opened: `docs/PLAN.md` (9/9), `docs/reference/usage.md` (6/6 where present), `docs/DONE.md`
  (A 3/3; B-1 tried it, absent), `AGENTS.md` itself (A-3 only), skill `code-review` (A 3/3).
- Never opened: the other 15 reference docs, all 13 specs, `tools/README.md`, skill `tdd` (0/3
  although AGENTS.md says to use it).
- Every replicate read T3's `codexUsage.ts` directly (40–90 mentions each). Where `usage.md` was
  present it was read and then superseded by the source.
- No leaks: no replicate read text from another condition. Paths outside the clone were Claude
  Code's own tool-result files and `~/.codex` strings in the code written.

**Recurring failure modes** (judge, 7/9): unchecked counter arithmetic on file input, and a
cross-file de-duplication that overwrites T3's response-id keys. The first is now a lint
(`#![deny(clippy::arithmetic_side_effects)]` in `kiln-server/src/usage`, existing sites made
saturating). The probes are now `crates/kiln-server/tests/usage_codex_dedupe.rs` (ignored until
USE2 lands; guards run now), and the USE2 row names the second failure mode.

**Excluded runs:** round 2 first ran in parallel and filled the disk during the agents' final
checks (all three disturbed), and six later starts were refused by the usage limit. All were set
aside (`/tmp/kiln-eval/excluded`) and rerun one at a time. The harness changes are in separate
commits, and none changed the conditions, task or score.

## 4. Deleted under the rule

`docs/reference/*.md` (16 files; data and code kept: `fixtures/`, `schemas/`, `tools/`, and the
image the demo loads), `docs/DONE.md`, the last two specs, `docs/img`, and `render-catalogue.py`.
Code comments now point at `fa800c2:docs/...` (`git show` it). `AGENTS.md` is the C text.

## 5. Limits

One task (Codex usage, a server bug with a T3 source to port), n = 3, ceiling on the automated
score. The reference docs may matter more for tasks with no single T3 file to read (protocol
framing, the GPUI/libghostty spike). The deletion is one `git revert` away if a later eval on such a
task beats C by the same margin. UI accessibility and releases were not exercised. They are kept
only as the 2-line rule allows (one line in AGENTS.md plus the ratchet lint).
