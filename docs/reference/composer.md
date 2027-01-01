# Composer: `@` mentions, `/` commands, queue and steer (F2)

How T3's composer does these, and what Kiln does the same. Sources: T3 `apps/web/src/composer-logic.ts`,
`packages/shared/src/composerTrigger.ts`, `composerInlineTokens.ts`, `components/chat/useComposerMenuItems.ts`,
`composerSlashCommandSearch.ts`, `QueuedRunsControl.tsx`, `useQueuedRunEdit.ts`,
`packages/client-runtime/src/state/composerDispatch.ts`, `threadWorkflows.ts`, `operations/commands.ts`.

Code: pure rules in `kiln-app/src/model/composer_menu.rs` and `queue.rs`; state in `composer_state.rs`; views in
`ui/composer_menu.rs`, `ui/queue.rs`; wire mapping in `client/map.rs`; provider commands in
`kiln-providers/src/skills.rs` and `kiln-server/src/providers.rs`.

## 1. The trigger word

The word that ends at the caret decides what the popup offers (`detectComposerTrigger`):

| word starts with | offers | notes |
| --- | --- | --- |
| `@` | files and folders of the thread's workspace | `projects.searchEntries` |
| `/` | built-ins, provider commands, skills | not when another `/` or `\` is in the word (`/etc/hosts`) |
| `$` | skills | `$5`, `€9.99`, `$10k` are money and do not open it |

Provider commands work only when the word starts the message; skills and `/model` anywhere. Vectors from T3's tests are
in `model/composer_menu/tests.rs`.

## 2. `@` file mentions

- Search: `projects.searchEntries {cwd, query, limit: 80}` (T3's `COMPOSER_PATH_SEARCH_LIMIT`), `cwd` = the thread's
  worktree, else its project folder (a new-thread draft: the project folder). The query is trimmed and cut to 256
  characters. Result `{entries: [{path, kind: file|directory}], truncated}` (checked against a real T3 server:
  `real_t3 composer_commands…`). Our client waits 90 ms after a keystroke before searching, keeps the last answer on
  screen while the next is awaited and ignores answers for an older query.
- A pick writes **`[name](path) `** into the message text (`serializeComposerFileLink`: label escaped, destination
  percent-encoded like `encodeURI` plus `( ) # ? \ &`, `./` in front of colon names such as `reports:final.md`).
  That text is all the agent receives; there is no separate mention field on the wire.
- The composer draws such a link as an atomic **chip** (the file's icon and name; one backspace removes it). gpui's
  `TextareaState` keeps the link text and a token over it; `content_with_mentions` re-derives the chips whenever
  we set the text (switching threads, edit-from-here, editing a queued message). Sent messages show the names marked.
- **Add to chat.** A Files-tree row's context menu (files and folders) has **Add to chat**: it appends the row's
  workspace-relative path (the tree lists the thread's worktree, so the path resolves there, remote or not) to the
  open composer as the same `[name](path)` link (`append_mention`: a space before unless the draft is empty or ends in
  whitespace, one after), re-derives the chips, shows the chat tab and focuses the composer. With no thread or draft
  open, or a question waiting, it says so in the info bar.
- Deferred: chips for a link typed by hand (we only chip what we set), thread / machine / model / `#PR` mentions.

## 3. `/` commands and skills

- **Where the list comes from.** `ServerProvider.slashCommands` (`{name, description?, input?: {hint}}`) and
  `.skills` (`{name, description?, path, scope?, enabled, displayName?, shortDescription?, userInvocationOnly?, userInvocable?}`) in the server config.
  Our server fills them from the provider: Claude's `initialize` reply (`commands: [{name, description,
  argumentHint}]`, built-ins and skills together; the same handshake that lists models) plus `SKILL.md` folders in
  `~/.claude/skills` and `<cwd>/.claude/skills`; Codex: the app-server's `skills/list` (providers.md §3), which includes
  enabled plugins' skills (`plugin:skill`). One that fails or does not answer in 20 s leaves the list empty, not the models.
  Antigravity: read from disk (providers.md §4, *Skills*); a plugin's skill keeps its own `name` and has
  `displayName: "plugin:skill"`. Its `.skills` holds only what every folder has (the user's and the profile's).
- **A folder's own skills.** `.skills` is what the server's own folder offers. `server.refreshProviders {instanceId, cwd}`
  reads another folder's, which then stand in `workspaceSnapshots` (`{cwd, checkedAt, slashCommands, skills}`, 16 folders
  per instance, read again after 5 minutes or with `fresh`), and `resolveProviderSkillsForCwd` prefers them there. Our
  server does this for Codex and Antigravity; for the others the call refreshes every provider. Our composer asks when a
  `/` or `$` popup opens on a thread of either.
  `ServerProvider` frames validate against T3's generated schema (`providers_config.rs`).
- **The popup.** T3's order: built-ins, provider commands, skills (as `/skill:name`), ranked by `scoreQueryMatch`
  (exact < prefix < word-boundary < substring < fuzzy; names, then `displayName`, before descriptions). A skill with a
  `displayName` shows it (`/skill:plugin:skill`) and is still written by its `name`. A provider command with a visible
  skill's name shows once, as the skill; T3's own `/model` replaces the provider's. (T3's `/clear` also replaces the provider's; ours does not exist yet, so the provider's `/clear` stays.)
- **Picking.** A command writes `/name `. A skill writes `$name ` (T3 inserts that and rewrites it for the provider);
  for Claude at the start of the message we write `/name ` directly, which Claude expands. `/model` removes its text and
  opens the same model picker as the composer button.
- Deferred: `/side`, `/btw`, T3's `/clear` (side chats, fresh session), `$name` rewriting on the server for Codex,
  per-folder slash commands and models from `workspaceSnapshots`, and the `/compact` / `/usage` special cases.

## 4. Sending while the agent works

`resolveComposerDispatchMode`: idle → `auto`. Running → the *Follow-up behavior* setting (`followUpBehavior`, default
**steer**) decides what Enter does and ⌘/Ctrl-Enter (`composer.sendAlternate`) does the other; a provider that cannot take
steering (`supportsActiveSteering || (supportsInterrupt && supportsSteeringByInterruptRestart)`) only queues.

| mode | `message.dispatch` |
| --- | --- |
| idle | `deliveryIntent: "auto"`, `dispatchMode: {type: "start_immediately"}` |
| steer | `deliveryIntent: "steer"`, `start_immediately` |
| queue | no `deliveryIntent`, `dispatchMode: {type: "queue_after_active"}` |

Frames are checked against T3's `OrchestrationV2Command` schema (`client/map/tests.rs`) and accepted by a real T3
server. While the agent works the button is Stop until there is text; then Send (tooltip says Steer or Queue) with Stop
beside it. The setting lives in Settings → Messages (`ui-preferences.json`: `followUpBehavior`).

## 5. The queue above the composer

A queued message is a run with `status: "queued"`; T3 hides its user message from the timeline (`activeVisibleTurnItems`)
and lists it above the composer (`deriveThreadQueueWorkflowState`): runs sorted by `queuePosition ?? ordinal`, minus
automatic wake-ups (messages with `delegatedCompletion` / `notification`). Each row:

| button | command | when |
| --- | --- | --- |
| edit | `queued-run.edit {runId, text}` (attachments absent: kept) | always; loads the text in the composer, Enter saves, Escape or Cancel restores the draft |
| steer | `queued-message.promote-to-steer {queuedRunId, targetRunId: active run}` | a run is active and the provider can steer |
| send now | `queued-run.start {runId}` | nothing is running (a failure or stop holds the queue: `queueHeld`) |
| remove | `queued-run.cancel {runId}` | always |

A message removed from the queue (its run `cancelled` without having started) leaves the timeline too, but only among the
thread's own items: T3 hides a held run's rows only when their `visibility` is `local`, and Kiln does the same.

Steering is also refused by T3 once Stop was requested or while compacting (`threadCanSteer`); we only look at the provider's capabilities. T3's `restart` delivery is not offered. Send-now and steer are two buttons here, one "Send now" in T3. More than three rows fold behind *Show N more*. Deferred: reordering (`queued-run.reorder`), `queue.resume`, keyboard
shortcuts for steer-next / edit-latest, editing a queued message's attachments.

Terminal output, commented diff lines and quotes of assistant responses are chips in the message too: [`selection-quotes.md`](selection-quotes.md).

## 6. Oracle notes

Against `t3 serve` (isolated base dir): `projects.searchEntries` accepts an empty query and any `cwd`; every provider in
`server.getConfig` has `slashCommands` and `skills` arrays (empty until probed); `deliveryIntent: "auto" | "steer"` with
`start_immediately` and `queue_after_active` are all accepted. A failed first run does not hold a queued second one in the
real server (it starts), so edit / cancel / start frames are only schema-checked there.

Screenshots: `docs/reference/img/composer-slash.png`, `composer-mention.png`, `composer-queue.png`
(`cargo run -p kiln-app --example screenshot -- out.png --demo --select Relay --compose "/co"`, `--queue`).


## Model picker

The picker uses the composer's environment catalog and settings. Search spans provider instances and
matches model names, slugs, and provider labels. Browsing a provider folds models marked `isLegacy`
behind Show more, with favorites kept visible. This follows T3's catalog classification, including
the bundled legacy slugs for Kiln's providers. Custom models remain visible when hidden preferences
name them. Stars send `server.updateSettings` with `patch.setModelFavorites` and the config stream
refreshes the picker. Number shortcuts select a visible model, and the option column applies a
value to the highlighted model.
