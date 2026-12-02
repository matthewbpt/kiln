# Issue tracking

How T3 Code links issues to threads, reads them, and shows them, and what this build does of it.
The issue counterpart of [`pull-requests.md`](pull-requests.md); sources are under
`/Users/matthew/Projects/reference/t3code`, paths below are relative to it. This is the spec for
ticket F6. Fixtures were captured from `t3 serve` 0.1.13 by
`crates/kiln-client/tests/real_t3_issues.rs` (ignored; needs `~/.t3/bin/t3`, `git` and a signed-in
`gh`; reads one public issue, writes nothing).

## 1. Data model (`packages/contracts/src/issue.ts`)

A thread carries `issues: ThreadIssueLink[]` (optional on `OrchestrationV2AppThread` and thread
shells, `orchestrationV2.ts:515`). Field order matters on the wire:

| Field | Meaning |
| ----- | ------- |
| `tracker`, `host`, `scope`, `key` | `ThreadIssueKey`. `tracker` is `github` (`gitlab`, `linear`, `jira` elsewhere); `host` is always written (`github.com`); `scope` is `owner/repo`; `key` is the issue number as a string. |
| `projectId` | The project the issue is read through, which need not own it. |
| `url` | What the agent or user handed over. |
| `source` | `manual` or `agent` (no `created`/`stack` kinds as pull requests have). |
| `linkedAt` | ISO time of the link. |
| `displayKey`, `title` | As the tracker named the issue **when it was linked**. |

**Nothing refreshes a link** (`ThreadIssueService.ts` header): the title is a snapshot, and whatever
shows the issue's state reads `issues.detail`. Identity is `threadIssueKeyOf`: tracker, host and
scope lower-cased, key as written.

## 2. Commands and events

| Command | Effect | Event |
| ------- | ------ | ----- |
| `thread.issue.link` `{threadId, tracker, host, scope, key, projectId, url, displayKey, title, source}` | Appends a link (host lower-cased and trimmed, scope and key trimmed, `linkedAt` = now) and moves `updatedAt`. Already linked: nothing changes. | `thread.issue-synced` (whole thread) |
| `thread.issue.unlink` `{threadId, tracker, host, scope, key}` | Removes the link; moves `updatedAt` only if it was there. | `thread.issue-synced` |

Deleted threads reject both (`ThreadDeleted`). `thread.issue-synced` is a
thread-carrying event like `thread.pull-request-synced`: the projection keeps the payload's
`updatedAt` (`Orchestrator.ts:5477-5500`, `orchestrationV2.ts:2223`).

## 3. RPCs

| Method | Input → output |
| ------ | -------------- |
| `issues.detail` | `IssueRef {projectId, tracker, host?, scope, key}` + `refresh?` → `IssueDetail` |
| `issues.list` | `IssueListInput` → `IssueListResult {viewers, trackers, entries, errors, nextCursors, scopes?}` |
| `issues.comments` | `IssueRef` + `cursor` → `{comments, nextCursor}` |
| `issues.create` | `IssueScopeRef` + `title, body, labels, assignees` → `{key, displayKey, url}` (scope `source-control:write`) |
| `issues.comment` / `issues.setState` | `IssueRef` + `body` / `state` → void (scope `source-control:write`) |
| `issues.linkedThreads` | `ThreadIssueKey` → `{threads:[{id, projectId, title, archivedAt, settled}]}`, most recently active first, side chats and deleted threads left out |
| `issues.templates`, `.candidates`, `.update`, `.react`, `issueTrackers.*` | Not served (see §7). |

Failures are `IssueUnavailableError {reason: tool-missing | unauthenticated | tracker-unsupported}`
and `IssueOperationError {operation, detail, reason?: not-found | read-only | rate-limited,
retryAt?}`. A project serves a reference when its remote is on the reference's host; another
repository on that host is served **read-only** (`writable: false`, writes fail `read-only`).

`IssueDetail` = the summary (`tracker, host, scope, key, displayKey, title, url, author, state,
createdAt, updatedAt, closedAt, assignees, labels, commentCount`) + `projectId, projectTitle,
writable, capabilities, viewerPermissions, states, viewer, body, reactions?, comments,
commentsCursor, events, linkedPullRequests`. `state` is `{category: open|closed, name,
closeReason?}`; GitHub repositories without issue statuses offer `Open`, `Completed`, `Not
planned`, `Duplicate` (`ISSUE_STATES`). T3 reads the latest 30 comments and a cursor for older.

T3 caches a successful detail read for 30 s (`DETAIL_CACHE_TTL`), drops it on any write to that
issue, and does not cache failures.

## 4. GitHub reads (`packages/source-control-github`)

T3 reads GraphQL with a token from `gh auth token`. This build runs `gh issue view|list|create|
comment|close|reopen` through the `SourceControl` seam (§6), which yields the same fields minus
avatars, issue statuses, the timeline and closing-PR details.

## 5. MCP tools (`apps/server/src/mcp/toolkits/issues`)

Capability `issues` (granted to thread credentials, **not** to outside OAuth clients: a real
server answers them `MCP credential does not grant the issues capability.`). Definitions are
from the real `tools/list`. In listing order: `list_issues`, `read_issue`, `create_issue`,
`comment_on_issue`, `set_issue_state`, `link_issue`, `unlink_issue`, `list_thread_issues`.

- Target = `url`, or `key` (+ `projectId`, default the caller thread's project). A URL is served
  by whichever project is a checkout of its repository, read-only when none is.
- `link_issue` reads the issue (it must exist, and it names the link), dispatches
  `thread.issue.link` with source `agent` → `{projectId, tracker, host, scope, key, url,
  alreadyLinked}`. `unlink_issue` → `{…identity, url?, wasLinked}` (`url` only when it was linked).
  Both are `writesThreads`: the target thread is checked against the caller's limits.
- `create_issue`, `comment_on_issue`, `set_issue_state` are `writesWithCapability`: refused for a
  read-only client and for fenced linked work.
- `list_thread_issues` → `{issues:[{…identity, source, displayKey, title}]}` straight from the
  thread's links, as linked.
- `list_issues` → `{issues, nextCursors, errors}`; `read_issue` → the issue with up to 30
  comments, `commentsTruncated`, `linkedPullRequests`.

## 6. This build (F6)

Done:

- Types: `ThreadIssueLink`/`ThreadIssueKey`/`IssueLinkSource` (`kiln-protocol` `orchestration/issue.rs`),
  typed `thread.issues` on threads and shells, typed `thread.issue.link|unlink` commands;
  `kiln_protocol::issue` for the RPC shapes. Round-trip tests against the real-server fixture
  (`tests/fixtures/issues.json`).
- Domain: `decide/issue.rs` (link/unlink as §2); `thread.issue-synced` was already projected by
  domain, store and client.
- Server: `issues::IssueService` over `SourceControl` (new methods `issue`, `issues`,
  `create_issue`, `comment_on_issue`, `set_issue_state`; `GhCli` implements them, `FakeSourceControl`
  records every write and sends nothing). It keeps a read for 30 s like T3 and backs a failing
  read off the way pull request refresh does: 60 s doubling to 15 min after a failure, 15 min
  for a missing/unauthenticated `gh` or a not-found issue, a per-host pause after a rate limit
  (the host's reset, else 30 s doubling); `refresh: true` asks anyway unless the host is paused.
  The key is validated as digits before it reaches `gh`.
- RPCs `issues.list|detail|comments|create|comment|setState|linkedThreads`; the eight MCP tools
  (`mcp_issues.rs`); the tool count in `tests/mcp_mount.rs` is 38.
- App: a sidebar badge (glyph coloured by the issue's state once read, the number, or a count),
  a header chip (`#12 · Open +1`) that opens the issue and shows a hover card (scope, key, state,
  title, author, opened date, comments), an *Issues ▸ Open / Unlink* thread submenu. States are
  read through `issues.detail` for each thread with a link when the snapshot or thread arrives
  and again on opening the thread when the last read is a minute old.

Differences, by design:

- GitHub only. A project with no `github` remote has no issues (`tracker-unsupported`).
- No periodic refresh of links — T3 has none. The brief's "refresh with back-off" is the read
  cache and back-off above.
- GitHub issue statuses (`Backlog`, `In review` …), timelines, reactions, edits, labels and
  assignee candidates, issue templates and linked pull request details are not read (`gh issue`
  has no shape for them). `capabilities` says so (`edit`, `labels`, `assignees`, `reactions`,
  `templates`, `linkedPullRequests`, `events` false), so a client does not offer them.
- `issues.list` has no cursors: `limit` (default 50, max 200) per repository, `nextCursors` is
  empty. `involvement`, `labels`, `assignee` and `sort` are ignored.
- The environment does not advertise `issues` / `issueLinkedThreads` (as it does not advertise
  `pullRequests`): T3's own client would then call `issues.templates`, `issueTrackers.list` and
  the rest of the family, which this server does not serve.
- MCP failures use `OrchestratorMcpFailure` with T3's messages, not per-case tagged errors.
  `comment_on_issue` has no `audience` here: the advertised 0.1.13 schema has none.

Deferred: the Issues page and detail panel, link-by-URL dialog and the `#` composer trigger,
the *linked threads* count on an issue, listing continuation cursors, settlement on issue state
(T3 settles on `thread.issue-synced` only to re-evaluate, never on the issue's state).
