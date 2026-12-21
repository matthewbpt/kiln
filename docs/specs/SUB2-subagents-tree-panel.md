# SUB2: Subagents as a tree in the right panel

Status: ready for an agent. Crates: `kiln-app` (mainly), `kiln-client` (only if a pure derivation fits
there better). No server, protocol or wire change.
Background: `docs/reference/orchestration.md` §1.4a (where delegated children show), DONE rows UI12
(Tasks tab), F8 (opening a task), TASK1 (follow-up rows), SUB1 (Claude's own subagents).

**Upstream source.** T3 added this on 2026-12-09 (`db982ed7f4`, "feat(web,mobile): add subagents
panel, inspector parity, and lineage side-panel routing (#49751)"), **after** our reference clone
(`1068d8a6`, 2026-11-28). Citations below are to upstream `main` at `b379a1876b` (2026-12-21). Read
them read-only with
`gh api repos/pingdotgg/t3code/contents/<path>?ref=b379a1876b --jq .content | base64 -d`, and don't
modify the local clone. Paths: `TS` = `packages/client-runtime/src/state/threadSubagents.ts`, `SD` =
`packages/client-runtime/src/state/subagentDisplay.ts`, `SH` =
`packages/client-runtime/src/state/threadShell.ts`, `P` =
`apps/web/src/components/chat/ThreadSubagentsPanel.tsx`, `RT` =
`apps/web/src/components/RightPanelTabs.tsx`, `SR` = `apps/web/src/components/sidebar/SidebarThreadRow.tsx`.

## Problem Statement

When a thread starts agents, and those agents start agents of their own, I can't see the family. In
Kiln today:

- The right panel's **Tasks** tab lists only the selected thread's **direct** tasks, as a flat list of
  bordered cards. A task's own subagents, or the tasks a delegated child delegated in turn, don't
  appear until I open that child and look at its Tasks tab.
- A nested Claude subagent (one subagent's `Agent` call) is listed flat next to its launcher.
- A finished task's result is a single truncated line. Nothing shows how long it ran or when it ended.
- The sidebar hides child threads (correct, as T3), but a parent row gives no sign that subagents are
  running under it.

T3's **Subagents** panel shows the whole family as one tree: every agent the thread started, the
agents those started, and so on. Each row has the provider avatar with a status dot, title, model,
status with elapsed time, a child count, and the result or progress. A footer gives the totals:
"5 working · 1 done · 6 subagents". T3's sidebar rows also show a running-subagent badge.

(The tree is in T3's right panel, not its left sidebar. T3's sidebar still hides every subagent
thread: `isListedThreadLineage`, upstream `packages/contracts/src/orchestrationV2.ts:261-268`. Its
only subagent element there is the badge.)

## Solution

Replace the Tasks tab's flat list with T3's Subagents tree, and rename the tab **Subagents**:

- **Top level:** the thread's own subagents, whether delegated (`delegate_task`), the provider's own
  (SUB1) or running on another machine.
- **Nested:** each child's descendants. Nested agents of the same provider session hang under their
  launcher, and deeper children under the child thread that started them.
- **Each row:** provider avatar with a status dot, title, model, status and elapsed time, a child
  count, the result or progress, and "N ago" when finished.
- **Footer:** "N working · N done · … · N subagents" for the whole tree.
- **Clicking a row** opens it as today: a child thread in the main view, a remote read (F8), or F8's
  detail pane for a row without a thread.

In the sidebar, a thread with running subagents shows T3's bot badge with the count.

## User Stories

1. As a user, I want every agent a thread started, and every agent those started, in one tree, so that I can see the whole family at once.
2. As a user, I want nested agents indented under the agent that started them, with a connector line, so that I can tell who started whom.
3. As a user, I want a count of each row's direct children, so that I know a branch has more under it.
4. As a user, I want active branches listed first, then the most recently updated, so that what's happening now is on top.
5. As a user, I want each row to show the provider and a status dot, so that I can scan the tree's state at a glance.
6. As a user, I want "Running · 6m" on running rows and the duration on finished ones, so that I know how long each took.
7. As a user, I want "Needs approval" / "Needs input" on a row whose agent is waiting on me, so that I find it quickly.
8. As a user, I want the model and the result (or latest progress) under the title, so that I get the gist without opening it.
9. As a user, I want finished rows to say how long ago they finished, so that I know how fresh the result is.
10. As a user, I want a row's branch shown when it differs from the parent's, so that I know which worktree it changed.
11. As a user, I want a footer counting working, done, failed and stopped agents across the tree, so that I see the totals.
12. As a user, I want to click any row, at any depth, to open that agent's thread, so that I can read what it did.
13. As a user, I want rows on another machine marked "on {machine}" and opened as F8 does, so that remote work is in the same tree.
14. As a user, I want subagents of a rolled-back run left out, so that the tree only shows what still counts.
15. As a user, I want a delegated child I sent a follow-up to listed once, with its latest status, so that the tree doesn't repeat it.
16. As a user, I want "No subagents yet" when there are none, so that an empty panel isn't confusing.
17. As a user, I want the sidebar row of a thread with running subagents to show a bot badge with the count, so that I know agents are working under it without opening it.
18. As a keyboard user, I want to move through the rows and open one with Enter, so that I don't need the pointer.
19. As a screen-reader user, I want the list named "Subagents" and each row named for its agent and status, so that I can navigate it.
20. As a user connected to a real T3 server, I want its threads' trees to look the same, so that it doesn't matter which server I'm on.

## Implementation Decisions

**Data: one pure derivation, as T3's `deriveThreadSubagentsOverview` (`TS:658-1342`)**

Port it as a pure function in `kiln-app`'s model, next to `model/tasks.rs`, returning rows with a
depth. The web and both mobile apps share it upstream, and it is the source of truth. Inputs:

- the selected thread's projection rows (`subagents`, `runs`), which the Tasks tab already reads;
- the shell list, walked breadth-first from the thread by `lineage.parentThreadId`. Only
  `relationshipToParent == "subagent"` and not `sideChat` qualify (`SH:1348-1399`).

Rules:

- **Roots** (`TS:801-839`):
  - the latest `subagents` row per `childThreadId` (`selectLatestSubagentsByChildThread`), so
    follow-ups collapse into one row (this replaces TASK1's separate follow-up rows);
  - direct child shells with no projection row, whose launcher is `forkedFrom.nodeId`;
  - provider-native rows with no thread.
- **Nested native agents** hang under their launcher by `subagent.parentNodeId` when it is one of
  this thread's launcher ids (`TS:840-852`). SUB1's nested Claude subagents land here.
- **Deeper levels** come from shells only: `lineage.parentThreadId == row.childThreadId`
  (`TS:908-922`). A child's own projection is never fetched.
- **Remote children** (`remoteChild`) are depth-0 rows, one per `environmentId:threadId`, preferring
  the newest and active (`TS:737-758`, `394-405`).
- **Left out** (`TS:519-561`, `683-698`): subagents of runs whose status is `rolled_back`, and
  shells only those runs reference; side chats; hidden threads.
- **Order at every level:** a subtree with anything active first, then `sortTimeMs` descending, then
  key (`TS:492-500`, `1116-1120`). `sortTimeMs` is the latest of `startedAt`, `completedAt`, the row's
  `updatedAt`, and the child shell's `updatedAt` / `createdAt` (`TS:948-954`).
- **Depth** is unlimited; the indent stops growing at 3.
- **Child count** = direct children only (`TS:944`).
- **Footer counts** every row, nested included (`TS:1234-1254`).

**Wire**

No new RPC. Upstream reads `orchestration.getThreadFamily` because its client subscribes to the shell
with `omitIdleSubagents`, which drops idle children. Kiln's client never sets that flag, and Kiln's
server ignores it, so the shell list already holds every child, against our server and real T3 servers
alike. Keep it that way, and note in `orchestration.md` that the tree depends on it. Upstream does
the same for servers that don't advertise `shellThreadFamilies` (`threadFamilies.ts:112-113`).

**Row (`P:443-828`, layout `P:235-349`)**

- **Indent:** `min(depth, 3) × 1.25rem` (upstream padding `0.5 + d × 1.25rem`), with an L-shaped
  connector at `1.25 + (d − 1) × 1.25rem` (`P:250`, `297-307`).
- **Avatar:** the provider icon in a 24 px circle with a status dot (`V2LifecycleRow.tsx:217-238`,
  `302-310`); a bot icon when there is no provider. Dot colours (use Kiln tokens):

  | Status | Dot |
  |---|---|
  | pending, running, waiting | info |
  | idle | muted, 50% |
  | completed | success |
  | failed | destructive |
  | cancelled, interrupted | muted, 60% |

- **Title:** the first non-empty of the child shell's title, the subagent title, the prompt's first
  line, and "Subagent", passed through `formatSubagentDisplayTitle` (`SD:74-81`: drop a leading
  `Subagent:`; `/root/a/b_c` → "B C").
- **Child badge:** a fork icon and the count, when above 0 (`P:658-663`).
- **Trailing** (`SubagentRowTrailing`, `P:196-233`):
  - The status label is shown when the row is active, failed, waiting or needs attention, or has no
    elapsed time; then ` · ` and the compact elapsed time.
  - Labels (`ThreadRelationshipIcon.tsx:13-43`): Running, Queued, Waiting, Done, Failed, Stopped,
    Starting, Reverted, plus "Needs approval" / "Needs input" for a child with a pending request.
  - Compact elapsed (`AgentElapsed.tsx:32-43`): `Ns`, `Nm`, `Nh Mm` (from 1 h up to 10 h), then `Nh`.
    So a running row reads "Running · 6m" and a finished one "24s".
  - Colour: info when active or needing attention, destructive when failed, else muted.
- **Meta line:**
  - the model label;
  - a branch chip, only when the child's branch differs from the parent's;
  - ` · ` and the preview: `subagentDetailPreview` (`SD:161-200`), the result when finished, else the
    progress, at most 280 characters, compacted to one line;
  - finished rows also show "N ago", right-aligned, from `updatedAt`.
- **Remote rows:** the badge "on {machine}" (`P:351-441`).
- **The F8 detail pane** stays for rows with no thread and no `remoteChild`.

**Panel**

- **Tab title:** "Subagents" (was "Tasks"), with the working count as today. `PanelView::Tasks` may
  keep its name in code, but the remembered panel view must still restore.
- **Footer** (`P:1056-1068`): `summarizeSubagentStatuses` (`SD:48-72`) + ` · ` + "N subagent(s)".
  - The summary counts, in this order: working (pending, running, waiting), done (completed), failed,
    stopped (cancelled, interrupted), idle.
  - Zero counts are dropped and the rest joined with ` · `.
  - Example: "5 working · 1 done · 6 subagents".
  - It replaces today's toolbar summary.
- **Empty:** "No subagents yet" (`P:932-970`). Upstream's loading and error states come from the
  family read, which we don't use.
- **The header's Tasks button** becomes Subagents; same behaviour.

**Opening a row**

- Same as today: a child thread opens in the main view with the ← parent header (UI12), a remote
  child opens as F8 does, and a threadless native row opens F8's detail pane.
- The parent link of a nested child is its lineage parent, so ← goes one level up.
- The sidebar keeps the nearest listed ancestor lit, as now.

**Sidebar badge (`SR:1617-1641`)**

- A listed thread whose shell `runningSubagentCount` is above 0 shows a bot icon and the count in its
  row.
- Accessible name and tooltip: "{n} subagent running" / "{n} subagents running".
- Kiln already reads `running_subagent_count` for Working state (`model/tasks.rs`); this only draws
  it.

**Accessible names**

| Control | Role | Name |
|---|---|---|
| Tree | List | `Subagents` |
| Row | Button | `Open <title>, <status>` |
| Sidebar badge | Text | `{n} subagent(s) running` |

Each row exposes Click, routed through the same behaviour as pointer and keyboard (Enter). Keep the
element ids rows have today (`task-<child thread id>`), so UI12/F8 tests keep working where they still
apply.

**Docs**

- Update `orchestration.md` §1.4a: the Subagents panel as T3's surface for children, and the
  dependency on full shells.
- Update the UI12 description where it names the Tasks tab.
- Record the ticket in `DONE.md`.

## Testing Decisions

- **Main seam: the pure derivation**, as unit tests on shells and projection rows in, rows with
  depth out. Port upstream's `threadSubagents` tests where they cover what we build. Fetch them
  read-only:
  `packages/client-runtime/src/state/threadSubagents.test.ts` at `b379a1876b`. Cases to cover:
  - delegated child with its own delegated child, two levels;
  - nested native subagents by `parentNodeId`;
  - a shell child without a projection row;
  - a follow-up collapsing into one row;
  - remote children de-duplicated;
  - rolled-back runs left out;
  - ordering with an active grandchild lifting its branch;
  - child counts;
  - the footer summary;
  - title formatting;
  - compact elapsed.
- **Headless UI tests** (prior art: the UI12 and F8 Tasks tests):
  - the tree draws a nested child under its parent, indented, with the child badge;
  - clicking a grandchild opens it, and ← goes to its parent;
  - the footer text;
  - "No subagents yet";
  - the sidebar badge appears and goes when the count drops;
  - roles and labels.
- **Accessibility check** (required by `CLAUDE.md`): headless `agent-desktop` against an isolated
  instance (temp `KILN_HOME`, port ≠ 3773). Confirm the list and row names, Click on a row, and the
  thread it opens.
- A screenshot of a two-level tree for `docs/reference/img/`.

## Out of Scope

- Opening children in a right-panel tab, and the "Open in side panel / main view" choice and its
  setting (T3's default is the panel; Kiln opens the main view).
- The Stop button on rows (`interruptTurn {subagentId}`, `stopWorkflow`). SUB1 also left Stop out.
- Workflow groups with phases (`TS:1182-1201`).
- The hover card (`SubagentTooltipContent`).
- The thread-details "Lineage · N running" section and its "Previous agents" group
  (`ThreadRelationshipsControl.tsx:539-1341`).
- `orchestration.getThreadFamily` and `omitIdleSubagents`. Revisit if Kiln's client ever trims the
  shell.
- Opening the panel by itself when agents start (`proactivePanelsEnabled`), and the panel's "+"
  launcher menu.
