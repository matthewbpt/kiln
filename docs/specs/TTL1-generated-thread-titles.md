# TTL1: Generated thread titles

Status: ready-for-agent. Reference: T3 Code at `afdba59e` (`ThreadTitleRegenerationService`, `TextGeneration`,
the per-provider text generators, `textGenerationPrompts`, `threadTitleContext`).

## Problem Statement

Kiln names a thread with the first eight words of its first message. The sidebar fills with titles such as
"Can you have a look at why the..." that do not tell threads apart, and "Regenerate title" gives the same
words again. There is no way to choose which model writes titles.

## Solution

A model writes the title. The thread shows a short stand-in at once, the agent's turn starts as before, and the
title is replaced when the model answers. The user picks the model, and its reasoning level, in Settings with
the same model picker the composer uses. "Regenerate title" writes a new title from the whole conversation.
A title the user typed is never replaced by the model unless they ask for a regeneration.

## Current state

Already there:

- Wire fields: `titleSeed` on `message.dispatch`, `generateTitle` on launch, `regenerateTitle` on
  `thread.metadata.update`, `titleRenamed`, `titleRegeneration`, `lastTitleRegeneration`, and the settings keys
  `textGenerationModelSelection` (default `codex` / `gpt-6-luna` / `reasoningEffort: low`),
  `threadTitleInstructions` and `textGenerators`.
- The domain seeds an untitled thread from its first message, sets `titleRegeneration`, and queues a
  `thread-title.generate` effect (`initial {messageId}` or `regenerate`).
- The app and `t3_thread_update` can request a regeneration; the app disables the menu item while one is pending.
- The model picker (MP1) with targets for the composer, the default model and a project's default model.
- `server.updateSettings` persists settings and streams `settingsUpdated`.
- A server-side text generation seam used by git actions, with a one-shot `claude -p` implementation.

Missing or wrong:

- No model is asked: the effect truncates the first message.
- The command `thread.title.regeneration.complete` is rejected as unsupported.
- **Bug:** the effect writes the title with `thread.metadata.update`. That sets `titleRenamed: true` and does not
  check the request, so a rename made while it is pending is overwritten, and a generated title looks user-made.
- Nothing reads `textGenerationModelSelection` or `threadTitleInstructions`.
- The settings patch deep-merges a model selection, so switching model can keep the old model's options.
- No Codex or Antigravity one-shot generation; no `supportsTextGeneration` on provider snapshots.
- Title effects share the thread's FIFO lane (T3 gives them their own).
- The app sends the whole first message as `titleSeed`.
- No Settings control; a failed regeneration is not shown.

## User Stories

1. As a user, I want a new thread titled by a model, so that I can recognise it weeks later.
2. As a user, I want a short stand-in title immediately, so that the thread is identifiable while the model works.
3. As a user, I want the agent's turn to start without waiting for the title, so that titles cost me no time.
4. As a user, I want to answer approvals, steer and stop while a title is being written, so that a slow title never blocks my thread.
5. As a user, I want to choose the title model in Settings, so that I control cost, speed and which account is used.
6. As a user, I want that choice made in the familiar model picker (provider tabs, search, favourites, shortcuts), so that I do not learn a second control.
7. As a user, I want to set the model's reasoning level in the same picker, so that titles stay cheap.
8. As a user, I want to reset the choice to the default, so that I can undo an experiment.
9. As a user, I want only models that can write text offered, so that I cannot pick one that will always fail.
10. As a keyboard or screen-reader user, I want the control to have a descriptive name and a Click action, so that I can use it without a pointer.
11. As a user with only Claude installed, I want titles to work with no setup, so that the Codex default does not leave me with truncated messages.
12. As a user whose chosen provider is disabled, signed out, missing or out of usage, I want another capable provider used, so that titles keep working.
13. As a user with several instances of one provider (work and personal), I want the chosen instance's binary, environment and home used, so that the right account pays.
14. As a user, I want to pick a Claude model for titles.
15. As a user, I want to pick a Codex model for titles.
16. As a user, I want to pick an Antigravity model for titles.
17. As a user, I want title generation to run no tools, hooks, MCP servers or plugins, so that my prompt cannot cause side effects.
18. As a user, I want title runs not to appear in my provider's session history, so that my history stays clean.
19. As a user, I want "Regenerate title" to consider the whole conversation and the previous title, so that the title follows what the thread became.
20. As a user, I want to see that a regeneration is pending, so that I do not ask twice.
21. As a user, I want to be told when a regeneration failed and why, so that I can fix my sign-in or model.
22. As a user, I want a failed automatic title to leave the stand-in silently, so that a background nicety never interrupts me.
23. As a user, I want my rename to win over a title still being generated, so that my words are never replaced.
24. As a user, I want a thread I or an agent named before its first message to keep that name.
25. As a user, I want regenerating a renamed thread to replace the name, because I asked for it.
26. As a user, I want a hung model to be given up on, so that no thread stays "regenerating" for ever.
27. As a user, I want a title that was pending at a server restart to finish or fail, so that nothing is stuck.
28. As a user, I want a first message that is mostly screenshots titled from the images where the provider supports them.
29. As a user, I want titles without quotes, trailing punctuation or the project name, so that the sidebar reads cleanly.
30. As a user, I want my `threadTitleInstructions` (set from T3 or by import) honoured, so that titles follow my style.
31. As a user who imports from T3, I want my title model and instructions carried over.
32. As a T3 mobile or web user connected to Kiln, I want titles, regeneration and the model setting to behave as on a T3 server.
33. As a Kiln user connected to a T3 server, I want its generated titles and pending state shown correctly.
34. As an agent launching threads over MCP, I want untitled launches titled and explicit titles kept.
35. As an agent, I want `t3_thread_update` with `regenerate_title` to produce a model title.
36. As a user, I want deleting a thread to drop its pending title work.
37. As a user starting many threads at once, I want title runs bounded, so that they do not starve real agent work.

## Implementation Decisions

### Wire contract (match T3 exactly)

- Settings keys: `textGenerationModelSelection` (`{instanceId, model, options?: [{id, value}]}`) and
  `threadTitleInstructions` (trimmed string, default empty). Written with `server.updateSettings`.
- Patch rule: if the patch carries `instanceId` or `model`, the selection is replaced whole; otherwise `options`
  merge by id, and an empty array removes them.
- Initial title: `message.dispatch` with `titleSeed` on an untitled thread emits `thread.metadata-updated` with the
  seed and `titleRegeneration {requestId: commandId, startedAt}` (exists).
- Regeneration: `thread.metadata.update {regenerateTitle: true}` (exists). `regenerateTitle: false` or a `title` clears the pending request (exists).
- New: `thread.title.regeneration.complete {commandId: "<requestId>:title-complete", threadId, requestId, title?, outcome?: {status: "renamed" | "unchanged" | "failed", message?}}`.
  It applies only while `titleRegeneration.requestId` equals `requestId`. It then sets `title` (if given) with
  `titleRenamed: false`, records `lastTitleRegeneration {status, message?, requestId, completedAt}` when an outcome
  is given, clears `titleRegeneration`, and emits `thread.metadata-updated`. `outcome` is sent for regenerations
  only. It sits in T3's `OrchestrationV2Command` union, so Kiln decodes it from the same entry points as T3.

### Not overwriting a user's title

- The effect reads the thread first and does nothing if the request is no longer current.
- It finishes only through the completion command, never `thread.metadata.update`. A rename clears the request, so
  a late answer is a no-op in the domain even if it arrives after the first check.
- The existing rule for a title chosen before the first message stays.

### Title effect (server)

- Context, initial: the first message's text (limited to 8,000 characters) and attachments.
- Context, regenerate: port T3's thread title context: user and assistant messages only, no streaming messages,
  8,000 characters in total, 2,000 per message before spare budget is redistributed, the first user message always
  kept, at most four attachments; plus the previous title.
- Nothing to title: outcome `failed`, "This thread has no messages to title yet."
- Working directory: the thread's worktree if it still exists, else the project's workspace root.
- Prompts: port T3's initial and regenerate title prompts, instruction section, attachment metadata and output
  schema `{title, needsRefinement}`, replacing the product name with Kiln. `needsRefinement` is accepted and ignored.
- Cleaning: unwrap a JSON-wrapped title, first line only, strip one pair of wrapping quotes, collapse whitespace,
  cut to 120 characters with `...`. Empty becomes "New thread". The literal answer "title" is a failure.
- Outcomes: "New thread", or a regeneration equal to the current title, is `unchanged`; otherwise `renamed`.
- Retries: an initial title is retried twice (2 s, then 4 s); a regeneration is not. Failures mentioning 401, 403,
  forbidden, unauthorized, quota or usage limit are not retried.
- Failure message: the last non-empty line of the error detail, at most 300 characters, else "Title generation failed."
- A generation failure is a completed effect with a `failed` outcome, not an outbox failure. If the effect itself
  is exhausted, the completion command is still dispatched with `failed`.
- No heuristic title on failure: the stand-in stays.

### Effect scheduling

- `thread-title.generate` gets its own lane: it neither waits for nor blocks the thread's other effects, and at most
  `concurrency - 1` run at once.
- Its lease must cover the worst case (three 180 s attempts plus backoff), so it is not run twice. EFF2's lease
  renewal satisfies this if it lands first; do not otherwise change other effects' leases.
- A title effect running when the server stops is re-queued at startup (safe, because of the request check).
- Deleting a thread cancels its unsettled title effects.

### Choosing the provider

- Use `textGenerationModelSelection`, read at generation time.
- It is unusable if its instance is unknown, disabled, not text-generation capable, in `error` because it is not
  installed or signed out, has the model marked `supportsTextGeneration: false`, or has an exhausted usage window.
  A still-pending probe does not count.
- Fallback order, as T3: default instances of codex, claudeAgent, antigravity, then configured instances of those
  drivers; first another instance, only then another model of the rejected one. Each uses the driver's text default
  (codex `gpt-6-luna`; Claude `claude-haiku-5-5`; Antigravity `antigravity-default`). The thread default model is
  preferred only when it is a custom model on that instance.
- A fallback never rewrites the saved setting. With no usable provider the request fails.
- Deviation: T3 can also select an API "text generator" (`textGenerators`). Kiln does not implement those, so such
  a selection is treated as unknown and falls back.

### Per-provider generation

One deep module: given provider instance, model selection, working directory, prompt, JSON schema and image
attachments, return a JSON object or an error. Thread titles are its first user; the existing text generation seam
gains a thread-title operation backed by it. Every driver uses the chosen instance's binary, environment, home and
launch arguments, with the prompt never on the command line.

- **Claude:** `claude -p` with JSON output and `--json-schema`, `--model`, `--effort` when chosen, no tools, slash
  commands disabled, strict MCP config, permission mode `dontAsk`, settings with `disableAllHooks`, and
  `--no-session-persistence` (retry without it if the CLI rejects the flag). Title runs use one fixed directory
  under the Kiln home, so Claude does not record a project per worktree. Images go as stream-json content blocks;
  if that fails, retry once without them. 180 s timeout.
- **Codex:** `codex exec --ephemeral`, read-only sandbox, `--skip-git-repo-check`, `--output-schema`,
  `--output-last-message`, `--image` per image, reasoning effort from the selection else `low`, hooks, plugins,
  apps and connectors off. List MCP servers (10 s limit) and disable each; if they cannot be listed, fail.
  `--thread-source thread_title` from Codex 0.150. A model the account does not list resolves to the same family,
  then the default, dropping options chosen for the original. 180 s timeout.
- **Antigravity (ACP):** a throwaway ACP session in an empty temporary directory. Select the model (never send
  `antigravity-default`) and the saved thinking level, ignoring a rejected level. Prefix the prompt with an
  instruction to use no tools and return only JSON; text only. Refuse every permission, elicitation, file and
  terminal request, which fails the run. Fail if files were written. Remove the session's files. Extract the JSON
  object from the reply. Unavailable, and reported `supportsTextGeneration: false`, when the profile has non-empty
  global hooks or MCP configuration. 180 s timeout.
- There is no other ACP driver in Kiln.
- On timeout or cancellation the child process is killed.

### Stand-in title

The app sends a shortened `titleSeed` (the same shortening it uses for a new thread's title), not the whole message.
The server stores whatever seed a client sends. MCP and launch seeding keep their current shortening.

### Settings UI

- Settings → Threads gains "Text generation model", under Default model, with the hint "Writes thread titles."
- It is a new model picker target: never unset (no "clear"), with a reset-to-default action, the option column for
  reasoning, and its own element ids so it does not collide with the default-model popover.
- It reads and writes **this computer's server** setting (not an app preference, and never silently a remote
  environment's). The control is unavailable until the local server reports. A refused save restores the old value
  and shows the error, as other server settings do.
- Instances and models that cannot generate text are not selectable. If the saved selection is unusable, the control
  still shows it and says another model will be used.
- Accessible name includes the current choice; Click opens the picker. Verify with headless `agent-desktop`.

### Client

When a regeneration the user asked for here ends `failed`, show its message; `unchanged` says the title was kept.
Match on `lastTitleRegeneration.requestId`.

### Import

Add both settings keys to the T3 settings import.

### Docs

Update `orchestration.md` (command, lane, restart) and `providers.md` (one-shot text generation).

## Testing Decisions

Test what a client or a CLI can observe (events, snapshots, settings, process arguments and stdin, rendered
controls), not internal calls. Seams, highest first:

1. **Server over its wire API with an injected text generator** (the primary seam; the server option already
   exists). Cover: stand-in then generated title; turn starts and approvals work while the generator is blocked;
   rename during generation wins; regenerate outcomes `renamed`, `unchanged`, `failed`; retry counts; fallback
   selection; settings patch replace/merge; restart with a pending title; delete. The test generator's title keeps
   today's shortening so existing flow tests hold. Prior art: server orchestration flow and server settings tests.
2. **Domain command → events** for the completion command, including a stale request. Prior art: run lifecycle tests.
3. **Fake provider executables** for each driver: arguments, environment, stdin, structured output, bad output,
   non-zero exit, timeout (short injected limit), Antigravity tool request. Prior art: the fake `claude` script
   test and the ACP replay tests.
4. **App model and GPUI tests:** the new picker target saves a server settings patch, resets, hides incapable
   models; failed regeneration surfaces. Prior art: MP1 and SET1 tests.

Pure tests for title cleaning, context budgets and prompts, using cases from T3's tests. Compare the completion
events and `lastTitleRegeneration` against an isolated real T3 server where practical. Live-CLI runs are optional
and ignored by default.

## Out of Scope

- Using the setting for commit messages, pull request text or branch names; `sourceControlWriterModelSelection`.
- API text generators (`textGenerators`) and `textGenerators.listModels`.
- Per-project overrides of these settings.
- An editor for `threadTitleInstructions`.
- Fetching linked pull request or issue content for the prompt; fork-source context (Kiln has no forks yet).
- Renaming the provider's native session when the title changes (`provider-session.apply-thread-title`). Kiln keeps
  passing the title when a session starts.
- Changing how delegated task threads are titled.
- Backfilling titles of existing threads.

## Further Notes

Open questions (the spec assumes the recommended answer):

1. **Should commit/PR/branch text use this model too?** T3 does, unless a source-control model is set. Recommended:
   no for TTL1; follow up, and then widen the setting's hint.
2. **Keep T3's `codex` / `gpt-6-luna` default?** Recommended: yes, for wire parity; Claude-only users fall back to Haiku.
3. **Where in Settings?** Recommended: Threads, next to Default model.
4. **Edit remote environments' title model from this app?** Recommended: no; each server uses its own setting.
5. **Include Antigravity generation, or mark it incapable?** Recommended: include it, with T3's guards. It is the
   largest of the three and could be split off.
6. **Expose title instructions in Kiln's Settings?** Recommended: not yet; the server honours the saved value.
