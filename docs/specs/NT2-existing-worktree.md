# NT2: Start a thread in an existing worktree

Status: ready-for-agent

## Problem Statement

When I start a new thread I can work in the project's current checkout, make a new worktree, or go
back to the one "previous" worktree Kiln picks for me. I often want a different one: a worktree an
earlier thread made, one an agent made, or one I made by hand in a terminal or with worktrunk. Kiln
gives me no way to choose it. I either make yet another worktree (a new branch, another setup run,
more disk) or open an old thread just to be in the right folder.

## Solution

The new-thread page's Workspace menu gets an **Existing worktree…** entry. It opens a searchable
list of the project's worktrees on the machine the draft runs on. Each row shows the branch, the
folder, and whether other threads already use it. Picking one binds the draft to it: the workspace
button and the branch label show what was picked, and the first send starts the thread there. No
worktree or branch is created, and Kiln never removes a worktree it was only asked to use.

Because this makes it easy for two threads to share a folder, rewinding one of them with "Revert
files too" is refused while another thread uses the same worktree, as T3 does.

## What T3 does

- There is no "existing worktree" entry on the new-thread page. The branch picker badges a branch
  that is checked out elsewhere as `worktree`. In "current checkout" mode, picking such a branch
  moves the draft into that worktree. In "new worktree" mode the picker only chooses a base.
- The list comes from `vcs.listRefs` (`refs[].worktreePath`). The server leaves out worktrees git
  reports as prunable and those whose folder is gone. A worktree with a detached `HEAD` has no
  branch, so it does not appear. No RPC lists worktrees on their own.
- Before using a listed worktree, the web client re-reads the refs *in that folder* and checks that
  the branch is still checked out there, because the list can be stale.
- "Previous worktree" is the most recently updated unarchived thread's worktree.
- The launch is `orchestration.launchThread` with `workspaceStrategy`
  `{type: "existing_worktree", worktreePath, branch?}`. The server does not check that the path is
  one of the project's worktrees. The MCP tool `t3_thread_launch` does check.
- With a first message, T3 runs the project's setup script in an existing worktree too.
- Deleting a thread may offer to remove its worktree, but only when no other thread, archived ones
  included, uses it (`orchestration.getWorktreeThreadIds`).
- A file restore on rewind is refused when another thread, side chat or live session shares the
  folder (`CheckpointRestoreSafety`).
- The scheduled-task editors (web and mobile) let you type a checkout path for `existing_worktree`.

**Where Kiln matches:** the wire commands and fields, the source of the list, its filtering of dead
worktrees, the confirm-before-use read, and the restore safety rule.

**Where Kiln differs, on purpose:** an explicit menu entry instead of a side effect of picking a
branch (Kiln's current-checkout branch label is read-only), and no setup-script run (Open
questions 1 and 2).

## What Kiln has and what is missing

Already there:

- `existing_worktree` in the protocol types, handled by `orchestration.launchThread`: it checks the
  folder exists and binds `branch` and `worktreePath` on `thread.create`.
- "Previous worktree" on the new-thread page, which already sends that strategy.
- `vcs.listRefs` returns `worktreePath` per ref, on our server and from real T3 servers. The client
  drops the field.
- A paged, searchable ref picker for the base branch.
- Scheduled tasks can target an existing checkout path; `create_threads` shares the caller's
  worktree; `t3_worktree_list` lists refs with their worktrees.
- Thread delete and archive never remove a worktree.

Missing:

- Any way to choose a worktree other than the previous one.
- Our ref listing (the RPC and the separate one behind `t3_worktree_list`) reports worktrees that
  are prunable or deleted.
- Rewind with file restore only checks that the thread has a worktree of its own, not that no other
  thread is in it. It runs `git restore` and `git clean -fd`, so it can destroy another thread's
  work. Previous worktree and `create_threads` already expose this; NT2 makes it much easier to hit.

## User Stories

1. As a user starting a thread, I want an "Existing worktree…" choice in the Workspace menu, so that I can reuse a worktree instead of making one.
2. As a user, I want the list to include worktrees earlier threads made, so that I can continue related work in them.
3. As a user, I want the list to include worktrees I made by hand or with worktrunk, so that Kiln fits how I already work.
4. As a user, I want worktrees whose threads are all archived or deleted to be listed, so that leftover work is still reachable.
5. As a user, I want each row to show its branch, so that I can recognise the worktree.
6. As a user, I want each row to show its folder, so that I can tell similar branches apart.
7. As a user, I want each row to say how many threads use the worktree, so that I know whether I will be sharing it.
8. As a user, I want a row to say when an agent is running in it, so that I do not start a second one by accident.
9. As a user, I want to search by branch or folder, so that I can find one among many.
10. As a user with a very large repository, I want every worktree listed even when its branch is far down the ref list, so that none are silently missing.
11. As a user, I want the project's own checkout left out of the list, so that "Current checkout" stays the one way to choose it.
12. As a user, I want deleted or prunable worktrees left out, so that I cannot pick a dead folder.
13. As a user, I want to be told when there are no other worktrees, so that an empty list is not mistaken for a failure.
14. As a user, I want to see that the list is loading, and why it failed if it did, so that I can retry.
15. As a user, I want the list read afresh each time I open it, so that worktrees made a moment ago appear.
16. As a user, I want my pick checked against the worktree's live branch, so that the thread is not labelled with a branch that is no longer checked out.
17. As a user, I want a clear message when the picked worktree has gone or changed, so that I can pick again.
18. As a user, I want the workspace button and branch label to show what I picked, so that I know where the thread will run before sending.
19. As a user, I want my typed message, attachments, model and runtime mode kept when I change the workspace, so that I do not retype anything.
20. As a user, I want to switch back to Current checkout or New worktree after picking, so that a pick is not a commitment.
21. As a user, I want the thread to start in the picked folder on first send, so that the agent works on that branch.
22. As a user, I want no new branch, worktree or setup run when I use an existing one, so that nothing in it changes before my message.
23. As a user, I want a refused launch to leave my draft intact with the reason, so that I can fix it and resend.
24. As a user, I want an unsent draft to remember its picked worktree, so that visiting another thread does not lose it.
25. As a user, I want a restored draft whose worktree is gone to fall back to Current checkout, so that I cannot send into nothing.
26. As a user with a remote machine, I want the list to show that machine's worktrees, so that I can use them from here.
27. As a user connected to a real T3 server, I want the same picker to work, so that Kiln stays a full client for it.
28. As a user who switches the draft to another machine, I want the picked worktree cleared, so that a path from one machine is never sent to another.
29. As a user, I want a project that is not a git repository, and "No project", to offer no worktree choice, so that the menu has no dead entries.
30. As a user, I want "Previous worktree" to keep working as a one-click shortcut, so that the common case stays fast.
31. As a user, I want an explicit pick not to become the default for later drafts, so that new threads do not pile into one folder unnoticed.
32. As a user sharing a worktree between threads, I want "Revert files too" refused with an explanation, so that rewinding one thread cannot destroy another's work.
33. As a user sharing a worktree, I want to still rewind the conversation while keeping files, so that rewind stays useful.
34. As a user who deletes the other threads, I want file restore to work again, so that the restriction lasts only while the folder is shared.
35. As a user, I want deleting or archiving a thread to leave the worktree alone, so that my hand-made worktrees are never lost.
36. As a user of the T3 mobile app connected to Kiln, I want the same refusals and the same ref list, so that behaviour does not depend on the client.
37. As an agent using `t3_worktree_list`, I want dead worktrees left out, so that I do not launch into a missing folder.
38. As a keyboard user, I want to open the picker, move through rows, pick and dismiss it without the mouse, so that I can start threads quickly.
39. As a screen-reader user, I want the menu entry, search box and rows to have descriptive names and a Click action, so that I can use the picker.

## Implementation Decisions

### Wire

No new RPCs, commands or fields.

- List: `vcs.listRefs {cwd, refKind: "local", cursor?, limit: 200, query?}`; use
  `refs[].{name, current, worktreePath}`.
- Confirm: `vcs.listRefs {cwd: <worktreePath>, query: <branch>, refKind: "local", limit: 1}`; the
  returned ref must have that name and `current: true`.
- Launch: `orchestration.launchThread` with
  `workspaceStrategy: {type: "existing_worktree", worktreePath, branch}`. `worktreePath` is sent
  exactly as listed; `branch` is the ref's name.
- Rewind: `checkpoint.rollback` with `restoreFiles` unchanged; refusals use the existing
  `File restore requires an isolated worktree. …` message and error shape.

### Git and server

- The worktree listing learns git's `prunable` marker. Both ref listings leave out worktrees that
  are prunable or whose folder does not exist (`worktreePath: null` for that branch).
- `orchestration.launchThread` keeps its current checks (folder exists). It does not require the
  path to be a listed worktree, matching T3, since scratch folders use the same strategy.
- Rewind with file restore is refused when another thread that is not deleted (archived ones
  included) overlaps the folder being restored. "Overlaps" means that thread's `worktreePath` (or,
  without one, its project root), or one of its checkpoint scopes' folders, equals, contains or is
  contained by it, after resolving symlinks.
- T3's two exemptions apply: an idle side chat that ran no command, file or tool items, and a
  stopped or finished subagent of this thread with no unsettled work. Where Kiln cannot tell, the
  folder counts as shared.
- The check is made both when the command is decided and again when the rollback effect runs,
  because a folder can become shared in between. The domain stays pure: the server resolves paths
  and passes the answer in.

### Client model

- The workspace mode gains an existing-worktree choice that carries the picked path and branch.
  It produces the same launch plan "Previous worktree" does today.
- The menu offers it for a git project only. The entry opens the picker; it does not select a mode
  until a row is picked.
- Opening the picker pages through all local refs and keeps those with a `worktreePath`. Search
  filters that set in the client, over branch and folder. Late answers for a closed picker, another
  project or another machine are ignored.
- The project's own checkout is excluded: the ref marked `current`, and any worktree path that is
  or contains the project's folder (covers a detached `HEAD` and a project in a subfolder).
- Rows are ordered as the server lists their branches (newest commit first). The thread count and
  running state come from the threads the client already holds for that machine, matched on
  `worktreePath`.
- A row whose thread is still preparing its workspace is disabled ("Still being set up"), because
  the server may be about to rename that branch.
- Picking runs the confirm read. On failure the draft keeps its previous workspace and shows why.
  A later pick wins over an earlier confirm still in flight.
- While an existing worktree is selected, the branch control is a read-only label with its branch.
- The pick is not recorded as the project's remembered workspace mode.
- It is kept with a stashed draft, dropped on a machine change, and dropped if a later listing no
  longer has it.

### Accessibility

The menu entry is named "Existing worktree…". Rows are named for branch, folder and use, for
example "Worktree kiln/fix-login at <folder>, 2 threads, running", with a Click action routed
through the same path as pointer and keyboard. Verify with headless `agent-desktop` on an isolated
Kiln.

### Behaviour of a shared worktree

| Area | Behaviour |
| --- | --- |
| Concurrent runs | Allowed, as T3. The picker shows who is there. |
| Turn checkpoints and diffs | Each thread keeps its own refs, but a snapshot is of the whole folder, so a turn's diff can include another thread's edits. Accepted, as T3. |
| Rewind, restore files | Refused while shared. |
| Rewind, keep files | Unchanged. |
| Settle scripts | Unchanged: they run in the settled thread's worktree unless its parent shares it. |
| Delete, archive, cleanup | Nothing removes the worktree. |
| Failed launch | Nothing is removed; only a worktree the launch itself created ever is. |
| Git actions | Unchanged; they act on the shared folder. |

### Interaction with NT1

NT1 (`NT1-worktree-branch-name.md`) adds naming for a **new** worktree on the same page. Its
controls show only in New worktree mode, and its name is never sent with `existing_worktree`.
Switching modes should keep what was typed for NT1. Both tickets touch the workspace mode, the
launch plan and the draft pickers, so build them one after the other.

## Testing Decisions

Good tests drive a public seam and assert what a user or client can observe: what the picker offers,
the command sent, the RPC answer, the files on disk. They do not assert internal state. Git tests
use real temporary repositories.

Seams, all existing:

1. **Draft model** (app state: updates in, commands and view data out). The main seam: menu options,
   paging and filtering, exclusions, use counts, disabled rows, confirm success, failure and race,
   the launch plan, stash and restore, machine switch, remembered mode. Prior art: the draft tests
   for previous worktree and branch search, and the client mapping test for
   `existing_worktree`.
2. **GPUI UI test**: open the menu, open the picker, search, pick by keyboard, send, and see the
   launch carry the strategy. Prior art: the base-branch picker and first-send UI tests.
3. **Server integration over RPC** (real repository, fake provider): `vcs.listRefs` omits a deleted
   and a prunable worktree; launch into a hand-made worktree runs the provider there and creates no
   branch or worktree; rewind with restore is refused with two threads (including one archived),
   leaves files untouched, and succeeds once the other is deleted; both exemptions; delete leaves
   the folder. Prior art: the checkpoint, worktree preparation and MCP orchestrator tests.
4. **Client backend against our server**: list, confirm and launch end to end. Prior art: the
   existing `existing_worktree` case in the client backend tests.

The `t3_worktree_list` filtering is covered at the existing MCP server seam. Compare the ref listing
for a deleted worktree against an isolated real T3 server before settling the fixture.

## Out of Scope

- Naming a new worktree or branch (NT1).
- Listing worktrees with a detached `HEAD` (no wire source without a new RPC).
- Typing an arbitrary folder path on the new-thread page.
- Moving an existing thread into another worktree, or switching branches inside one.
- Offering to remove a worktree on thread delete, storage cleanup, and
  `orchestration.getWorktreeThreadIds`.
- Running setup scripts in an existing worktree.
- T3's worktree check on `t3_thread_launch`'s `existing_worktree` path (a small parity gap worth
  its own ticket).
- Following a branch rename or switch across threads that share a worktree.
- Task folders (multi-repository worktrees).
- Codex and ACP rewind.

## Further Notes

The restore safety rule closes the "shared-worktree safety checks" half of F4's deferred item in
`docs/PLAN.md`, and `orchestration.md` §5.3a should be updated with it. It is a data-loss fix that
stands alone and can be built and merged first.

### Open questions

1. **An explicit menu entry, or T3's way (picking a `worktree`-badged branch moves the draft)?**
   Recommended: the explicit entry. It matches the request, is easier to find, and Kiln's
   current-checkout branch label is not a picker. The wire traffic is the same.
2. **Run the setup script when starting in an existing worktree, as T3 does with a first message?**
   Recommended: no. The script is marked "run on worktree create", and re-running it can disturb a
   folder another agent is working in. This keeps today's Kiln behaviour for Previous worktree and
   `create_threads`. Saying yes would mean sending these launches through the preparing-run path.
3. **Keep "Previous worktree" alongside the new entry?** Recommended: yes, as T3 has it.
4. **Remember an explicit pick as the project's default?** Recommended: no.
5. **Warn or confirm when picking a worktree with a running agent?** Recommended: no dialog; the
   row says it is running.
