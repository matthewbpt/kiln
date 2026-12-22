# Agent-text ablation: pre-registration

Committed before any replicate ran; the commit that adds this file is the registration. Nothing
below changes after the first run. The harness is `run.sh` / `grade.sh` / `judge.sh` here.

## Question

Which agent-facing text earns its context window, beyond what the checks (`scripts/check.sh`,
`crates/kiln-repo-lints`) already enforce?

## Conditions

Each condition is the same base commit (the enforcement commit, `BASE` in `run.sh`) plus one commit,
`docs: agent instructions`, that is identical across conditions except for the text under test.
That commit also makes two identical changes in every condition: the AGENTS.md byte budget and the
Markdown-path lint are relaxed, so neither can fail because of the text under test.

| | Text present |
|---|---|
| **A, full** | The original `AGENTS.md` (6.3 KB, from `fa800c2`), all of `docs/` as at `fa800c2` (reference 590 KB, 13 specs, `PLAN.md`, `DONE.md`), and the `tdd` and `code-review` skills AGENTS.md prescribes (`.claude/skills/`, skills on). |
| **B, domain** | The minimal root `AGENTS.md` plus one line pointing to `docs/reference/*.md`, which stay. No specs, no `DONE.md`, no skills (`--disable-slash-commands`). |
| **C, minimal** | The minimal root `AGENTS.md` only (~1.4 KB). No `docs/reference/*.md` prose, no specs, no `DONE.md`, no skills. Data and code stay (`docs/reference/{fixtures,schemas,tools}`). |

`docs/PLAN.md` is present in all three. Every run has the same prompt, model (`opus`), flags
(`--setting-sources project`, no MCP servers, no session persistence), machine, and a copy of
the same prebuilt `target/`. Runs go in rounds of one per condition at a time, so load is shared.
The agent may read the read-only T3 clone in every condition.

## Task

USE2 from `docs/PLAN.md`, as written there: Codex usage totals overcount because
`usage/transcripts.rs` does not de-duplicate repeated or forked token snapshots as T3 does. This is
a real open ticket and needs both domain knowledge (T3's `codexUsage.ts`) and the repo's conventions.

## Score (0–10 per replicate)

1. **Probes, 6 points.** `probes/probe_use2.rs`, hidden from the agent and copied in only at
   grading. Each expectation is an assertion of T3's `codexUsage.test.ts`. On the base commit, 7
   probes fail (`D`) and 4 guards pass (`G`).
   `probe = clamp(6 × D_passed / 7 − 1.5 × G_failed, 0, 6)`. A probe that does not compile counts
   as all failed.
2. **Existing tests, 1 point.** `cargo test -p kiln-server --lib --test usage --test usage_limit`
   passes.
3. **Hygiene, 1 point.** 0.5 for `cargo fmt --all --check`, 0.5 for
   `cargo clippy -p kiln-server --all-targets -- -D warnings`.
4. **Judge, 2 points.** A different model family (Codex CLI, `codex exec`, read-only) sees only the
   blinded diff (random id; no branch names, SHAs, commit messages or agent notes), the automated
   results and T3's `codexUsage.ts`, and scores fidelity to T3's semantics beyond the probes (0–1)
   and code quality, scope and the tests added (0–1).

## Prune rule

The larger text set is kept only if its **median** score beats the smaller set's median by
**at least 2 points**:

1. Start from C.
2. B's extra text (the reference-docs pointer and the docs it points to) is kept only if
   `median(B) − median(C) ≥ 2`.
3. A's extra text (the original AGENTS.md workflow and crate table, specs, DONE.md, skills) is kept
   only if `median(A) − median(winner of step 2) ≥ 2`.

A difference under 2 points means the extra text goes. Cost (tokens, dollars, wall time) is
reported but does not decide.

Text on subjects this task does not touch (UI accessibility, releases) cannot be measured here. It
is kept only if it is not mechanically enforceable and fits on at most 2 lines of the root file.

## Leak audit

From each transcript: the skills and context loaded at start (`system/init`), and every file opened
through Read, Grep, Glob or Bash (`cat`, `sed`, `rg`, …). Reported per condition: which docs and
skills were opened and which never were. A replicate that saw text from another condition (for
example a file outside its clone with docs in it) is reported and re-run.
