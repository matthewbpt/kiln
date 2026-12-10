# USE1: Settings → Usage page

Status: ready-for-agent

Reference: `docs/reference/usage.md` (F7 built the data side and deferred this page); T3's
`apps/web/src/components/usage/`, `apps/web/src/state/usage.ts`,
`packages/client-runtime/src/state/{usage,usageAccess,usageProgress}.ts`,
`packages/shared/src/{usageMerge,usageFormat}.ts`, `packages/contracts/src/usage.ts`,
`apps/server/src/usage/`.

## Problem Statement

I run coding agents through Kiln on one or more machines and cannot see what they have cost me, how
many tokens they used, which models used them, or how much of each subscription allowance is left
across those machines. The only view is the context chip and the limits strip of the thread I happen
to have open. Kiln's server can already report token history, but nothing in the app asks for it.

## Solution

A **Usage** section in Settings, showing what T3 Code's Usage page shows, across every environment
the app is connected to (Kiln or T3 servers):

- **Limits**: each provider account's allowance windows, with what is left, the pace and the reset.
- **Cost** and **Tokens**: the headline total, a per-provider split, a daily (or hourly) chart,
  totals by kind of token, share bars, and a breakdown by model or by day/hour, with a detail view
  per model.
- A period picker (Past 24h, 7, 30, 90 days), environment and provider filters, and a Refresh that
  re-reads prices and transcripts.

Costs shown against a Kiln server are estimated from the same public price list T3 uses, so they
cover current Claude and Codex models and agree with T3's.

## Current state

**Server (`kiln-server`)** serves `server.getUsageSummary` (contract version 6, day and hour
resolution, Claude and Codex transcripts, `UsageReadError`) and `server.refreshUsageRates`, and
`server.refreshProviders {limitsOnly: true}` with `ServerProvider.usageLimits`. Reading the code
against T3's, these are wrong or missing and would show on this page:

1. Hour buckets are cut on clock hours. T3 anchors `hourStart` at `sinceTime` (`sinceTime + n h`),
   and its clients look buckets up by exactly those instants. Since `sinceTime` is rounded only to
   the minute, a T3 client's Past 24h chart against Kiln is almost always empty.
2. An hourly window of zero length or over 24 h is accepted. T3 refuses it.
3. Source fingerprints use `$HOSTNAME` (usually unset, so `localhost`) and an empty `volumeId`. Two
   machines with the same user name collide, and a merging client then **drops one machine's usage**.
   A Kiln and a T3 server on one machine do not match, so the same transcripts are counted twice.
4. The unread providers are listed with `resolvedHomePath: ""`, which T3's schema rejects (T3's
   client silently drops those entries).
5. Repeated copies of one Claude message keep the first sighting; T3 keeps the field-wise maximum.
6. Prices are a three-prefix built-in table. Every Codex model is `unpriced`, and
   `refreshUsageRates` does nothing.
7. Both usage methods require `orchestration:read`; T3 requires `diagnostics:read`.
8. Every call re-reads and re-parses every transcript in the window.

**Client (`kiln-client`)**: no usage types, no summary fetch, no merging across environments. The app
reads session scopes per environment already.

**App (`kiln-app`)**: context chip, limits strip, limit banner, and an allowance-window model with
pace and reset wording (reusable). No Usage section, no chart, no `limitsOnly` refresh. The bundled
`gpui-component` has chart and plot primitives.

## User Stories

1. As a user, I want a Usage entry in Settings, so that I can find what my agents have used.
2. As a user, I want `⌘U` (`Ctrl+U` on Linux) to open Settings at Usage, and close it again from
   there, so that checking usage is one keystroke, as in T3.
3. As a user, I want a command-palette entry for Usage, so that I can reach it by name.
4. As a user, I want the page to open on Limits the first time, so that the most urgent figure is
   first.
5. As a user, I want to switch between Cost, Tokens and Limits, so that I can ask each question.
6. As a user, I want my metric, period and hidden providers remembered across restarts, so that I
   do not set them again.
7. As a user, I want to choose Past 24h, 7, 30 or 90 days, so that I can look near or far.
8. As a user, I want the shown date range written out, so that I know what the totals cover.
9. As a user, I want a large total cost labelled "API estimate", so that I do not mistake it for my
   subscription bill.
10. As a user, I want a large total token count in the Tokens view, so that I can see volume.
11. As a user, I want the session count under the total, so that I know how much work it was.
12. As a user, I want to be told what share of records had no price, so that I know the estimate is
    incomplete.
13. As a user, I want each provider's cost or tokens, share and sessions, largest first, so that I
    can compare agents.
14. As a user, I want a chart of cost or tokens per day with one series per provider, so that I can
    see trends.
15. As a user, I want the Past 24h chart to be hourly, so that I can see today's shape.
16. As a user, I want to hover a day or hour and read each provider's value and the total, so that I
    can read exact figures.
17. As a user, I want processed, cached input, uncached input and output tokens and cache savings,
    so that I understand what the tokens were.
18. As a user, I want a bar of cost by type (or tokens by type), so that I can see where it goes.
19. As a user connected to a server that reports fast or ultrafast spend, I want a cost-by-speed bar
    and the premium, so that I can see what speed cost me.
20. As a user, I want a table of models ranked by cost or tokens with share, so that I know which
    models dominate.
21. As a user, I want a model without a price to read "Unpriced" rather than $0.00, so that I am not
    misled.
22. As a user, I want a table by day or hour with a column per provider, so that I can read exact
    history.
23. As a user, I want to open a model and see its cost, tokens, cost per million, cache hit rate,
    its own chart and share bars, so that I can examine it.
24. As a user with several machines, I want totals merged across all connected environments, so that
    I see everything at once.
25. As a user, I want to select which environments count, so that I can look at one machine.
26. As a user, I want to hide providers, so that I can focus on one agent.
27. As a user, I want each environment's state (Connecting…, Scanning…, Refreshing…, Updating X…,
    Ready, Unavailable, Update required), so that I know whether totals are complete.
28. As a user, I want to be told that totals are partial while environments are still scanning, so
    that I do not read them as final.
29. As a user with two servers reading the same transcript folder, I want it counted once and to be
    told so, so that totals are not doubled.
30. As a user with a server whose usage format is too old or too new, I want it left out and named,
    so that I know to update.
31. As a user, I want one environment's failure to leave the others on screen, so that a broken
    machine does not blank the page.
32. As a user with a connection lacking diagnostics access, I want to be told that, so that I know
    why there is nothing.
33. As a user, I want placeholders on the first load, so that I can tell it is working.
34. As a user, I want the previous figures to stay, dimmed, while a new period loads, so that the
    page does not flash empty.
35. As a user with no activity in the period, I want "No activity in this window.", so that I know
    it is not an error.
36. As a user, I want messages about transcript folders that could only be partly read, and about
    skipped malformed records, so that I know totals may be low.
37. As a user, I want a Refresh button that re-fetches prices and rescans, so that I get current
    figures on demand.
38. As a user, I want to see each account's allowance windows with percent left, a pace mark and
    when it resets, so that I can plan work.
39. As a user signed into the same account on two machines, I want it listed once naming both, so
    that the list is not doubled.
40. As a user, I want limits re-read when I open them and when I press Refresh, so that they are
    current.
41. As a user whose provider's limits cannot be read, I want the reason, so that I am not left with
    an empty space.
42. As a user connected to a real T3 server that has not been allowed to read a provider's usage, I
    want to be told which one, so that I can allow it in T3.
43. As a keyboard user, I want every filter, tab, row and button reachable and operable, so that I
    do not need a mouse.
44. As a screen-reader user, I want the chart's and bars' figures available as text, so that the
    information is not pointer-only.
45. As a T3 Code mobile or web user connected to a Kiln server, I want its Usage page to work
    (including Past 24h and prices), so that Kiln is a full environment.
46. As a user running T3 and Kiln servers on one machine, I want my usage counted once, so that the
    two can coexist.

## Implementation Decisions

### Placement

- A new section **Usage** (slug `usage`) in the *Agents* group, directly after Providers. T3 has no
  settings route for this: its page is a standalone `/usage` dialog. The user asked for it under
  Settings, so it lives there, with T3's contents and wording.
- `⌘U` / `Ctrl+U` opens Settings at Usage and closes it when already there; not while a terminal has
  focus. T3's `usage.period.*` shortcuts (`⌘⇧1`–`4`) work while the section shows. Both appear in
  Settings → Keyboard Shortcuts.

### Wire contract

| Method | Use | Scope |
| --- | --- | --- |
| `server.getUsageSummary` | history, once per environment | `diagnostics:read` |
| `server.refreshUsageRates` (`{}`) | Refresh, before re-reading | `diagnostics:read` |
| `server.refreshProviders` `{limitsOnly: true, fresh}` | Limits | `orchestration:read` |
| `subscribeServerConfig` | `providers[].usageLimits`, `displayName`, `driver`, auth identity; `settings.usageModelFilter` | as today |

- Input: `sinceDay`, `untilDay`, `timeZone` (IANA), `resolution` (`day`, or `hour` for Past 24h),
  `sinceTime`/`untilTime` (hourly only; `untilTime` floored to the minute, `sinceTime` 24 h before),
  `modelFilter` (the environment's `settings.usageModelFilter`, when it has one), `provisional`,
  `awaitRefresh`, `maxStaleMs`. `ifRevision` is never sent.
- Output read: `contractVersion`, `readAt`; per bucket `day`, `hourStart`, `provider`, `model`,
  `sourcePath`, `totals.*`, `costUsd`, `cacheSavingsUsd`, `categoryCostUsd`, `fastCostUsd`,
  `ultrafastCostUsd`, `speedPremiumUsd`, `costSource`, `records`, `unpricedRecords`,
  `unpricedTokens`, `sessions`; per source `fingerprint.{hostId, provider, resolvedHomePath,
  volumeId, physicalSourceId}`, `status`, `malformedRecords`, `distinctSessions`, `message`,
  `refreshing`; `accessRequests`.
- Decoding is tolerant as T3's: unknown providers, statuses or cost sources drop that array element,
  not the summary; optional fields may be absent. All eight provider kinds are known to the client.
- Wire types go in `kiln-protocol`.

### Client (`kiln-client`, UI-agnostic)

- One usage module owns window construction, per-environment reads and the merge. Its interface:
  given a window and the selected environments, publish each environment's state (pending, answered,
  failed, no access) and merge a set of summaries into totals. Merge and formatting are ports of
  `usageMerge` and `usageFormat`.
- Merge rules as T3: contract versions 4–6 are merged, others reported as behind or ahead; a
  transcript folder is identified by `(hostId, provider, resolvedHomePath, volumeId)` joined also by
  `physicalSourceId`, and one reading owns it (`ok`, then `partial`, then `failed`; newest `readAt`);
  buckets only a newer partial scan has are added; sessions come from `distinctSessions`, never from
  summing buckets; reasoning tokens are part of output.
- Read sequence: first read of a window asks `provisional: true`; if any source is `refreshing`,
  show it and follow with `awaitRefresh: true`. Automatic reads pass `maxStaleMs: 60000`; Refresh
  passes none. A scan can take many seconds, so no short client timeout.
- Results are cached in memory per (environment, window) and reused for 2 minutes; not persisted.
- Refresh: per selected environment, `refreshUsageRates` and then a fresh read. A failed price
  refresh still reads.
- Limits refresh: automatic on showing Limits, at most once per 5 minutes per environment
  (`fresh: false`); the button always reads (`fresh: true`).
- Environments are the app's own connections. Linked environments (peer links) are not included.

### Page (`kiln-app`)

- A pure page model holds metric, period, filters and breakdown choice, and derives everything the
  view draws from the per-environment states; the view only renders it.
- Header row: environment filter, provider filter, date range, period picker (hidden for Limits),
  metric picker, Refresh. Controls wrap or collapse to menus in a narrow dialog.
- Cost/Tokens body, top to bottom: source messages; total and per-provider list beside the chart
  (stacked when narrow); Totals (Processed tokens, Cached input, Uncached input, Output, Cache
  savings); share bars (hidden with no tokens); Breakdown with Model / Day (or Hour).
- Chart: one overlaid line-and-faint-area series per provider, each from zero (not stacked), with
  T3's provider colours; missing days or hours are zero. Built on `gpui-component`'s chart or plot
  primitives.
- The model detail is a dialog over Settings; Escape closes it first. An unpriced model's trend
  shows tokens.
- Limits body: one row group per account (driver and signed-in identity; instances without an
  identity stay separate), taking the freshest `checkedAt` and naming the environments. Reuse the
  existing window rows, pace and reset wording. Bars show room left. No provider reporting limits:
  "No provider on the selected environments reports subscription limits."
- States, with T3's wording: no environments ("Connect an environment to see usage." / "…limits."),
  none selected ("Select an environment to see usage." / "…limits."), skeleton on first load,
  "This environment could not report usage.", "This connection does not have access to diagnostics
  and usage.", "{env} runs an older server version and is excluded from totals.", "This client is
  older than the server on {env}; its usage is excluded from totals.", "Counted once across
  environments sharing a transcript directory: …", "Totals are partial while selected environments
  scan.", "No activity in this window."
- `accessRequests` non-empty: a line naming the environment and provider and saying to allow usage
  access in T3 Code; the rest of the page renders.
- Per CLAUDE.md, every control has a descriptive accessible name and a semantic Click action sharing
  the pointer/keyboard path. Provider-filter and environment-filter items expose their checked
  state; segmented pickers expose the selected option. The chart carries an accessible summary and
  the Day/Hour table is its text equivalent; each limit bar's name states window, percent left and
  reset; colour is never the only carrier of meaning.

### Server (`kiln-server`), fixing the list under *Current state*

- `hourStart` anchored at `sinceTime`. Refuse durations ≤ 0 or > 24 h with `invalidWindow`, detail
  "Hourly usage window must be greater than zero and at most 24 hours".
- Fingerprint as T3's: `hostId` is the OS hostname, written once to `usage-host-id` in the Kiln home
  and read thereafter; `resolvedHomePath` is the real path of the folder; `volumeId` is `dev:ino`,
  empty if the folder cannot be statted.
- Every listed source has a non-blank `resolvedHomePath` (the folder the provider would use).
- Duplicate Claude records merge by field-wise maximum.
- Prices: fetch LiteLLM's `model_prices_and_context_window.json` (raw URL, GitHub contents API as
  fallback), cached on disk in the Kiln home, 24 h lifetime; `refreshUsageRates` forces a fetch, at
  most once a minute. `pricing.status` is `fresh`, `cached` (stale copy after a failure) or
  `unavailable` (never fetched; records are `unpriced`). Price the base rates, the 1-hour cache
  write rate and the long-context tiers, as T3 does. This replaces the built-in table. The price
  source is injectable so that tests use no network.
- Keep each transcript's parsed records in memory keyed by path, size and mtime.
- Require `diagnostics:read` on both usage methods.

## Testing Decisions

Good tests assert what crosses a seam (wire frames, merged figures, commands issued, what the page
says), never private structure.

1. **Server over its WebSocket** (existing harness; the main server seam): temporary transcript
   folders and an injected rate table. Cover hour anchoring, window errors, fingerprint shape,
   unique records, pricing statuses, the required scope, and schema validity of the whole summary.
   Prior art: `kiln-server/tests/usage.rs`, `usage_oracle.rs`.
2. **`kiln-client` merge and format**: cases ported from T3's `usageMerge.test.ts`,
   `usageFormat.test.ts` and `usage.test.ts`, plus decoding the captured oracle summary.
3. **`kiln-client` read sequence against an in-process server or scripted session**: provisional
   then settled, Refresh ordering, one environment failing.
4. **App page** through the existing fake-backend UI tests (the highest app seam): section reachable
   by nav, keys and shortcut; picking period and metric issues the right reads and shows the right
   figures; each empty and error state. Pure model unit tests for derivations, as `settings_nav`.
5. **Oracle comparison** (manual, opt-in): an isolated T3 server and a Kiln server over the same
   synthetic transcripts under a temporary `HOME`; hourly and daily buckets, totals and
   fingerprints should agree. Extend the oracle fixture with an hourly answer. Never use
   `~/.t3/userdata`.
6. **Manual**: screenshots of each view (`screenshot --demo` with usage demo data) and the
   headless `agent-desktop` accessibility check on an isolated Kiln.

## Out of Scope

- Model price overrides and the "Model prices" / "Set price" editor (`usagePriceOverrides`).
- Pooled limits across accounts, reset credits (`provider.consumeResetCredit`), usage-limit sources
  and hubs, ChatGPT usage links.
- Granting usage access from Kiln.
- Transcripts of Grok, Cursor, OpenCode, Antigravity, Pi and Muse on a Kiln server; custom provider
  instance homes; fast/ultrafast pricing on a Kiln server (the page still shows what a T3 server
  reports).
- Server-side `modelFilter`, model aliases, `provisional`, `ifRevision` and a persisted scan cache.
  Kiln's server answers every read settled, which clients accept.
- A sidebar Usage button, environment pinning, and persisting summaries across restarts.

## Further Notes

### Open questions

1. **Settings section or T3's separate dialog?** Recommended: a Settings section, as asked.
2. **May Kiln's server download LiteLLM's price list from GitHub?** It is a plain GET carrying no
   user data, and T3 does it. Recommended: yes. Without it, Codex has no cost at all.
3. **Is Limits part of this page?** Recommended: yes; it is T3's default view and the data exists.
4. **Include the model detail dialog?** Recommended: yes; it reuses the chart and share bars. It is
   the first thing to cut if the ticket runs large.
5. **Should the server fixes be their own ticket?** Recommended: no, but commit them first; items 1
   and 3 under *Current state* make this page show wrong figures.
6. **Add a sidebar button too?** Recommended: not now; the shortcut and palette cover it.

### Corrections for `docs/reference/usage.md` (not applied)

- §5 calls the deferred page "Settings → Usage" without saying T3 has no such settings route; T3's
  is the `/usage` dialog.
- §4 lists "`server.getUsageSummary` merging across environments" as deferred server work. Merging is
  done by the client (`usageMerge`).
- §4 omits that both methods need `diagnostics:read`, that `hourStart` is anchored at `sinceTime`,
  the 24-hour limit and its error, and that T3 merges duplicate records by maximum. It describes
  Kiln's behaviour without marking where it differs.

T3's side was read from the reference clone at `afdba59e`. The Kiln faults listed above come from
reading the code; none was reproduced against a running server.
