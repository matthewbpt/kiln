# Pull request tracking

How T3 Code links pull requests (PRs) to threads, keeps their state fresh, settles threads on
merge or close, and shows them. Sources are under `~/projects/reference/t3code`;
paths below are relative to it. This is the spec for ticket GH1; the last section lists what this
build does and does not cover.

## 1. Data model (`packages/contracts/src/threadPullRequest.ts`)

A thread carries three PR fields (`orchestrationV2.ts:512-514`, on `OrchestrationV2AppThread` and
therefore on thread shells and `thread.*` event payloads):

| Field | Type | Meaning |
| ----- | ---- | ------- |
| `pullRequests` | `ThreadPullRequestLink[]` | The thread's links, oldest first. The source of truth. |
| `linkedPullRequest` | `ThreadLinkedPullRequest \| null` | Legacy single link `{projectId, repository, number, url}`. Kept while it still names a visible link; cleared when that link goes. |
| `branchPullRequest` | `ThreadLinkedPullRequest \| null` | The PR the thread's *branch* has on the host (discovered, not linked). |

`ThreadPullRequestLink` = key `{host, repository, number}` + `url`, optional `repositoryWebUrl`,
`source` (`manual | created | agent | stack | stack-dismissed`), `linkedAt`, `snapshot`
(`ThreadPullRequestSnapshot | null`), `stack` (native stack `{kind:"native", id, number, url, base,
layers[{number, headBranch, state}]}` or null), optional `watch` / `endedWatch`.

`snapshot` = `{state: open|closed|merged, title, headBranch, baseBranch, isDraft, updatedAt, syncedAt,
closedAt?, mergedAt?, author?, additions?, deletions?, changedFiles?, reviewDecision?
(approved|changes-requested|review-required), checksState? (passing|failing|pending),
mergeability? (mergeable|conflicting|unknown), rebaseRequired?}`.

`stack-dismissed` is a tombstone: an unlinked stack member stays in the array (hidden from every
reader through `visibleThreadPullRequests`) so a later sync does not re-add it.

Keys are normalised (`packages/source-control-core/src/shared/threadPullRequests.ts`):
`host` and `repository` lower-cased, identity is `host/repository#number`. Hosts: GitHub, GitLab,
Bitbucket, Azure DevOps, Forgejo and others, each with its own URL shape; GitHub's is
`https://<host>/<owner>/<repo>/pull/<n>`.

Derived (never stored):

- **Chains** (`resolveThreadPullRequestChains`): native stacks first (links sharing `stack.id`,
  ordered by `stack.layers`), then *derived* chains from `snapshot.baseBranch == other.headBranch`.
- **Badge** (`resolveThreadPullRequestBadge`): over the visible links, `state` = `draft` if every
  link is an open draft, else `open` if any is open (a link with no snapshot counts as open), else
  `merged` if all merged, else `closed`. Kind `stack` when more than one link forms a single chain,
  else `pull-request` with `others = visible - 1`.
- **Current PR** (`resolveThreadCurrentPullRequest`): the one open link; with several open, the top
  of the newest chain; none open: the only chain's top, else the most recently updated.
- `pullRequestCount` / `openPullRequestCount` exist only on the MCP `t3_thread_read`/`t3_thread_list`
  thread summaries (`OrchestratorMcpService.ts:969-995`): count of visible links / of those whose
  snapshot is null or open. Not on shells.

## 2. Commands and events (`orchestrationV2.ts:3513-3590`, `Orchestrator.ts:5366-5720`)

| Command | Effect on the thread | Event |
| ------- | -------------------- | ----- |
| `thread.pull-request.link` `{threadId, host, repository, number, url, source, repositoryWebUrl?}` | Appends a link (`snapshot:null, stack:null`). Already linked: no-op (re-linking a `stack-dismissed` one by any source but `stack` revives it). The first user link (`manual`) — or a `created` link in another repository — also keeps the thread's `branchPullRequest` as a link. | `thread.pull-request-synced` (whole thread) |
| `thread.pull-request.unlink` `{…key}` | Removes the link; a stack member (source `stack`, has a stack, or listed in a sibling's layers) becomes a `stack-dismissed` tombstone and loses its watch. Absent: no-op. | `thread.pull-request-synced` |
| `thread.pull-request-link.sync` `{…key, snapshot, stack}` | Replaces that link's snapshot and stack. Does not move `updatedAt`. | `thread.pull-request-link-updated` (payload: the link) |
| `thread.pull-request.sync` `{threadId, projectId, snapshotSequence, expected{workspaceRoot, branch, worktreePath, linkedPullRequest, branchPullRequest}, branchPullRequest, linkedPullRequest?}` | Sets `branchPullRequest` (discovery result). `linkedPullRequest` present replaces the legacy link and its `pullRequests` entry. Rejected when the project root, branch, worktree or either PR field no longer match `expected`, or (with a replacement) when the thread has had events since `snapshotSequence`. Archived threads reject. Does not move `updatedAt`. | `thread.pull-request-synced` |
| `thread.pull-request.watch` `{…key, watching, until?, checksPending?, expectedEndedWatch?, link?{url,source,repositoryWebUrl?}}` | Starts/stops a watch on a visible link (linking it first when `link` is given and none exists). Rejected on a subagent thread, and a watch start on a settled/archived thread. `expectedEndedWatch` (string or null) is the stop-race guard: a start whose link has no watch and whose `endedWatch.startedAt` differs from it was stopped since the caller looked, and stays stopped (the thread is emitted unchanged). | `thread.pull-request-synced` |
| `thread.pull-request-watch.sync` `{…key, startedAt, watch\|null, checksPendingBefore?, endedWatch?, others?[{key, startedAt, watch, checksPendingBefore?, endedWatch?, includesRemarks?}], wake?{messageId, text, notification, includesRemarks?, sections?[{text, outcome, summary}]}}` | **Server-only.** The watch reactor records a read: each entry applies only while the link's watch still has that `startedAt` (else the whole command is refused, *"The pull request watch ended or its thread settled while it was read."*); `watch: null` ends it and keeps `endedWatch`; `checksPendingBefore` restores a `checksPending` a concurrent watch call cleared. `wake` is dispatched as a message (`queue_after_active`, created by the agent, creation source server) with a `monitor` notification stamped `{kind:"monitor", pullRequest:{host, repository, number, watchStartedAt, headSha\|null, watchEnded?, section?}, otherPullRequests?}`. A wake is refused on an archived, settled or provider-native subagent thread (a quiet end still applies), and dropped when the first PR merged or closed since the read. | `thread.pull-request-link-updated` per entry, then the message's events |
| `thread.pull-request-watch.checks-reopen` | Reopens `checksPending` after a rerun (watch reactor). Not built. | `thread.pull-request-link-updated` |
| `thread.metadata.update {linkedPullRequest}` | Legacy: object links, `null` unlinks the single legacy link. | `thread.metadata-updated` |

Deleted threads reject all of them. The projection applies `thread.pull-request-link-updated` by
replacing the matching link in the thread's `pullRequests` (`applyThreadPullRequestLinkUpdate`).

## 3. Discovery and refresh (server)

Three producers feed the commands above.

**Agents and users link explicitly.** The web UI dispatches `thread.pull-request.link` (source
`manual`); agents call the MCP tools (§5, source `agent`); `pull_request_create` links with
`created`. `PullRequestSyncReactor` also links PRs an agent opened from a shell: when a
`command_execution` turn item ends, a host create command (`gh pr create` …) whose output has
URL-only lines for PRs it did not name links them (`created`, command id stable per item).

**Branch → PR lookup** (`ThreadPullRequestService.ts`): for every unarchived, unsettled thread with
a branch (or a stored `branchPullRequest`), grouped by `(project, cwd, branch)` — `cwd` is the
worktree if its `.git` exists, else the project root — the server asks the git/source-control layer
for the branch's PR (`GitManager.branchPullRequest`: `gh pr list --head <branch>`-equivalent,
open first, else the newest). It then:

- drops a result whose repository is not the project's (`repositoryIdentity.canonicalKey`);
- drops a closed/merged PR that predates the thread (`closedAt`/`mergedAt` before `createdAt`)
  unless the user checked it out;
- dispatches `thread.pull-request.sync` with `expected` = the values it read; the orchestrator
  rejects it when the thread moved meanwhile (the lookup is retried on the next trigger);
- replaces a legacy `linkedPullRequest` that merged/closed by a newly detected open one.

Triggers: `thread.created`/`unarchived`/`metadata-updated` (cached lookup), `thread.unsettled`,
`checkpoint.captured` and a terminal `run.updated` (fresh lookup), a boot backfill for the 64 most
recent settled threads, and a sweep every minute (skipped when no client is connected). A lookup
that found no PR is repeated on a backoff (`noPullRequestRechecks`).

**State refresh** (`PullRequestSyncReactor.ts`): every minute, and on `requestSync`, every visible
link of every thread is grouped by `(project, link key)` and read with one summary call. A group is
*due* when:

| Situation | Read when |
| --------- | --------- |
| refresh requested (`pullRequests.invalidate`/`reportState`, a state-change event, a shell `gh pr merge/close`, a thread settling) | immediately |
| a link has no snapshot | immediately |
| every active link is final (merged with `mergedAt`; closed for ≥ 24 h) | never |
| an open link, updated within the last 30 min | every sweep (1 min) |
| an open link nobody touched for 30 min (`QUIET_AFTER_MS`) | every 5 min (`QUIET_SYNC_INTERVAL_MS`) |
| closed (<24 h), or the host answered not-found / unreadable | every 15 min (`SLOW_SYNC_INTERVAL_MS`) |
| a read failed | after 1 min, doubling per failure up to 15 min |
| the host answered *rate limited* | the whole `(project, host)` pauses until `retryAt` |

Only unsettled threads' links are read; settled ones are read once when the thread settles, so it
settles on fresh state. Reads of one host share a batch (GitHub GraphQL; width 100, else 25).
When the summary differs from the saved snapshot (`snapshotFieldsEqual`, ignoring `syncedAt`) the
reactor dispatches `thread.pull-request-link.sync` with `syncedAt = now`. GitHub's transient
`mergeability:"unknown"` keeps the previous known value. A stack read adds missing layers as new
`source:"stack"` links.

**GitHub access** (`packages/source-control-github`): T3 does not shell out for reads. It takes a
token — a token saved in Settings, else `GH_TOKEN`/`GITHUB_TOKEN`, else `gh auth token --hostname
<host>` (5-minute cache, 10 s timeout, concurrency 4 for all `gh` runs) — and calls the GraphQL/REST
API itself (`https://api.github.com`, GHE: `https://<host>/api/graphql`). Discovery for settings
uses `gh --version` and `gh auth status --json hosts`. Errors: `GitHubCliMissingError` (no `gh`),
`GitHubNotSignedInError`, auth refused, rate limited (`retryAt` from headers; fallback cool-down
30 s doubling to 15 min), not found. A server that cannot read a host leaves the link's snapshot
as it was and re-reads on the slow cadence.

Summary field mapping (`gitHubPullRequestJson.ts`): `reviewDecision` from GitHub's
(`APPROVED`→`approved`, `CHANGES_REQUESTED`→`changes-requested`, `REVIEW_REQUIRED`→`review-required`;
falls back to the latest reviews), `mergeability` from `MERGEABLE|CONFLICTING|UNKNOWN`,
`checksState` rolled up from the status-check rollup (`rollupCheckStatuses`: any failure/cancelled
→ failing; any pending/action-required → pending; any success → passing; none → null).

## 4. Settlement (`ThreadSettlementService.ts`, `resolveAutoSettlementAt`)

Settings (server + per-project override): `sidebarAutoSettleAfterDays` (default 7, null = off),
`sidebarAutoSettleOnMerge` (default true), `sidebarAutoSettleKeepPullRequests` (default false).
For a candidate thread (unarchived, no settled override, not pinned, not opted out, nothing
pending, no background work, no watched-PR task, not snoozed, no queued turn start):

1. Links = visible links, minus terminal ones recorded *after* they ended (`linkedAt` later than
   `mergedAt`/`closedAt`: completed work, not an awaited outcome).
2. Any link with no snapshot → do not settle yet.
3. Any open link → only inactivity can settle it.
4. Otherwise the link ended latest decides: **closed** settles; **merged** settles only with
   `sidebarAutoSettleOnMerge`; and only when it ended at/after the thread's anchor = max(`createdAt`,
   latest resuming user message) — so a thread the user resumes after the merge stays open. A
   settle is dated to the thread's last activity.
5. Else, with `sidebarAutoSettleKeepPullRequests` and any PR (link, `linkedPullRequest`,
   `branchPullRequest`) → keep.
6. Else inactivity: last activity (or snooze wake) older than `sidebarAutoSettleAfterDays`.

A thread with no explicit link does not settle off a PR another thread links explicitly.

## 5. MCP tools (`apps/server/src/mcp/toolkits/pullRequests`)

`link_pull_request`, `link_pull_requests`, `unlink_pull_request`, `unlink_pull_requests`,
`list_thread_pull_requests`, `watch_pull_request`, `unwatch_pull_request` (capability
`pull-requests`, on by default; link/unlink/watch are `writesThreads`, list is `reads`), plus
`pull_request_read|list|create|update|respond|review|merge`, `write_pull_request_guides`,
`read_pull_request_guide`, `ci_logs`, `ci_rerun`. Real `tools/list` definitions are in
`crates/kiln-mcp/src/definitions.json`.

- Target = `url`, or `repository` + `number` (+ `host`, default the project's host). A URL that is
  not a PR → `PullRequestUrlInvalidError`; neither → `PullRequestTargetIncompleteError`.
- `link_pull_request` → `{host, repository, number, url, alreadyLinked, next?}`; dispatches
  `thread.pull-request.link` with source `agent`. `next` (a reminder to report to the parent)
  appears only on subagent threads.
- `link_pull_requests` → `{linked:[{host,repository,numbers}], alreadyLinked:[…], linkedCount,
  invalidUrls?, next?}` (`linkedCount` = all valid targets, new or not).
- `unlink_pull_request` → `{host, repository, number, wasLinked}`; `unlink_pull_requests {states}`
  → `{unlinked:[{host,repository,state,numbers}], unlinkedCount, remaining}`; links with no snapshot
  stay.
- `list_thread_pull_requests {states?, cursor?}` → `{pullRequests:[{host, repository, number, url,
  source, watching, state, title, headBranch, baseBranch, isDraft, stack:{kind,position,size}|null}],
  chains:[{kind,numbers}], nextCursor}`; page 50, ordered by `linkedAt host repository number`,
  cursor = that position string; empty `states` = no filter; a link without snapshot counts as open.
- `watch_pull_request {…target, until?}` / `unwatch_pull_request` → `{host, repository, number, url,
  watching, wasWatching, state?, checksState?, next?}`. A watch makes T3 wake the agent on failed
  checks, passed required checks, new comments or reviews, conflicts, merge or close
  (`PullRequestWatchReactor.ts`, `pullRequestWatch.ts`, ~1500 lines). Concurrent calls for one
  link are ordered (`PullRequestWatchService`): a call overtaken by a later one returns the current
  state without dispatching, and a start sends `expectedEndedWatch` so a stop that lands between
  its read and its dispatch wins (`kiln-server/src/pull_requests/watch_calls.rs`).

### 5.1 How a watch wakes the agent (PRW1)

The rules are T3's `pullRequestWatch.ts` (afdba59e), ported as pure functions in
`kiln-domain/src/pull_request_watch/`: `evaluate(watch, read, remarks, now)` → `Report{changes,
next, exhausted}`, and `watch_message` / `end_message` / `give_up_message` /
`unusable_host_message` / `combine_wakes` with T3's wake texts verbatim (they name "T3 Code" and
its tools). Changes: checks failed (once per failure set; a rerun that fails again wakes), required
checks passed, every check finished, no checks after `NO_CHECKS_MS`, workflow approval needed,
new or edited remarks (comments, reviews, review comments; bots' progress notes are ignored),
conflicts, a merge-queue removal. After `WAKE_LIMIT` (10) wakes with no head move, the watch ends.

The reactor (`kiln-server/src/pull_requests/watch.rs`, `PullRequestWatcher`) sweeps every 2 minutes
(and reads a new watch at once, from `thread.pull-request-synced` events): up to 4 reads at a time,
one GraphQL `gh api graphql` read per PR (`gh_watch.rs`: state, base, head, mergeability, author,
merge-queue removal, the newest 100 checks with `isRequired`, the newest 100 comments, reviews and
review threads). Then, per watch:

- **settled thread or a subagent** → ended without a read and without a wake (T3's `endsWithoutRead`).
- **merged / closed** → ended with T3's end message (`Pull request #N merged into main as abc1234
  by @x.` …), unless the agent merged or closed it itself in its last turn (`gh pr merge|close`
  naming the PR, `created.rs` `pull_requests_closed_by`): then it ends quietly.
- **open** → `evaluate`; changes become a wake; a quiet read rereads no sooner than 10 minutes
  unless the head moved or checks are pending.
- **rate limited** → that project's host pauses for 2 minutes, nothing counts as a failure.
- **other read failures** (not signed in, not found, unknown host) count; the 8th in a row ends the
  watch with T3's give-up or unusable-host message. A plain command failure does not count.

Wakes for several PRs of one thread are combined into one message (`combine_wakes`, with
`sections` and `others`); if the combined sync is refused, each is sent alone. A watched link is
pending background work (§4): a `monitor` task `pull-request-watch:<host>/<repo>#N` ("Watching pull
request #N"), `awaited` (holding settlement) unless every check has finished, the watch is not
`until: merged` and the PR is not merged; none while a run is active. The environment descriptor
advertises `threadPullRequestWatch`.

## 6. RPC

`pullRequests.*` (37 methods, `rpc-catalogue.md`) serves the detail panel and PR browser. The ones
tied to thread tracking: `pullRequests.invalidate {reference?}` and `pullRequests.reportState
{reference, state, isDraft?}` (the client saw a state change: drop caches and `requestSync`), and
`pullRequests.linkedThreads {…ref}` → `{threads:[{id, projectId, title, archivedAt, settled?}]}`.
Linking and unlinking from the UI are plain `orchestration.dispatchCommand`s.

### 6.1 `detail` and `checks`

Both take a `PullRequestRef` `{projectId, host?, repository, number}` and need `orchestration:read`.
`pullRequests.detail` answers `PullRequestDetail`, `pullRequests.checks` answers `PullRequestChecks`
`{observedAt, state, checks}` (types in `kiln-protocol/src/pull_request.rs`). Here:

- One GraphQL read (`gh_facts.rs`, T3's `PullRequestCore`) serves both, from one cache by
  `host/repository#number` (`reads.rs`): a detail may be 60 seconds old, or 10 minutes once merged;
  checks 15 seconds. So a read for either refreshes both. Callers asking at once share the read and
  its failure; failures are not kept. T3 may answer `detail` with a held older copy while it reads
  again (`allowStale`); ours never does, and ignores the field.
- A read pinned to an account (`expectedAccountId`; `preview` and `activity` take it too) fails with
  `PullRequestOperationError` `routeIdentity` before the cache is looked at. T3 answers so when it
  can't verify the account (`withRoutingCredential`), and we can't yet: `pullRequests.routing` and
  `routingIdentity`, which T3's client asks before it pins a read, aren't served either.
- `pullRequests.invalidate` and `reportState` clear the pull request's entry (`invalidate` with no
  reference clears all of them, with `filesViewedOnly` none). So does a refresh sweep that finds the
  link's snapshot changed, before clients see the new snapshot.
- The project is the one that owns the repository, else one on the same host; any project can read
  github.com (`requireProject`). A host that no GitHub project is on is `provider-unsupported`.
- `capabilities`, `viewerPermissions` and `mergeCapabilities` refuse everything by name, because T3
  reads an absent permission as granted. Only `checksAlwaysReport` is true.
- The first 100 checks are read (T3 pages to 1,000). T3 has no truncation flag for checks, so when
  there are more, the list ends in a check with `placeholder: true`, status `action-required` and the
  name "More checks". A client must not count a placeholder as a check.
- No `gh` or no login is `PullRequestUnavailableError` (`cli-missing`, `cli-unauthenticated`) with
  the setup instruction as `requirement`. Anything else is `PullRequestOperationError`, with
  `reason: "not-found"` when GitHub has no such pull request.
- The environment advertises `pullRequestChecks`, and not `pullRequests`: T3 mobile offers its pull
  request browser with that.

### 6.2 `activity`

`pullRequests.activity` takes the same reference and scope and answers `PullRequestActivity`:
`comments` (the conversation, submitted reviews and every review-thread comment, oldest first, by
`kind`), `reviewThreads`, `commits`, `author`, `reviewers`. Routing, errors, `invalidate` and sharing
are those of `detail`; it is a read and a cache entry of its own, kept 60 seconds, or 10 minutes once
merged. In T3, and so here:

- Remarks GitHub marks as hidden are left out, and a thread with none left goes with them. So are
  reviews that were not submitted, and `COMMENTED` reviews with no text (they only hold line comments).
- A thread's `line` is null when the diff no longer has it. An outdated thread can still have one.
- A dismissed review with no visible text has the dismissal's reason as its body.
- `commentsTruncated` is true when any comment, review, thread or thread comment was left unread;
  `reviewThreadsTruncated` only when threads were. A thread's `commentCount` counts the unread too.

Here (`gh_activity.rs`):

- One GraphQL query, where T3 pages through several up to 1,000 of each. It reads the newest 100
  comments, reviews, threads and commits, so the latest verdicts are among them, and the oldest 100
  comments of each thread (T3 sends 10 and a cursor).
- `nextCommentsCursor` is never sent, since `pullRequests.threadComments` isn't served. A thread
  with more has a `commentCount` above the length of `comments`.
- Reactions and the line counts of commits are not read, and those optional fields are left out.
- A failed read fails the call, deliberately (§7.1). T3 answers with the conversation alone when only
  the threads fail.

## 7. Web UI

- **Sidebar row** (`ThreadStatusIndicators.tsx`, `pullRequestIcons.tsx`): a badge from the thread's
  `pullRequests` badge: icon by state — open (git-pull-request, emerald), draft (draft icon, zinc),
  closed (closed icon, red), merged (git-merge, violet) — and text: the PR number; `+N` (others + 1)
  when several are linked. Tooltip `PR #123 - Open`, or `Stack of N pull requests, open` /
  `…, and N more linked; overall open`. Clicking a single PR opens its URL (or the PR panel); a stack
  or multi-PR badge opens the thread's PR list.
- **Thread header / details** (`PullRequestThreadLinks.tsx`, `ThreadPullRequestsPanel.tsx`,
  `ChatView`): a chip for the *current* PR (§1) with the same icon/colour, number and state;
  clicking opens the PR; a list for several links, with unlink and watch actions. With the
  environment's `threadPullRequestWatch` capability an open PR offers *Watch* (when
  `canStartThreadPullRequestWatch`: not archived, not settled, no settled override, not a subagent)
  or *Stop watching*, a plain `thread.pull-request.watch {…key, watching}` dispatch; a watched one
  shows an eye (aria-label "Watching", tooltip "Watching: the agent wakes when checks finish,
  someone comments, or the branch conflicts").
- Linking: "Link pull request" dialog (`LinkPullRequestDialog.tsx`) and the `#` composer trigger.

### 7.1 Kiln's Pull request tab

A view of the right panel (`model/pull_request_panel`, `ui/pull_request_panel`), there for a thread
with a linked or branch pull request. It shows failing and cancelled checks as items, running and
awaiting ones as counts, then the review comments left to deal with, oldest first: unresolved
threads, and each reviewer's latest verdict when it asks for changes and has text
(`latestPullRequestReviewOutcomes`). Conversation comments have no resolved state on GitHub, so the
tab only links to them. Comment text is shown as written, less the HTML comments that T3's
`readableBody` removes; nothing in it is rendered or loaded.

- It starts on the current link (§1), else the branch's pull request. With several links the
  toolbar's title is a picker, and *Show checks and comments for #N* in the thread menu's *Pull
  requests* submenu opens the tab at one (also at a branch's, which has no other item there). The
  choice is per thread, kept in memory until that link is removed; the header chip ignores it.
- It reads only while on screen: at once when it opens, its pull request changes or the link's
  snapshot changes, then checks every 45 or 60 seconds by T3's rule
  (`pullRequestChecksRefreshIntervalMs`) and the detail every 10 minutes (T3's client: 5) while the
  pull request is open. Checks are read by themselves only from a server with `pullRequestChecks`,
  once the detail is there.
- The checks' answer doesn't say which commit it is about. When a newer one differs from the detail's
  own checks (names, URLs and statuses, in any order), the detail and the comments are read early, at
  most once for each answer about the checks, so a push or a rerun shows within one checks read.
- "On screen" includes the window: nothing is read while GPUI says it can't be seen, and it is read
  at once when it can. macOS says so for a minimised or fully covered window, another Space and a
  sleeping display; Windows only for a minimised one; X11 and Wayland as far as the window manager or
  compositor tells. A window that is covered without the system saying so goes on reading.
- When a later read of the detail fails while the checks' succeeds, the tab says so with the reason
  and the time its title, branches and commit were read; likewise the other way round.
- A link to a check or a comment is named for its site: *GitHub* for `github.com` and for the pull
  request's own host when the detail's `provider` is `github`, else the host (`app.circleci.com`).
- `activity` is read whenever the detail is, and by itself only to retry a failure. It fails apart
  from the rest: what was read is shown, with the reason for what wasn't. That it fails as a whole
  (§6.2) is deliberate: half an answer would hide comments without a word. Its answer has no
  `observedAt`, so the time shown for it is when it arrived.
- Detail and checks are settled by `resolvePullRequestDetailChecks`: the later `observedAt` wins.
- An unknown method arrives as the defect `Unknown request tag: …`, which is how a server too old
  for the tab is told from a failure. T3's error `message`s are not on the wire; the words come from
  `requirement` or `detail`.
- **Fix in this thread** on a failing check or a review comment adds T3's request to the thread's
  composer (`selection-quotes.md`, "Pull requests to fix"). The buttons are disabled while the agent
  waits for an answer, and for comments shown while the pull request itself (so its branch) could
  not be read. They are absent on a finished pull request and in a thread without a composer.
- **Fix all in this thread** does so for all the items at once, in the same cases. It waits for the
  first answer about the comments, as T3's button does. The tab says how many items are over the
  limit of 20, and how many comments have no visible text and so are not findings to T3.
- An item has at most one label, also in its accessible name. **In your message**: the thread's draft
  asks for it, read back from the text and attachments (`composer_context/pull_request_requested.rs`,
  which knows T3's requests for one finding and for all of them), so an edited quote loses it.
  **Sent**: a message sent or queued from this app asks for it. That is kept in memory, and ends for a
  check at a new head commit (unless the check's page was first seen in the new commit's detail and
  not in the old one's, so the request was about the new commit; one without a page always ends),
  for a thread at a new reply, for a review when the reviewer writes
  another, and for all of them when the message is refused or removed from the queue. A new head is
  noticed when the detail is next read, which differing checks bring forward.
  **Agent told**: a watch's wake (§5.1) that reached the thread's agent names it, read back from the
  wake's text by `pull_request_watch/told.rs`. A check must be named on the current head commit (its
  first 7 characters; the notification's `headSha` is null when the wake also has comments), with the
  same outcome and page. A thread is told when any of its comments is. Items past the 10 a wake names
  stay unmarked, as do those of a wake that is still queued.

## 8. Scope of this build (GH1, PRW1)

Done: types, all link/unlink/sync/watch commands and their events, projection of
`thread.pull-request-link-updated`, the refresh sweep with T3's cadences, failure back-off and
rate-limit pause, branch → PR discovery, a shell `gh pr create` linked as `created`,
settle-on-merge/close and keep-PR rules (with per-project overrides read from `settings.json`),
the seven link/watch MCP tools plus PR counts on thread list/read, `pullRequests.invalidate |
reportState | linkedThreads | preview | detail | checks | activity`, sidebar badge and thread header
chip that open the PR, and a
thread-menu *Pull requests* submenu (open, unlink, watch). PRW1 added the watch reactor (§5.1):
the pure rules and wake texts, `thread.pull-request-watch.sync`, the `gh` GraphQL read, the stop-race
guard, watch tasks in pending background work, the `threadPullRequestWatch` capability, and in the
app *Watch #N for changes* / *Stop watching #N* in the thread menu's *Pull requests* submenu plus an
eye on the header chip (its accessible name says "watching").

Differences, by design:

- Reads go through the `gh` CLI (`gh pr view`, `gh pr list --head`, `gh auth status`) instead of
  T3's own HTTP client; the behaviour (state, review decision, checks, mergeability) is the same,
  and every call sits behind a `SourceControl` seam with a fake for tests. No `gh` or no login: the
  link keeps its snapshot, the group is read on the slow cadence, nothing fails.
- GitHub-shaped URLs only (`/pull/<n>` on any host). Other forges' links parse as invalid.
- MCP failures use the orchestrator's `OrchestratorMcpFailure` shape with T3's messages, not T3's
  per-case tagged errors.
- Stacks (`stack`, native layers) are stored and shown if they arrive from another server but are
  not discovered here (`gh` has no stack read).

Checked on macOS with `agent-desktop`: the Pull request tab's roles, names, status text and Tab
order; Click on *Fix*, *Fix all*, *Refresh*, the picker and its items; the labels *In your message*,
*Sent* and *Agent told*; the notice of a failed detail read; a check's link named for another host;
disabled Fix buttons and the status line with their reason; and *Show checks and comments* reached
from a sidebar row's *Thread actions* button. The "Open …" links were not pressed.

Deferred:

- Watches (PRW1): host change feeds (T3 reacts to webhooks and its own PR mutations at once) and
  fingerprint batching of unchanged reads; ours reads on the 2-minute sweep and when a watch starts.
  Approval-gated workflow runs that have no check yet (T3 reads them over REST) and a merge queue
  removal on GHES without the timeline event. Remarks are read in a window of the newest 100 per
  kind, so an edit to an older one is missed. Rebuilding a queued wake that went stale before its
  turn started (`currentPullRequestWatchWake`) and `thread.pull-request-watch.checks-reopen`. Thread
  handoff does not exist here, so T3's "moved" end never happens. GitHub only.
- The `agent-desktop` accessibility check of the watch actions (not run);
  `kiln-app/tests/ui.rs` drives them by accessible name instead.
- `thread.pull-request.sync`'s `snapshotSequence` check and replacing a merged legacy
  `linkedPullRequest` by a newly detected one (discovery never sends `linkedPullRequest`); the
  "user checked it out" exception to dropping historical branch PRs; the boot backfill and the
  no-PR recheck back-off.
- A thread whose PR was only discovered through its branch (never linked) does not settle on merge:
  T3 reads that PR in the settlement sweep, ours only reads links. Linking (agent, `gh pr create`,
  the user) is what makes a thread settle on merge.
- Workflow runs with no check yet: T3 asks the Actions REST API for those awaiting approval or not
  finished and adds a check for each, with `workflowApprovalsRequired`. `detail` and `checks` leave
  that field out.
- `pullRequests.threadComments|diff|…` (the rest of the detail panel), `pull_request_read|list|create|update|
  respond|review|merge`, review guides, `ci_logs`, `ci_rerun`, the legacy
  `thread.metadata.update {linkedPullRequest}`.
- App: a link-by-URL dialog, the PR list a stack or multi-PR badge opens in T3 (here a tooltip
  lists them), and a badge state for a branch-only PR (`pullRequests.preview` exists, the app does
  not call it yet).
