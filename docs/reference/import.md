# Importing a T3 Code installation (IMP1)

How Kiln brings another T3 Code installation's projects, threads and settings into the app's
own server: what T3 already offers, where T3 keeps its data, which RPCs read a whole thread, and the
design we chose. The source can be a data folder on this computer or another environment reached by
pairing.

Code: `kiln-protocol/src/import.rs` (types), `kiln-server/src/import/` (the target side and the local
reader), `kiln-client/src/import/` (the remote source, plan and engine), `kiln-app/src/model/import.rs`
and `ui/import_wizard.rs` (the wizard), and `kiln-app/src/client/import.rs` (the backend glue).

## 1. What T3 has

T3 has **no import, export or backup feature** for its threads.

- `t3_thread_transfer` / `ContextTransfer` and `t3_worktree_handoff` move *context* or a worktree
  between threads of the **same** server. They are not import features.
- `ThreadForkService` forks a thread within a server.
- `/transcript` is a text export meant for reading.
- **The one precedent is `orchestration-v2/legacy/LegacyV1ThreadImporter.ts`.** It turns v1
  threads (`state.sqlite`) into v2 by emitting one event per entity (`thread.created`,
  `message.updated`, `turn-item.updated`, …) with event ids prefixed `migration:v1`. It marks the
  thread `historyOrigin: "v1_import"`. We copy its approach (one upsert event per entity), but we
  do not reuse `historyOrigin`. That enum is closed (`native | v1_import`), so a new value would
  break T3 clients that decode our threads.
- When a provider thread has no native session ref, T3 sends the prior conversation as a
  `full_thread_summary` **context handoff** (`ContextHandoffService.ts`, `Orchestrator.ts`
  ~2978, `needsFullContext = nativeThreadRef === null`). That is T3's answer to "continue a thread
  whose provider session is gone".

## 2. Where T3 keeps its data (`~/.t3/userdata`, or `<--base-dir>/userdata`)

| File | What |
|---|---|
| `statev2.sqlite` (+ `-wal`, `-shm`) | The live v2 database, in WAL mode. 476 MB on a heavy install. |
| `state.sqlite` | The v1 database, already migrated into v2 by T3. Not read. |
| `environment-id` | The install's environment id. We use it as the import's `sourceId`. |
| `settings.json` | Server settings (`ServerSettings`). It may hold credentials, e.g. `cloudSpeechCredentials`. |
| `client-settings.json` | The web or desktop client's settings: confirmations, notifications, fonts, browser, etc. |
| `keybindings.json` | Custom keybindings. |
| `desktop-settings.json` | Window bounds and `serverExposureMode`. |
| `attachments/<id><ext>` | Message attachments, named by the id the message holds. |
| `secrets/`, `auth_*` tables | Signing keys, sessions and pairing links. **Never read.** |

**Event store versus projections.** `orchestration_events` is the event log shared by threads and
projects. T3 **prunes** it: after a day, a pass deletes events up to a mark
(`ProjectionMaintenance.ts`). Older threads therefore exist only as projections. The projections
are `orchestration_v2_projection_*` tables, one per entity:

- runs, run_attempts, nodes, subagents
- provider_sessions, provider_threads, provider_turns
- runtime_requests, messages, plans, turn_items
- checkpoint_scopes, checkpoints, context_handoffs, context_transfers

Each row holds the wire entity in `payload_json`. Every table has a `thread_id` column except
`context_transfers`, which uses `source_thread_id` and `target_thread_id`. Thread rows are in
`orchestration_v2_projection_threads`. Projects are in `projection_projects`, which has columns
rather than a payload: `title`, `workspace_root`, `scripts_json` and others.

**Verified against a real server**, with T3 still running, i.e. the live-install case
(`crates/kiln-server/tests/oracle_import.rs`, ignored, one Haiku turn). What the files give equals
what `getThreadProjection` gives, except for tool output (see §3). The capture is
`fixtures/ws/oracle/import-thread.json`.

## 3. Reading a whole thread over the wire

| RPC | Use |
|---|---|
| `orchestration.subscribeShell` snapshot | Projects (with `repositoryIdentity`) and active thread shells. |
| `orchestration.getArchivedShellSnapshot` | Archived thread shells (`{threads}`), which are not in the live snapshot. |
| `orchestration.getThreadProjection {threadId}` | The **whole** `ThreadProjection`, unbounded. |
| `orchestration.getTurnItem {threadId, itemId}` | `{item}` with its full tool output. |
| `assets.createUrl {resource:{_tag:"attachment", attachmentId}}` | A signed URL (no bearer token) for an attachment's bytes. |
| `server.getConfig` / config snapshot | `settings`: the effective server settings, defaults included. |

**Gotcha:** a real T3 server's `getThreadProjection` leaves tool output out. A
`command_execution` item comes back with `outputOmitted: true` and no `output`, while the database
row has the output. The remote source therefore fetches each omitted item with `getTurnItem`, eight
at a time. If a fetch fails, the trimmed item is kept. The bounded HTTP snapshot and the history
pages are made for display and do not help here.

Client settings exist only on the client side, so a remote source has none. A remote source's
server settings are reduced to the keys that differ from `default_server_settings()`.

## 4. Writing a thread: `import.applyThread` (our RPC, scope `orchestration:operate`)

Input: `{sourceId, projection, targetProjectId, pathMap[{from,to}], sameMachine, onExisting: skip|update}`.
Result: `{threadId, outcome: imported|updated|skipped, notes[{kind, detail}]}`.

1. **Prepare** (`import/prepare.rs`, pure):
   - Set the project id.
   - Rewrite paths with the prefix map. Only whole path segments match.
   - **Provider sessions are dropped.** They are processes of the source. Provider threads lose
     their `providerSessionId`.
   - On **another machine**, provider threads also lose `nativeThreadRef` and
     `nativeConversationHeadRef`, and checkpoints are dropped. Checkpoint refs are git refs in the
     source's repository, so runs lose their `checkpointId`.
   - A `worktreePath` that does not exist here is dropped, and the thread uses its project's
     folder.
   - **Work in flight is closed.** Queued runs become `cancelled`. Preparing, starting, running and
     waiting runs become `interrupted`, and so do their attempts, nodes, provider turns and items.
     Pending runtime requests become `cancelled`. Each of these changes adds a note.
2. **Events** (`import/apply.rs`): `thread.created`, then one upsert per entity in dependency
   order. Every event carries the thread's `updatedAt`, so the imported thread sorts where it did
   at the source. The domain reducer rebuilds the projection and the shell. A T3 mobile app
   connected to us sees the thread like any other.
3. **Idempotency:**
   - A first import commits under the receipt `import:<sourceId>:<threadId>`.
   - **Ids are kept.** A thread this server already has is skipped (`onExisting: skip`, the
     default). With `update`, the entities are re-emitted under a new receipt, starting with
     `thread.metadata-updated` instead of `thread.created`.
   - Ids are UUIDs, so in practice the only possible clash is a thread imported earlier.
4. The commit **does not run the settlement hook**. An imported child's completed run must not
   settle its parent's delegation a second time.

`import.putAttachment {attachment: ChatAttachment, dataBase64}` stores the bytes where our
attachment store looks for that id (`AttachmentStore::resolve_path`). It writes to a part file and
then renames it, and it accepts at most 50 MiB. If an attachment of the same size is already
there, it is left alone (result `false`).

## 5. Provider continuity

On the **same machine**, meaning a local install that was not marked as copied, native refs are
kept. Claude, Codex and ACP resume their own sessions from their CLI homes, so the thread
continues as if nothing happened.

Otherwise the next turn opens a **fresh native session**. `sessions.rs` then passes it the earlier
transcript through the provider's system-prompt channel (`OpenSessionInput.append_system_prompt`;
all three adapters honour it). The transcript is built by `import/transcript.rs`:

- user and assistant messages of earlier runs that were not rolled back;
- oldest first;
- at most 8 000 characters per message and 48 000 in total, dropping the oldest messages first.

This is T3's `needsFullContext` rule with a simpler delivery: T3 uses a context-handoff record for
it, Kiln only for a change of provider (orchestration.md, "Changing provider"). When such a handoff is
due with the whole history (`full_thread_summary`), the preamble is left out. The rule is general: it also covers a thread rewound on a provider
that cannot truncate its history.

## 6. Settings

**Server settings** (`import/settings.rs`). The mapped keys are written to `<KILN_HOME>/settings.json`.
The file that was there before is kept once as `settings.json.before-import`.

- **Mapped:** `sidebarAutoSettleAfterDays`, `sidebarAutoSettleOnMerge`,
  `sidebarAutoSettleKeepPullRequests`, `autoResumeLimitedThreads` and `snoozeLimitedThreads`.
  `providerInstances` (PROV1): each instance is copied under its own id (replacing ours of that
  id): enabled, display name, accent colour, plain environment variables and the driver `config`
  (binary path, home path, launch arguments, custom models). Sensitive environment rows and
  secret-looking config fields (`apiKey`, …) are left out and listed as skipped, per row
  (`providerInstances.<id>.environment.<NAME>`); T3 keeps their values in its secret store,
  which is never read. Instances of drivers Kiln cannot run are kept, as T3 keeps them. A
  default instance keeps Kiln's earlier `providers.<driver>.binaryPath`.
  `defaultModelSelection` goes to the app's preferences (`defaultModel`).
- **Never imported:** any key that looks like a credential (`secret`, `token`, `credential`,
  `password`, `apiKey`). Auth, secrets and pairing data are never read at all.
- **Listed as having no equivalent:** everything else, for example `worktreesDirectory`,
  `favorites` and `storageCleanup`.

**Client settings** (`model/import.rs::client_settings`). The keys our `Preferences` already reads
under T3's names are imported: `confirmThreadArchive|Delete|Unpin`, `notificationMode`,
`inAppNotificationsEnabled`, `followUpBehavior` and `sidebarListMode`. All other keys are listed as
having no equivalent.

**Not imported:**

- Keybindings: custom keybindings are not supported yet.
- `desktop-settings.json`: `serverExposureMode` would expose the server to the network without
  asking.

## 7. The wizard

![Choose](../img/imp1-choose.png)

The steps:

1. **Source.**
   - *This computer*: a data folder, by default `~/.t3/userdata`. The folder may be `userdata`
     itself or the `--base-dir` that holds it. A switch says "copied from another computer", which
     makes `sameMachine` false.
   - *Another machine*: a pairing link, or host + code. The environment is paired as with Add
     environment and stays in the list.
2. **Read.** For a local install, `statev2.sqlite`, its `-wal` and its `-shm` are **copied** to a
   temp directory and the copy is opened. The copy must pass `PRAGMA quick_check`; a copy that
   raced T3's checkpoint is retried up to 3 times. The install is never opened, locked or written.
3. **Choose.** Projects can be switched on or off, and threads ticked one by one. Delegated tasks,
   side chats and workflow steps are not listed: they come with their root thread. Archived
   threads are off by default. Settings are on by default.
4. **Map.** Each chosen project goes to a project here, a new project on a folder, or nowhere
   (skipped). The default is the first match of:
   1. the same project id (an earlier import);
   2. the same `repositoryIdentity.canonicalKey`, as in UI6/UI7;
   3. the same folder;
   4. "new project here" when the source's folder exists on this computer;
   5. otherwise *Choose…*, which blocks Continue.
5. **Review** (dry run): threads per project and their target, how many are already here, and the
   settings that map or do not.
6. **Import**, with progress. The run can be stopped; importing again resumes where it stopped,
   because finished threads are skipped.
7. **Result.** Counts, failures, notes grouped by kind, attachments, and settings.

![Review](../img/imp1-review.png) ![Done](../img/imp1-done.png)

The wizard is reachable from three places:

- the Settings button "Import from T3 Code…", under Environments;
- the command palette ("Import from T3 Code…");
- **once on first run**, when `~/.t3/userdata` exists. The marker file is `<KILN_HOME>/import-offered`.

## 8. Deferred

- The local reader does not resolve `repositoryIdentity` for the source's projects; it matches by
  id and folder only. The remote source has repository identities from the shell.
- Project scripts, default models, icons and other project metadata are not copied. Only the
  title and folder are. Scheduled tasks, issue-tracker bindings and pull request "files viewed"
  are not imported either.
- T3's context-handoff records are not used to continue an imported thread on its own provider; the
  transcript goes through the system prompt instead (§5). Changing provider does use one.
- Paths inside the transcript (tool inputs and file-change items) are kept as they were at the
  source.
- A very large thread is one commit. The reducer refreshes the visible timeline on each turn-item
  event, so that cost is O(n²) in the number of turn items. This was fine at the sizes we tried.

## 8. CLI sessions (IMP2)

A third source for the wizard: the Claude Code and Codex sessions on this computer. T3's own version is
`agentSessions.scan` / `import` (by project, not by session), which Kiln does not serve.

Code: `kiln-server/src/import/sessions/` (`parse`, `scan`, `place`, `build`, and the two RPCs in
`mod.rs`), `kiln-client/src/import/sessions.rs` (the source), and the wizard as above.

**RPCs** (scope `orchestration:operate`; the client never sends a path):

| RPC | Input → result |
|---|---|
| `import.scanSessions` | `{includeOlder}` → `{sessions[], truncated}`. Each: provider, instance id, session id, title, folder, project root, worktree path and branch, last activity, `startedByApp`, `status` (`new`, `imported`, `changed`). |
| `import.readSession` | `{providerInstanceId, sessionId}` → `{projection, notes[]}`. Refuses a session whose thread has run here. |

**Listing.** Roots are each enabled Claude and Codex instance's config folder (its own
`CLAUDE_CONFIG_DIR` / `CODEX_HOME`, then the server's, then `~/.claude` / `~/.codex`); a shared folder
is read once and the default instance owns it. The last 30 days by file time, unless
`includeOlder`. At most 5000 files per root, newest first. Files are parsed once and kept until
their size or time changes. Never listed: a session another thread's provider thread holds, the
home folder, temp folders, `~/Downloads`, `~/Documents/Codex`, `~/.t3`, `~/.kiln` and Kiln's home,
missing folders, subagent transcripts, and what T3's parser rejects. `startedByApp` is Claude
entrypoint `sdk-*` or `t3-code`, or Codex originator `T3 Code`; the wizard hides them unless asked.

**Projects.** The deepest existing project containing the folder; else the main checkout of its
git repository; else the folder. A linked worktree maps by its main checkout and becomes the
thread's `worktreePath` and branch.

**The thread** (`build.rs`): id `import:<instance>:<session>`, receipt source `cli-sessions`;
run-less messages and turn items (slot = the message's place in the whole conversation, so an
update gives the same message the same id); the first user message and the latest 199, with a
`system_notice` and a `history_truncated` note when messages were left out; one idle provider
thread with a strong native ref; settled at the file's time. An update (`status: changed`)
keeps the thread's title, settled and archived state. A deleted thread is never brought back.

**Continuing it.** The thread's first run resumes the native id (`NativeThread::Resume`), pinned
in `tests/import_sessions.rs`. `transcript::preamble` also carries messages that belong to no
run, so a fresh session is told the whole conversation. Before the first run of an imported
thread, `sessions.rs` checks the transcript still exists; when it does not, the session starts
fresh with the preamble and the run gets a notice. The wizard tells the user to close the session
in the terminal first, as both programs would write to one session.

**First run.** The offer also fires when a transcript from the last 30 days exists (file time
only); the `import-offered` marker is written either way.
