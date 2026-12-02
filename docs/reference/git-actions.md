# Git actions: commit, push, pull request

How T3 Code commits, pushes and opens a pull request (PR) from a thread, what its server answers
on the wire, and what this build does. Sources are under `/Users/matthew/Projects/reference/t3code`;
paths below are relative to it. This is the spec for ticket F3. Wire shapes were captured from a
real T3 server (`~/.t3/bin/t3 serve`, isolated base dir) against a temp repository with a local
bare `origin`: `docs/reference/fixtures/ws/oracle/git-actions.json`. Re-capture with
`cargo test -p kiln-server --test git_actions_oracle -- --ignored --nocapture`.

## 1. `git.runStackedAction` (`packages/contracts/src/git.ts`, `apps/server/src/git/GitManager.ts`)

A **stream** of `GitActionProgressEvent`s. Scope `source-control:write`, plus `orchestration:read`
when a thread is named.

Input: `{actionId, cwd, action, commitMessage?, featureBranch?, filePaths?, threadId?, projectId?}`.
`action` is one of `commit`, `push`, `create_pr`, `commit_push`, `commit_push_pr`.
`commitMessage` ≤ 10 000 chars, `filePaths` non-empty when present.

Every event carries `{actionId, cwd, action}` first, then `kind`:

| kind | fields | when |
| ---- | ------ | ---- |
| `action_started` | `phases[]` of `branch`/`commit`/`push`/`pr` | first, once the request is valid |
| `phase_started` | `phase`, `label` | each step starts (and the PR step sends several labels) |
| `hook_started` / `hook_finished` | `hookName` (, `exitCode`, `durationMs`) | a git hook ran (not sent by this build) |
| `hook_output` | `hookName` (null), `stream`, `text` | a line `git commit` printed: hooks, then git's own `[branch sha] subject` and stat lines |
| `action_finished` | `result` | last, on success |
| `action_failed` | `phase` (null before the first step), `message`, `createdBranch?` | on failure, then the stream **fails** with the typed error |

The stream's `Exit` is `Success null` after `action_finished`, and
`Failure {cause:[{_tag:"Fail", error}]}` after `action_failed`.

Phases and their labels (from the capture): `branch` "Preparing feature branch...", `commit`
"Generating commit message..." (only when no message was given) then "Committing...", `push`
"Pushing...", `pr` "Preparing PR..." → "Generating PR content..." → "Creating PR...". `PR` is
"change request" when the host is not known (the capture's local remote), as in `Creating change
request...`.

### Steps

1. **Checks before `action_started`.** `featureBranch` with a non-commit action fails with
   `GitManagerError` "Feature-branch checkout is only supported for commit actions." and no
   `action_started`. `create_pr` also *pushes* when the branch has no upstream or is ahead.
2. **After `action_started`:** a push or PR from a detached HEAD fails ("Cannot push from detached
   HEAD." / "Cannot create a pull request from detached HEAD."), `phase: null`.
3. **Branch** (`featureBranch`): writes the commit message first (the given one, else generated
   with a branch fragment), names the branch `feature/<slug of the subject>` (or the model's),
   makes it unique with `-2`, `-3` and checks it out. Result `{status:"created", name}`.
4. **Commit:** stages everything, or `filePaths` only (`git commit --only`), and commits. Nothing
   to commit → `{status:"skipped_no_changes"}` (not an error). Given message: first line subject,
   rest body. Otherwise the text generator writes one from the staged summary and patch
   (`textGenerationPrompts.ts`: imperative subject ≤ 72 chars, no trailing full stop, short body).
   Result `{status:"created", commitSha, subject}`.
5. **Push:** to the upstream when it has the branch's own name. With no upstream (or an upstream
   that is the branch it was cut from) it **publishes** `HEAD:refs/heads/<branch>` to the primary
   remote and records `branch.<b>.remote`/`.merge`; a base upstream is first kept as
   `branch.<b>.t3-merge-base`. Result `{status:"pushed", branch, upstreamBranch:"origin/<b>",
   setUpstream}` (`setUpstream` true only when it published), or
   `{status:"skipped_up_to_date", branch, upstreamBranch?}`. A rejection is a `GitCommandError`
   whose `reason` is `push_rejected_non_fast_forward`, `authentication_failed`,
   `remote_unreachable`, `push_rejected_by_remote`…
6. **Pull request:** uses the branch's open PR when it has one (`{status:"opened_existing", url,
   number, baseBranch, headBranch, title}`); refuses with unpushed commits; else writes title and
   body (prompt asks for `## Summary` and `## Testing`, or follows the repo's PR template), opens
   the PR through the host, and finds it again (`{status:"created", …}`). Opening a PR **from the
   default branch** fails first (`GitManagerError` "main is the base branch. Check out a feature
   branch to create a PR.") and nothing is committed or pushed.
7. **Toast** (`result.toast`): `{title, description?, cta}`. Title: "Created PR #n" / "Opened PR
   #n", else "Pushed <sha7> to <upstream>" (sha only when a commit was made), else "Committed
   <sha7>", else "Done". `description` is the PR title or commit subject cut to 72 chars. `cta`:
   after a lone commit `{kind:"run_action", label:"Push", action:{kind:"push"}}`; with a PR URL
   (and not on the default branch, unless the PR was just made) `{kind:"open_pr", label:"View PR",
   url}`; after a push with no PR `{kind:"run_action", label:"Create PR", action:{kind:"create_pr"}}`;
   else `{kind:"none"}`.
8. **After success, with a `threadId`:** the PR (created or opened) is linked to the thread as
   `source:"created"` (`linkCreatedPullRequest.ts`), and pull request state is refreshed.

### Errors

| Class | Fields | Message |
| ----- | ------ | ------- |
| `GitManagerError` | `operation`, `cwd`, `detail` | `Git manager failed in {operation}: {detail}` |
| `GitCommandError` | `operation`, `command:"git"`, `cwd`, `detail`, `reason?` | `Git command failed in {operation} ({cwd}): {detail} ({reason})` |
| `SourceControlProviderError` | `provider`, `operation`, `cwd`, `reference?`, `detail` | `Source control provider {provider} failed in {operation}: {detail}` (provider `unknown` for a remote with no host: "No unknown source control provider is registered.") |
| `TextGenerationError` | `operation`, `detail` | `Text generation failed in {operation}: {detail}` |

## 2. Status (`vcs.refreshStatus`, `subscribeVcsStatus`)

The header control reads `VcsStatusResult`. What F3 added, all seen in the capture:

- `isDefaultRef` is true on `main`/`master` when the primary remote has it, even with no
  `origin/HEAD` (a remote nobody cloned from).
- `branchChanges: {baseRef, insertions, deletions}`: the work tree against where the branch left
  its base (`origin/main`), committed lines plus uncommitted ones, untracked files counted by
  their lines.
- `aheadOfDefaultCount`: commits not on the default branch. `aheadCount` for a branch with **no
  upstream** counts against its base (an unpublished branch with one commit reads 1).
- `pr`: `{number, title, url, baseRef, headRef, state:"open"}` for the branch's open PR, from the
  host; `null` when none or when `localOnly` is set. Cached 30 s; `vcs.refreshStatus` asks afresh.
- `sourceControlProvider: {kind:"github", name, baseUrl}` (after `isRepo`) when the remote is on
  GitHub; absent otherwise (terms are then "change request").

## 3. Which actions the control offers (`GitActionsControl.logic.ts`)

The split button's main click (`resolveQuickAction`), by status:

| Status | Button |
| ------ | ------ |
| detached HEAD | disabled "Commit" (hint: check out a ref) |
| changes, behind or no remote | **Commit** |
| changes, open PR or on the default branch | **Commit & push** (`commit_push`) |
| changes | **Commit, push & PR** (`commit_push_pr`) |
| clean, no upstream, no remote | "Publish repository" |
| clean, no upstream, ahead | **Push** (open PR / default) or **Push & create PR** (`create_pr`) |
| diverged (ahead and behind) | disabled "Sync ref" |
| behind | **Pull** (`vcs.pull`) |
| ahead | **Push** or **Push & create PR** |
| pushed, commits not on default, no PR | **Create PR** |
| nothing to do | disabled, hint "Branch is up to date. No action needed." |

The menu lists Commit, Push, Create PR (only Commit without a primary remote; no Create PR when a
PR is open), each disabled with a reason: "Worktree is clean. Make changes before committing.",
"No local commits to push.", "Branch is behind upstream. Pull/rebase before pushing.", …

- **Commit** opens a dialog: folder, branch (flagging "Default branch"), the changed files with
  checkboxes and +/- totals, an optional message ("Leave empty to auto-generate"), and
  **Cancel / Commit on new branch / Commit**. Unchecked files are left out through `filePaths`.
- Actions that push (`push`, `create_pr`, `commit_push`, `commit_push_pr`) from the **default
  branch** ask first ("Commit & push to default ref?", …): continue there, or run the same action
  on a feature branch (not offered when nothing would be committed).
- A finished action shows its toast for 10 s (a failure stays) with its button; when a feature
  branch was made the thread's `branch` follows (`thread.metadata.update`).

## 4. The worktree base branch

A new worktree's base branch (the new-thread page's picker, `WorktreeBaseBranchPicker`) is also
**where its pull request goes**. T3 records it when it makes the worktree:
`branch.<new>.t3-merge-base = <base branch name>` and, when the base was a remote-tracking ref,
`branch.<new>.t3-merge-base-ref = refs/remotes/<remote>/<base>` (`GitVcsDriverCore.ts createWorktree`;
the key was `gh-merge-base` before). Publishing a branch whose upstream was its base records the
same. The PR base (`resolvePrBase`) is, in order: `t3-merge-base-ref`, `t3-merge-base`, an upstream
that is another branch, the remote's default branch, `main`. Status's `branchChanges.baseRef` and
the commit/PR text use the same base.

## 5. What this build does and does not do

Done: everything in §1–§4 except the items below; the `SourceControl` seam grew `open_pull_request`
and `create_pull_request` (`GhCli` runs `gh pr list --head` / `gh pr create --body-file`;
`FakeSourceControl` is scripted), so tests never reach a host. Text generation sits behind the
`TextGeneration` seam: `ClaudeCli` runs `claude -p` with T3's prompts and answers with `Heuristic`
words (file names, commit subjects) when the CLI is missing or fails; tests use `Heuristic`.

Not captured: the `created` / `opened_existing` PR results and the `open_pr` toast. A repository whose remote is a local path has no provider, so the real server stops at "No unknown source control provider is registered." Those shapes come from `GitManager.ts`, not from a capture; our tests drive them with `FakeSourceControl`.

Not done:

- No `hook_started` / `hook_finished` (hook output is sent unnamed); no push-hook approvals.
- No private-remote publishing, fork push remotes, PR drafts or `createPullRequest`
  (`pullRequests.create`); no `git.resolvePullRequest` / `git.preparePullRequestThread` (checking
  out a PR into a thread).
- GitHub is the only host (`gh`): no MR/"merge request" wording for GitLab, and the terms follow the remote's host name containing `github` (T3 uses the provider kind). The PR template is read from the working tree, not from the base ref. A PR whose URL does not parse is not linked (T3 falls back to the repository identity).
- No "Publish repository" dialog (the button is a disabled hint).
- Text generation model comes from nowhere: T3 reads `textGenerationModelSelection`; here it is
  Claude's `claude-haiku-5-5`. No commit-style settings (conventional commits, custom
  instructions), no thread context in the PR text.
- The status is read when a thread opens, after a turn and after an action, not streamed by the
  app (the server's `subscribeVcsStatus` exists).
- The thread's `branch` follows only a branch an action created, not any checkout.
