# Usage and limits (F7)

How T3 reports what the agents cost and how much allowance is left, and what we serve and show.
Reference: `packages/contracts/src/{providerUsageLimits,usage,providerRuntime}.ts`,
`apps/web/src/components/{usage,chat}/…`, `apps/server/src/usage/`, `provider/{claude,codex,antigravity}UsageLimits.ts`.
Wire frames from a real server: `fixtures/ws/oracle/usage.json` (captured by
`crates/kiln-server/tests/usage_oracle.rs`, scrubbed of host, paths and counts).

## 1. Three kinds of data

| Data | Wire | Source |
| --- | --- | --- |
| **Context window** of a thread | `OrchestrationV2ProviderTurn.tokenUsage` (`{usedTokens, maxTokens, inputTokens, cachedInputTokens, outputTokens, reasoningOutputTokens, promptCacheTtlMs?, autoCompactThreshold?, updatedAt}`), falling back to `ProviderThread.contextUsage` | the adapters, per request |
| **Allowance windows** of a provider account | `ServerProvider.usageLimits` = `{checkedAt, windows[], zeroSpendCap?, unavailable?: {reason: unsupported \| probeFailed, message?}, needsUsageAccess?}`; window = `{id, kind: session\|weekly\|monthly\|other, label, usedPercent 0..100, resetsAt?, windowDurationMins?, modelIds?}` | probes plus streamed updates |
| **Token and cost history** | `server.getUsageSummary` (`UsageSummary`, contract version 6) and `server.refreshUsageRates` (`UsagePricing`) | the agents' transcripts on disk |

## 2. Context window (`tokenUsage`)

- Claude (`claude/usage.rs`): `usedTokens = input + cache creation + cache read + output` of the
  **last request** (the last `message` entry of `usage.iterations` when present, as an advisor call
  doubles the totals). Sources: `message_start.message.usage`, merged with each `message_delta.usage`
  (cumulative; null fields keep the start values); an assistant snapshot when nothing streamed;
  subagent messages (`parent_tool_use_id`) never count. A usage with no input is a placeholder and
  is skipped. `promptCacheTtlMs` is 1 h when any 1 h cache write happened, else 5 min.
- `maxTokens`: Claude reports the window only in the `result` frame (`modelUsage.<model>.contextWindow`);
  until a result names it the value is `null`, then the session keeps it for later turns and the turn
  re-reports with it. T3 also reads its model catalog; we have none, so a first turn shows tokens
  without a percentage until it ends.
- Codex: `thread/tokenUsage/updated.tokenUsage.last.*` and `modelContextWindow`.
- Antigravity and Vibe: ACP `session/update` with `sessionUpdate: usage_update` reports
  `used` and, when available, `size`. The adapter publishes the context measurement on the
  current turn and keeps the separate prompt response usage for the terminal event. Vibe's
  per-prompt counters can cover several model calls, so the composer uses the context update.
- Domain: `ProviderInput::TokenUsage` stamps `updatedAt` (server clock) on the running turn
  (`provider-turn.updated`); the turn keeps it when it completes.
- Client (`kiln-app/src/client/usage.rs`, port of `deriveLatestContextWindowSnapshot`): newest
  `updatedAt` among the active provider thread's turns (ties to the later), else the provider
  thread's `contextUsage`. Compaction items: Claude's `status: compacting` / `compact_boundary` become a `compaction` turn item and the fill drops to `compact_metadata.post_tokens` (DOG1). **Deferred**: the fork transfer fallback.

## 3. Allowance windows (`usageLimits`)

- **Probe** (startup, `server.refreshProviders`; `limitsOnly: true` reads limits alone, of
  `instanceId` only when given — T3 then answers `{providers: []}` and the new windows arrive as
  `providerStatuses`):
  - Claude: after `initialize` the probe sends control request `get_usage` (10 s). `five_hour` →
    `Session` (300 min), `seven_day` → `Weekly` (10080), `model_scoped[]` →
    `seven_day_<token>` / `Weekly · <name>`, spend budget (or extra usage credits) →
    `monthly_spend` / `Monthly spend`. Percentages are already 0–100, resets are ISO strings.
    `rate_limits_available: false` → `unavailable: unsupported`. A failed or slow call keeps the last
    good reading.
  - Codex: `account/rateLimits/read` (`rateLimitsByLimitId.codex` else `rateLimits`):
    `primary`/`secondary` → 5-hour/weekly windows (monthly for Free/Go); `individualLimit` →
    `Monthly credit limit`.
  - Antigravity: `agy usage --json` maps group buckets to 5-hour, weekly or named windows.
    Remaining fractions become used percentages. Epoch resets are omitted. When the ACP
    profile stores an OAuth token, the probe copies it into an ephemeral CLI home and forces
    file storage to read the instance's own account. A transient failure keeps the last reading.
  - Mistral Vibe: the sibling `vibe-app-server` starts an ephemeral session and calls
    `account/read` for that instance. A reported Vibe plan budget becomes a monthly window
    with the reported reset. Accounts without a readable budget show an unavailable message.
- **Periodic re-probe** (`providers::spawn_health_refresher`, T3's `ManagedServerProvider` loop):
  every `providerHealthRefreshInterval` ms (default 300000; 0 or less turns it off, rechecking the
  setting each minute) the providers are probed again in full, as at startup. Only while a
  client watches: T3 asks its background policy for a client lease; we count
  `subscribeServerConfig` streams. A settings change restarts the wait. **Deferred**: T3's
  sooner recheck after a failed probe and its host power/lock checks.
- **Stream**: Claude `rate_limit_event.rate_limit_info` (`rateLimitType` `five_hour`/`seven_day`,
  `utilization` is 0–1, `resetsAt` epoch seconds); Codex `account/rateLimits/updated`. Updates merge by
  window `id` (`applyUsageLimitsUpdate`): empty updates and updates to an `unsupported` account are
  ignored, a repeat changes nothing (no revision, no new `checkedAt`), a missing reset/duration keeps
  the earlier one, and a stream that beats the first probe is flagged `unavailable: probeFailed`.
  Windows sort by kind (session, weekly, monthly, other), then id.
- `subscribeServerConfig {usageLimitsCommand: true}` (and `refreshProviders`) add the slash command
  `/usage-limits` ("Show this provider's usage limits") to providers of a driver that has limits.
  `providerStatuses` events carry the whole provider list; our client now applies them (it used to
  ignore everything but the snapshot).
- **Deferred**: reset credits (`resetCredits`, `provider.consumeResetCredit`), usage-limit *sources*
  (cliproxy / HTTP hubs, `usageLimitSources`), pooled limits, `needsUsageAccess` grants,
  `UsageLimitsReport`, Cursor/OpenCode/Grok readers.

## 4. Usage summary (`server.getUsageSummary`)

Both methods need `diagnostics:read`. A session's exact `permissions` decide when it lists them,
else its legacy `scopes` (`sessionGrantsScope`).

Input `{sinceDay, untilDay, timeZone (IANA), resolution?: day\|hour, sinceTime?, untilTime?,
awaitRefresh?, provisional?, maxStaleMs?, modelFilter?}`. An hourly window is more than zero and
at most 24 hours; its `hourStart`s are whole hours counted from `sinceTime`, not from the clock.
Output (contract version 6, mergeable since 4): buckets per `(day, provider, model)` (`hourStart`
too at hour resolution) with token totals, `costUsd`, `cacheSavingsUsd`, `categoryCostUsd`,
`costSource` (`modelPriced`/`unpriced`), record, unpriced and session counts; `sources[]` per
transcript root (`ok`/`missing`/`partial`/`failed`, scanned files, malformed records, distinct
sessions, and a `fingerprint {hostId, provider, resolvedHomePath, volumeId, physicalSourceId?}`);
`pricing`; `accessRequests[]` for providers whose files T3 has not been allowed to read. Errors are
`UsageReadError {reason: invalidWindow\|scanFailed, detail}` (wording as the oracle's, tested).

**Merging across environments is the client's job** (T3's `usageMerge.ts`), not an RPC: sources
with one fingerprint are one folder and counted once.

Ours (`kiln-server/src/usage/`):

- Reads Claude (`$CLAUDE_CONFIG_DIR` or `~/.claude`, `projects/**/*.jsonl`) and Codex
  (`$CODEX_HOME` or `~/.codex`, `sessions/**/*.jsonl`, `token_count.last_token_usage`; input
  includes the cached part, reasoning is part of output). Copies of one Claude message
  (`message.id` + `requestId`) merge by the largest count of each token kind, as T3. Grok, Pi,
  and OpenCode are listed as `missing`.
- Antigravity reads SQLite conversation metadata from the configured `ANTIGRAVITY_DATA_DIR`
  roots or the `.gemini` and `.config` defaults, including configured `GEMINI_HOME` ACP data
  and eligible managed profiles. Generation and step metadata supply request IDs, timestamps,
  models, token categories and retries. Duplicate request IDs merge across those sources.
  Effort and routing variants use the corresponding base price when available.
- Vibe 3.2's `VIBE_HOME/logs/session/unified` journals give per-request token categories and
  timestamps. Observed model configuration identifies the model for each recorded completion.
  Gaps in retained journal history and entries without a reliable model or token count
  produce a partial source. Shared canonical homes are counted once. Vibe sources and buckets
  use the `vibe` usage kind in contract version 6. T3's forward-compatible arrays keep
  known buckets and sources when a client does not know that kind.
- A parsed file is kept in memory until its size or mtime changes; files older than 36 h before
  the window are skipped. A source with unreadable records or paths is `partial` and says so; a
  last line still being written is not counted as one.
- Prices are LiteLLM's public list (context tiers and the 1 h cache-write rate included), fetched
  with a plain GET at most daily and kept in `<home>/usage-model-rates.json`;
  `refreshUsageRates` fetches again (at most once a minute). A model it does not list is
  `unpriced`.
- Differences from T3: no fast/ultrafast rates; no provider-reported `costUSD`; Codex's repeated
  and forked token snapshots are not de-duplicated, so re-emitted ones can overcount; Claude
  advisor iterations are not counted apart; an unlisted model does not trigger a refetch, and a
  stale list is refreshed during the read. `modelFilter` matches original model IDs before pricing aliases.
  `awaitRefresh`, `provisional` and `maxStaleMs` are accepted but every read scans, and there is no persisted scan
  cache or `accessRequests`.
- `tests/usage_oracle.rs::kiln_and_t3_agree_over_the_same_transcripts` (ignored; needs the T3 CLI
  and the network) compares daily and hourly buckets, costs and fingerprints with a real server.

Client (`kiln-client/src/usage/`): the window of a period (whole days in the viewer's zone, or the
24 hours up to the last whole minute), the read sequence (check access; `provisional` when nothing
is held, `maxStaleMs` 60 s; ask again with `awaitRefresh` while a source is `refreshing`; Refresh
re-fetches prices first), answers reused for 2 minutes, the merge and T3's number and date wording.

## 5. The app

- **Context chip** in the composer footer (`12k · 59%`, amber from 80 %, red from 90 %); hovering shows
  T3's thread-details rows: the *Context* bar (compaction tick when the provider reports a threshold),
  then the selected provider instance's windows as `label ── bar ── N% left`. The bars show **room left**; the tick is
  where an even pace would stand (`paceRemainingPercent`); the tooltip names the pace
  (*Ahead of / On / Under pace*) and the reset (*Resets in 2h 22m · 4:05 PM*, weekday when not today).
  Red ≤ 10 % left, amber ≤ 20 %. Model-scoped windows only show for their own model. If context
  size is unknown, the chip and panel show the reported token count, or **Limits** when only
  allowance is available.
- **`/usage-limits`** (typed and sent, or picked from the `/` menu) opens a strip above the composer
  instead of sending a prompt, as T3 intercepts it; the chip also toggles it; the × closes it.
  Opening it on a reading older than a minute (or undated) sends `server.refreshProviders
  {limitsOnly, instanceId, fresh: true}` to the thread's environment (`Command::RefreshUsageLimits`).
  T3's strip does not, relying on the periodic re-probe below.
- **Usage limit reached** banner state (`ThreadActivity.usage_limit_reset_at` from the shell's
  `usageLimitResetAt`; wording from `limit_reached_detail`) is modelled and tested, and drawn above
  the composer when the last run stopped on a limit. With an armed auto-resume
  (`ThreadActivity.resumes_at`, T3's `limitRecoveryScheduleState`) it says `Resumes {time}`
  instead (`resume_detail`, T3's `formatUpcomingTimestamp`). The banner's per-thread "Resume at
  reset" / "Snooze until reset" buttons are deferred; the two settings live in Settings → Threads
  → Usage limits.
- **Settings → Usage** (`model/usage_page.rs` decides everything, `ui/usage_page.rs` draws it). T3
  has no such settings route: its page is the `/usage` dialog. ⌘U / Ctrl+U opens and closes it
  (not from a terminal); ⌘⇧1–4 pick a period. Cost / Tokens / Limits (Limits first), environment
  and provider filters, a line per provider (each from zero, T3's colours), totals, shares by type
  (and speed), a table by model or day/hour, and a model's detail in a dialog. Metric, period and
  hidden providers are saved. Limits are grouped by signed-in account across environments and are
  re-read on showing at most every 5 minutes per environment (`limitsOnly`, `fresh: false`);
  Refresh always reads. Environments are the app's own connections, not peer links. Where an
  environment's `accessRequests` asks for usage access, a line says to allow it in T3 Code.
- **Deferred**: a price-override editor, pooled limits and reset credits, granting usage access,
  a sidebar Usage button, environment pinning, saved summaries, provider rows in the thread
  details card, the ChatGPT usage links.

Screenshots: `img/usage-strip.png` (`screenshot --demo --select-thread t-sidebar --usage strip`);
`img/usage-page-{cost,tokens-hour,limits,model}.png` (`screenshot --demo --settings
--settings-section usage --usage cost|tokens|limits [--usage 24h|day|model:NAME]`).
