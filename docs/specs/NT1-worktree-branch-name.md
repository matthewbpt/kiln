# NT1: Name the branch of a new thread's worktree

Status: ready-for-agent
Crates: `kiln-app`, `kiln-server`, `kiln-git`

## Problem Statement

When I start a new thread in a new worktree, I cannot say what its branch (and so its worktree)
is called. Kiln makes a temporary `kiln/<8 hex>` branch and then renames it from the first words
of my message, which gives names like `kiln/can-you-look-at-the`. If I want a ticket id, a team
convention or just a name I will recognise in the sidebar, in `git branch` and in a pull request,
I have to rename the branch by hand afterwards, and the worktree folder keeps the old name.

## Solution

On the new-thread page, when the workspace is **New worktree**, there is an optional
**Branch name** field next to the base-branch picker.

- Left empty (the default), nothing changes: the server picks a temporary name and renames it from
  the first message.
- Filled in, the branch is created with exactly that name, from the chosen base, and is never
  renamed automatically. The worktree folder is derived from it.

If the name cannot be used (it exists already, it clashes with a branch "folder", or git does not
allow it), the send is refused before any thread is created. The page says why, and my message,
attachments and choices are still there so I can fix the name and send again.

## User Stories

1. As a Kiln user, I want to name the branch when starting a thread in a new worktree, so that I can find it later by a name I chose.
2. As a Kiln user, I want the name field to be optional, so that starting a thread stays as quick as it is today.
3. As a Kiln user, I want an empty field to say that the name is chosen automatically, so that I know I need not fill it in.
4. As a Kiln user, I want my name used exactly as typed, with no `kiln/` prefix added, so that I can follow any naming convention.
5. As a Kiln user, I want to use slashes (`fix/NT1-login`), so that my branches group as my team expects.
6. As a Kiln user, I want spaces in my name turned into dashes, so that typing "fix login" gives a valid `fix-login`.
7. As a Kiln user, I want surrounding whitespace ignored, so that a pasted name works.
8. As a Kiln user, I want a field holding only whitespace treated as empty, so that I never get a blank-name error.
9. As a Kiln user, I want to see the name that will actually be used, so that normalisation does not surprise me.
10. As a Kiln user, I want my chosen name never replaced by one generated from my message, so that the choice sticks.
11. As a Kiln user, I want the worktree folder named after my branch, so that I can recognise it on disk and in my editor.
12. As a worktrunk user, I want my branch name passed to `wt`, so that my path template and hooks use it.
13. As a Kiln user, I want the branch created from the base I picked, including "Start from origin", so that naming it does not change where it starts.
14. As a Kiln user, I want the pull request for a named branch to target the base I picked, so that stacked work keeps working.
15. As a Kiln user, I want the sidebar, header and git actions to show my branch name as soon as the thread appears, so that I know it was accepted.
16. As a Kiln user, I want to be told that the branch already exists before the thread is created, so that I am not left with a broken thread.
17. As a Kiln user, I want to be told when my name clashes with an existing branch (`fix` against `fix/a`), and which one, so that I can pick another.
18. As a Kiln user, I want to be told that a name is not a valid git branch name, so that I do not learn it from a failed workspace preparation.
19. As a Kiln user, I want my message and attachments kept after a refused send, so that I can correct the name and resend.
20. As a Kiln user, I want the error to disappear when I send again, so that I am not misled by a stale message.
21. As a Kiln user, I want a refused name to leave no branch, worktree or thread behind, so that retrying is clean.
22. As a Kiln user, I want an existing branch of mine never moved or deleted by a failed launch, so that naming can never cost me work.
23. As a Kiln user, I want the typed name kept while I switch workspace mode and back, so that I do not retype it.
24. As a Kiln user, I want the name ignored when the workspace is not "New worktree", so that it cannot switch or rename my current checkout.
25. As a Kiln user, I want the typed name kept when I leave the draft and come back to it, so that it behaves like the message text.
26. As a Kiln user, I want the typed name kept when I move the draft to another machine, so that choosing where to run does not lose it.
27. As a Kiln user, I want each new draft to start with an empty name, so that a previous thread's name is not reused by accident.
28. As a Kiln user, I want no name field for "No project" threads or non-git projects, so that I only see options that apply.
29. As a Kiln user on a remote T3 Code or Kiln environment, I want my name honoured there, so that remote threads behave like local ones.
30. As a screen-reader or automation user, I want the field to have a clear accessible name and a settable value, so that I can name a branch without a pointer.
31. As a keyboard user, I want Enter in the name field to send the draft as it would from the composer (when it can be sent), so that I need not go back.
32. As a T3 Code mobile user connected to a Kiln server, I want a launch with an explicit branch that cannot be created to be refused with a readable message, so that it behaves like a T3 server.
33. As an agent using `t3_thread_launch` with a `worktree` strategy and a `branch`, I want the same early refusal, so that I can choose another name instead of finding a failed thread later.

## What T3 Code does

- **Wire.** `orchestration.launchThread` takes
  `workspaceStrategy: {type:"worktree", baseRef, branch?, startFromOrigin?, repositories?}`
  (`OrchestrationV2ThreadLaunchWorkspaceStrategy`). `branch` is a `GitRefName` (trimmed,
  non-blank). The server passes it to git as `newRefName`.
- **UI.** The web new-thread flow has **no field for it**: it sends a base branch only, and the
  server generates the name. Mobile's queued new-thread path sends a client-made temporary
  `t3/<hex>`. A user types a worktree branch name only in mobile's "Branches & worktrees" sheet on
  an existing thread, which is a different flow (`vcs.createWorktree`).
- **Naming.** A branch is renamed after creation only when it is missing or looks temporary
  (`isTemporaryWorktreeBranch`). An explicit name is used verbatim. T3's new-ref sanitiser
  (`sanitizeNewRefName`) trims and turns whitespace runs into single dashes, and nothing else.
- **Refusal.** Before creating anything, `checkWorktreeBase` refuses an explicit branch that exists
  (`Branch "X" already exists in project "P".`) or that is nested over or under an existing branch
  (`Branch "X" cannot be created in project "P": branch "Y" exists.`). Over the wire both are an
  `OrchestrationV2ThreadLaunchError {commandId, projectId, message}`. The check is skipped for a
  launch whose command was already accepted, so retries replay. Temporary-looking names skip the
  nesting check, because provisioning flattens them.

**Kiln matches** the wire field, verbatim use of an explicit name, the sanitiser, the refusal rules
and messages, and the error shape. **Kiln adds** the new-thread field (a client-only addition; no
new wire surface).

## What Kiln has and what is missing

Already there:

- The protocol type carries `branch` on the `worktree` strategy, and `thread.create` /
  `defer_start` pass it through.
- The server uses an explicit branch both for a deferred launch (bound to the thread at once) and
  an immediate one, creates it through git or worktrunk, records the base for pull requests, and
  renames only temporary-looking names.
- Worktree folder names are derived from the branch.
- The draft page keeps the message after a refused launch and shows the server's error.
- `t3_worktree_handoff` already refuses an existing branch (its own path and message; unchanged).

Missing:

- The new-thread page has no field. The app's workspace plan has no branch for a new worktree, and
  the wire mapping always sends `branch: None`.
- The server has **no check before `thread.create`**. A taken or invalid name is accepted, the
  thread appears bound to that branch, and its first run then fails with
  `workspace_preparation_failed`. For an existing branch this leaves a thread that claims a branch
  it does not own.

## Implementation Decisions

**One name for branch and worktree.** The user names the branch; the folder follows from it by the
existing rule (git manager: sanitised prefix plus hash, as T3; worktrunk: its template). There is no
separate folder name: `launchThread` has no field for one.

**Draft state (`kiln-app` model).** The new-thread draft gains the typed branch name (text, empty by
default). The model offers a setter and tells the UI whether the field applies (a project draft in
New worktree mode in a git repository). The effective name is the sanitised text, or none when that
is empty. The new-worktree workspace plan carries it as an optional branch, and the wire mapping
sends it as `workspaceStrategy.branch`, **omitted** (not `null`, not `""`) when absent. Other
workspace modes never send it.

**Draft lifetime.** The name lives and is stashed with the draft, and is carried over when the
draft moves to another machine. Unlike the base branch it is not remembered per project.

**UI (`kiln-app`).** A compact single-line text input in the draft's picker row, beside the
base-branch button, shown only when the field applies. Placeholder: `Branch name (auto)`.
Accessible name: `New branch name`; its value is readable and settable through the accessibility
tree. When sanitising would change the text, the field shows the resulting name as a short hint
("Will create fix-login"). Enter sends the draft under the same conditions as the composer. While a
launch is in flight the field is read-only. The client does not pre-check for existing branches: its
ref list is paged and may be stale, so the server is the authority.

**Server pre-flight (`kiln-server`, git questions in `kiln-git`).** `launchThread` gains a check,
run for the `worktree` strategy with an explicit `branch`, before `thread.create` and before any
worktree or scratch folder is made:

1. Skipped for a replayed command or a reused thread (the existing early returns), and for scratch
   projects, whose worktree request already becomes a root launch.
2. Refuse a name git will not accept as a local branch (git's own ref-format rules, plus the
   existing refusal of names starting with `-`):
   `Branch "X" is not a valid Git branch name.`
3. Refuse an existing local branch, with T3's "already exists" message. When the repository ignores
   case (`core.ignorecase`, the macOS default), a name differing only in case counts as existing.
4. Unless the name looks temporary, refuse a nesting clash with T3's conflict message.

`kiln-git` exposes one function answering "can this branch be created here, and if not why"
(valid / invalid / exists / conflicts with Y); the server turns the answer into the message. If git
cannot be asked at all, the check passes and creation reports the real failure, as T3 does. The
refusal is the existing `OrchestrationV2ThreadLaunchError`; no schema changes. The check applies to
every caller of launch (app, mobile, MCP, scheduled tasks).

**Races.** A branch created between the check and preparation still fails preparation as today.
Cleanup must only remove a branch the launch itself created, which holds today and must stay so
(for worktrunk too).

**No renaming of explicit names.** An explicit name that happens to look temporary
(`kiln/0123abcd`) is still renamed from the message, as T3 does. This is left as is.

**Docs.** Update `docs/reference/orchestration.md` §5.1 with the pre-flight when implementing.

## Testing Decisions

Test behaviour at existing seams: what goes on the wire, what the server answers, what exists in
the repository afterwards, and what the user sees. No assertions on private helpers.

1. **Server over RPC** (main seam; prior art: the worktree-launch cases in `project_flows.rs` and
   `worktree_prep.rs`, with a real git repository and the fake provider):
   - an explicit branch is created from the base, bound to the thread, checked out in the worktree
     and **not renamed** after the first message;
   - an existing branch, a nested clash and an invalid name each fail with
     `OrchestrationV2ThreadLaunchError` and the expected message, leaving no thread, no worktree and
     the existing branch at its old commit;
   - retrying an accepted launch with the same command id replays instead of failing "already
     exists";
   - launch with no `initialMessage` is refused the same way.
2. **App model** (prior art: the draft model tests): the field applies only in New worktree mode in
   a git project; sanitising; empty means no branch; the name survives mode switches, stashing and a
   machine move; a failed launch keeps it.
3. **Wire mapping** (prior art: the launch mapping tests in `client/map`): `branch` present when
   named, omitted otherwise; the typed name is never sent for other workspace modes.
4. **App against a real in-process server** (prior art: `client_backend.rs`, which asserts the
   `kiln/add-a-changelog` rename): a named launch keeps its name.
5. **UI test** (prior art: `kiln-app/tests/ui.rs`): the input appears and disappears with the
   workspace mode and its value reaches the launch command. Then the headless `agent-desktop` check
   from `CLAUDE.md`: accessible name, set value, send, resulting branch.

No new seams. `kiln-git`'s new function is covered through the server tests; add direct cases in its
worktree tests only for ref-format and case rules that are awkward to reach over RPC.

## Out of Scope

- Picking an existing worktree for a new thread (NT2, `NT2-existing-worktree.md`).
- Checking out an existing branch into a new worktree from the new-thread page.
- Renaming a branch or worktree after the thread exists.
- A separate worktree folder name or location.
- T3's branch naming settings (`branchNamingMode`, `branchNamePrefix`, `branchNameInstructions`)
  and model-generated names.
- Multi-repository task folders (`repositories`).
- A name field for scheduled tasks or `delegate_task`.
- Changes to the T3 mobile app or to `vcs.createWorktree`.

## Further Notes

**Interaction with NT2.** Both change the new-thread page's workspace controls and the draft's
workspace plan. The name field belongs only to **New worktree**; whatever NT2 adds for choosing an
existing worktree uses the `existing_worktree` strategy, where the branch is that worktree's own and
this field is hidden. The typed name should survive switching to NT2's choice and back. Whichever
lands second should expect conflicts in the draft model, the picker row and the wire mapping. A
refusal for "branch already exists" is where a user might later be offered NT2's picker; not part of
this ticket.

### Open questions

Each answer below is what this spec assumes.

1. **Should one field name both the branch and the worktree folder?** Recommended: yes. The folder
   already follows the branch, and the wire has no folder name.
2. **Should the `kiln/` prefix (or `worktreeBranchPrefix`) be added to a typed name?**
   Recommended: no. T3 uses an explicit name verbatim.
3. **Inline field, or a row inside the base-branch popup?** Recommended: inline, so a typed name is
   visible before sending.
4. **If the name exists, refuse, or append `-1`?** Recommended: refuse, as T3 does. A user who typed
   a name should not silently get another, and may have meant the existing branch.
5. **Pre-fill the field with a suggestion from the message?** Recommended: no. Empty already gives
   that name after sending.
