# IMP2: import Claude Code and Codex CLI sessions

Status: ready-for-agent

## Problem Statement

Work done by running `claude` or `codex` in a terminal does not appear in Kiln. It cannot be
searched, read or continued here. The import wizard (IMP1) only reads T3 Code's own history.

## Solution

The import wizard gets a third source, **Claude Code and Codex sessions** on this computer. It lists
the sessions by project folder, lets the user pick them, and imports each as a settled thread. The
next message in an imported thread resumes the provider's own session, so the agent still has the
whole conversation.

## User Stories

1. As a user, I can choose "Claude Code and Codex sessions" on the wizard's first step.
2. As a user, I see my recent sessions grouped by project folder, with title, provider and date.
3. As a user, I can tick whole folders or single sessions.
4. As a user, sessions that Kiln, T3 Code or another SDK app started are hidden unless I ask for them,
   so the list holds the work I did myself.
5. As a user, a session that already belongs to a thread here is never imported twice.
6. As a user, a folder that is already a project here is matched to it without asking.
7. As a user, a session run in a git worktree lands in the main repository's project, and its thread
   works in that worktree.
8. As a user, I can open an imported thread and read the conversation.
9. As a user, my next message continues the same Claude or Codex session.
10. As a user, if that session no longer exists, or I switch provider, the agent is still given the
    earlier conversation.
11. As a user, I am told when a long conversation was cut down.
12. As a user, I can run the import again later to bring in new sessions.
13. As a screen reader user, every new control has a name and an action.

## What T3 does

`agentSessions.scan` and `agentSessions.import` (`packages/contracts/src/agentSessions.ts`), with
`project/AgentSessionScanner.ts` and `project/AgentSessionImporter.ts`. Its welcome page offers it.

- Reads `<claude config>/projects/*/*.jsonl` and `<codex home>/sessions/Y/M/D/rollout-*.jsonl` (and
  Pi), once per distinct home among the enabled provider instances.
- Imports **per project**: every session of a folder from the last 30 days, at most 100 per call.
  There is no picking of single sessions.
- Takes user and assistant text only. Keeps the first user message and the most recent history, 200
  messages in all, and adds a `history-truncated` system notice.
- Thread id `import:<providerInstanceId>:<providerSessionId>`; settled; run-less messages
  (`orchestration-v2/importedHistory.ts`); a provider thread with a strong `nativeThreadRef`.
- Does not import a session an existing thread owns. A re-import updates a thread that has no runs and
  leaves one that has.
- Excludes the home folder, temp folders, `~/Downloads`, `~/Documents/Codex`, T3's own folders and
  missing folders. A linked worktree counts toward its main checkout.

## What Kiln has and is missing

Has:

- The wizard and its engine: `kiln-app/src/model/import.rs`, `ui/import_wizard.rs`,
  `kiln-client/src/import/`, and `import.applyThread` on the server, which writes a whole
  `ThreadProjection` ([import reference](../reference/import.md)).
- Resume: `kiln-server/src/effects.rs` resumes whenever the run's provider thread has a native id,
  and otherwise hands the fresh session a transcript (`import/transcript.rs`).
- Transcript discovery and parsing for usage figures (`kiln-server/src/usage/`), with the config
  folder rules (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`).

Missing:

- Any reading of transcripts as conversations.
- `transcript::preamble` only carries messages that belong to an earlier run. Imported messages have
  no run, so a fresh session would be told nothing.
- Kiln has no `agentSessions.*` RPCs.

## Facts checked

- Claude Code 2.1.345 resumes a session id from a subfolder, the repository root and an unrelated
  folder alike, and keeps the same id. So the thread's folder need not equal the session's, and a
  resumed session grows the same transcript the CLI uses.
- Most transcripts on a machine used with T3 Code or Kiln were not started by hand: in one Claude
  config folder, 13 of 133 recent sessions had entrypoint `cli`; the rest were mostly `sdk-ts` and
  `t3-code`. Kiln itself sets `CLAUDE_CODE_ENTRYPOINT=sdk-ts` and names itself `T3 Code` to Codex.

## Implementation Decisions

### Shape

A third source for the existing wizard, not a second wizard. The server turns a session into a
`ThreadProjection`; the client engine then maps projects and calls `import.applyThread` as it does
for the other sources.

Two Kiln RPCs, both with scope `orchestration:operate` (the listing reveals what the user has been
working on):

- `import.scanSessions { includeOlder }` → `{ sessions, truncated }`. Each entry: provider, provider
  instance id, session id, title, folder, project root, worktree path and branch if any, last
  activity, `startedByApp`, and whether it is already imported or has changed since.
- `import.readSession { providerInstanceId, sessionId }` → the projection and its notes.

The client never sends a file path. The server resolves ids against what it scanned.

### What is listed

- Roots: the config folder of each enabled Claude and Codex instance, using the instance's own
  environment, then the server's, then the default. A folder shared by two instances is read once,
  and the default instance owns it.
- The last 30 days, by file modification time. "Include older sessions" removes the limit.
- Claude: the `.jsonl` files directly in each project folder (nested `subagents/` files are not
  sessions). Codex: `rollout-*.jsonl`, leaving out subagent rollouts. A rewound Codex rollout reads
  the history it inherits (`history_base`), as T3 does.
- `startedByApp`: Claude entrypoint starting `sdk-`, or `t3-code`; Codex originator `T3 Code`. These
  are hidden unless "Include sessions started by other apps" is ticked. A missing value counts as the
  user's.
- Never listed: a session whose id is the native id of any provider thread in this store (other than
  its own imported thread); an excluded folder (T3's list, plus Kiln's home and `~/.kiln`); a missing
  folder; a session T3's parser rejects (no user message, bare commands with no reply, only Claude's
  own error replies).
- One session id in two files: the newest wins.
- Reading runs off the async runtime, remembers a file until its size or time changes (as usage
  does), and stops at 5000 files per root, reporting `truncated`.

### Projects

For each session folder, in order: the deepest existing project that contains it; else the main
checkout of the git repository it is in; else the folder itself. A linked worktree maps by its main
checkout and sets the thread's `worktreePath` and branch. The Map step offers the same choices as
today. (T3 instead makes a project of a repository subfolder; resume works from either, so Kiln keeps
one project per repository.)

### The thread

As T3:

- Id `import:<providerInstanceId>:<providerSessionId>`, source id `cli-sessions`.
- Title: the user's rename, else the generated title, else the Codex thread name, else the first
  line of the first request (100 characters), else "Imported thread".
- Parsing follows `AgentSessionScanner.ts`: skip sidechain, meta and compact-summary records; turn
  Claude's command and shell markup back into what the user typed; drop Codex's duplicate copies of a
  prompt.
- User and assistant text only; the first user message plus the latest 199; the truncation notice.
- Run-less messages and turn items, one idle provider thread with the native ref, set active.
- Model from the transcript, else the instance's default. Settled at the last activity time.
- Runtime and interaction modes: the same defaults as a new thread.

### Continuing it

- The first run must resume the imported native id. Pin this with a test; do not assume the domain
  picks up the imported provider thread.
- `transcript::preamble` also includes run-less messages, ordered by creation time.
- Before resuming an imported thread that has no earlier run, check that the session's transcript
  still exists (Claude Code deletes old ones, by default after 30 days). If it is gone, start a new
  session with the preamble and add a system notice saying so.

### Running it again

An imported session is listed as "Imported" and cannot be ticked. If its transcript has changed and
the thread has no runs, it can be ticked as "Update", which adds the new messages and keeps the
thread's title, settled and archived state. A thread that has run in Kiln is left alone.

### Wizard

- Source step: add the third choice. There is nothing to type.
- Choose step: folders with their sessions, the two "include" boxes, and "Select all". Nothing is
  ticked to start with. The settings checkbox and the archived option are hidden for this source.
- Review step: counts per project, and one line: "Close a session in the terminal before continuing
  it here." Both programs would otherwise write to the same session.
- Rename "Import from T3 Code…" to "Import…" in Settings and the command palette.

### Docs

Add the source, the two RPCs and the preamble change to `docs/reference/import.md`.

## Testing Decisions

Pre-agreed seams:

1. **Parser** (pure, `kiln-server`): fixture transcripts for each provider → title, messages, model,
   `startedByApp`, truncation. Derive fixtures from T3's `AgentSessionScanner.test.ts`; never commit
   a real transcript.
2. **Server RPC** (temp store, temp config folders): scan and read; ownership and folder exclusions;
   worktree and subfolder mapping; re-import and update.
3. **Resume** (provider replay): the first message in an imported thread opens with `--resume <id>` /
   `thread/resume`; with the transcript removed it starts fresh with the earlier messages.
4. **Wizard model** (`kiln-app/src/model/import.rs`): the third source's steps, filters and ticks.
5. **UI** (`kiln-app/tests/ui.rs`): choose the source, tick a session, import, see the thread.

Tests point `CLAUDE_CONFIG_DIR` and `CODEX_HOME` at temp folders. No test reads the real ones.

## Out of Scope

- Tool calls, reasoning, images and checkpoints from the transcript.
- Antigravity and Pi sessions; compressed Codex rollouts (`.jsonl.zst`).
- Sessions on another machine.
- Watching for new sessions, or syncing a thread the CLI keeps using.
- T3's `agentSessions.scan` / `import` RPCs. They import by project, not by session, and would be a
  separate ticket if a T3 client's welcome page needs to work against Kiln.

## Open questions

1. Should the first-run offer also appear when there are CLI sessions but no T3 Code data?
   Recommended: yes. Offer when a T3 folder or any session file from the last 30 days exists, checked
   by file time only, without parsing. Write the `import-offered` marker whether or not there was
   anything to offer, so later startups do no work.
2. Should a thread the user deleted be importable again? T3 purges and recreates it. Recommended:
   follow what the wizard does today, and pin that with a test.
