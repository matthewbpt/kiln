# BRN1: Model-written branch names

Status: ready for an agent. Crates: `kiln-server`, `kiln-providers`, `kiln-git`.
Background: `docs/reference/orchestration.md` §5.1, [`TTL1`](TTL1-generated-thread-titles.md).

## Problem

A new worktree's branch is named from the first five words of the first message, so it reads like the
start of a sentence (`kiln/can-you-create-a-ticket`), not the work.

Today:

- `create_worktree` (`kiln-git/src/worktree.rs`) makes the branch `kiln/<8 hex>`, and the folder (or
  worktrunk's path) comes from that name.
- `prepare.rs` then renames the branch to `<prefix>/<slug>` (`generated_branch_name`): first five
  words, at most 48 characters, `update` if nothing is left. No model is asked. The folder does not move.

T3 asks a model (`buildBranchNamePrompt`, `generateBranchName`), in parallel with creating the
worktree, and renames the branch when both are done.

## Solution

The model chosen for thread titles (`textGenerationModelSelection`) also names the branch, as T3 does.
The worktree folder keeps its temporary `kiln-<hex>` name (decided 2026-12-18).

## Decisions

- **Model:** the same selection, availability rules and fallback order as thread titles
  (`Providers::text_generation_candidates`), through `kiln_providers::text_generation`.
- **Prompt:** port T3's `buildBranchNamePrompt` for its default `static` mode: output `{branch}`, a
  2-6 word fragment, the first message (at most 8,000 characters), attachment metadata, images.
- **Name:** `<worktreeBranchPrefix>/<fragment>`, the fragment cleaned as T3's
  `sanitizeBranchFragment` does (at most 64 characters). Taken names get a `-N` suffix, as now.
- **Order:** as T3: start the request when preparation starts, so it overlaps the fetch and
  checkout; create the worktree on the temporary branch; then wait for the name and rename the
  branch, before the setup script runs.
- **Timeout and failure:** wait at most 20 s (T3's `BRANCH_NAME_TIMEOUT`). On timeout, error or no
  usable provider, use today's first-words name. Never fail the run over a name.
- **Cancel:** interrupting the run while the name is pending stops the request and its child process.
- **Unchanged:** a branch name the user typed is used as is. Delegated tasks are named from the task
  prompt. A message with no text keeps the temporary name if the model gives none.
- **Existing worktrees:** a preparing run whose thread already has a worktree on a temporary branch
  (a retry) is renamed. Launching into an existing worktree renames nothing, as before this ticket;
  T3 renames there. (Corrected during implementation: the first draft said Kiln already did.)

## Out of scope

- T3's `branchNamingMode`, `branchNamePrefix`, `branchNameInstructions` and
  `sourceControlWriterModelSelection` settings.
- Feature branch names made by git actions (commit and push), which use their own generator.
- Renaming existing branches or moving existing folders.

## Testing

Server tests with a fake generator (the `TextGeneration` seam gains `branch_name`):

- a new worktree's branch carries the generated fragment, with a custom prefix too;
- a taken name gets a suffix;
- error and timeout fall back to the first-words name and the run starts;
- a typed branch name asks no model;
- interrupting during generation stops the request and renames nothing.

Update the Settings hint "Writes thread titles." to cover branch names, and
`orchestration.md` §5.1 and `providers.md` ("One-shot text generation").
