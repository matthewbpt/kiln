# Usage and limits (F7)

How T3 reports what the agents cost and how much allowance is left, and what we serve and show.
Reference: `packages/contracts/src/{providerUsageLimits,usage,providerRuntime}.ts`,
`apps/web/src/components/{usage,chat}/…`, `apps/server/src/usage/`, `provider/{claude,codex}UsageLimits.ts`.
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
- ACP / Antigravity: nothing reported (T3's ACP adapter only has it in tests).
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

Input `{sinceDay, untilDay, timeZone (IANA), resolution?: day\|hour, sinceTime?, untilTime?, …}`.
Output buckets per `(day, provider, model)` (`hourStart` too at hour resolution) with token totals,
`costUsd`, `cacheSavingsUsd`, `categoryCostUsd`, `costSource` (`modelPriced`/`unpriced`), record and
session counts; `sources[]` per transcript root (`ok`/`missing`, scanned files, distinct sessions);
`pricing`. Errors are `UsageReadError {reason: invalidWindow\|scanFailed, detail}`: *sinceDay 'X' is
after untilDay 'Y'*, *Hourly usage requires valid sinceTime and untilTime instants* (identical to the
oracle's frames, tested).

Ours (`kiln-server/src/usage.rs`): reads `~/.claude/projects/**/*.jsonl` (first sighting of each
`message.id`+`requestId`) and `~/.codex/sessions/**/*.jsonl` (`token_count.last_token_usage`; Codex
input includes the cached part, reasoning is part of output); files older than a day before the window
are skipped by mtime. Grok / Pi / OpenCode / Antigravity are listed as `missing`. Prices come from a
small **built-in table** (`claude-opus-5`, `-sonnet-5`, `-haiku-5` prefixes); any other model is
`unpriced`, and `refreshUsageRates` answers `{status: "cached", source: "built-in price table"}`.
**Deferred**: LiteLLM price fetch and overrides, scan cache, `accessRequests`, `modelFilter`,
`awaitRefresh`/`provisional`, the other providers' transcripts, `server.getUsageSummary` merging
across environments.

## 5. The app

- **Context chip** in the composer footer (`12k · 59%`, amber from 80 %, red from 90 %); hovering shows
  T3's thread-details rows: the *Context* bar (compaction tick when the provider reports a threshold),
  then the provider's windows as `label ── bar ── N% left`. The bars show **room left**; the tick is
  where an even pace would stand (`paceRemainingPercent`); the tooltip names the pace
  (*Ahead of / On / Under pace*) and the reset (*Resets in 2h 22m · 4:05 PM*, weekday when not today).
  Red ≤ 10 % left, amber ≤ 20 %. Model-scoped weekly windows only show for their own model.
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
- **Deferred**: the Settings → Usage page (charts over `getUsageSummary`), provider rows in the
  thread details card, the ChatGPT usage links.

Screenshots: `img/usage-strip.png` (`screenshot --demo --select-thread t-sidebar --usage strip`).
