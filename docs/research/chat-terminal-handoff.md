# Moving a conversation between chat and the provider's CLI

Research and design, 2026-12-24. Nothing here is implemented.

**Evidence labels.** *Verified*: seen in a live run or read in source at the commit named. *Inferred*:
follows from what was verified, but not itself tested.

| Source | Version |
|---|---|
| Orca (`stablyai/orca`, MIT) | `edb9aa17` (2026-12-24), read only, never built or run |
| T3 Code clone | `1068d8a6` (2026-11-28) |
| T3 Code upstream | `6fbb2164` (2026-12-24) |
| Installed CLIs | `claude` 2.1.358, `codex` 0.177.4, `agy` 1.6.2, `vibe` 3.2.3 |

## 1. Summary

| Provider | Kiln → CLI | CLI → Kiln | Feasible? |
|---|---|---|---|
| **Claude Code** | Verified | Verified, if Kiln moves its resume point | **Yes**, one writer at a time |
| **Codex** | Verified | Verified live: both attached at once | **Yes**, the best fit: no handover needed |
| **Antigravity** | Only if Kiln changes where it stores conversations | Verified on that store | **Partly**: new threads only, weak MCP and status |
| **Mistral Vibe** | Flags exist, not run | Not run | **Unknown**: signed out on this machine |

**Recommendation.** Add a per-thread *terminal mode* owned by the server. The CLI runs in a server
terminal, and a provider-specific source turns its activity into ordinary T3 runs, so everything
around the thread keeps working. Build Claude first (one writer, handed over), then Codex (shared
live through its app-server). Do not type into the TUI or scrape its screen.

**The guess in the brief** was that bringing CLI turns back is the hard part. That is half right:

- Reading the turns back is tractable. For Codex it is nearly free, because they arrive as the
  notifications Kiln already maps.
- The hard parts are **ownership** (two writers silently lose turns on Claude and Antigravity) and
  **what other clients can do while the terminal owns the conversation**.

**A hazard that exists today.** If someone runs `claude --resume` on a Kiln thread's session in any
terminal, Kiln's next turn drops those terminal turns without a word (§3.1). It is worth fixing
whether or not this feature is built.

## 2. How Orca does it

Orca's README line is broader than what it ships. There are two separate mechanisms, and neither is
an in-place toggle of a structured chat. All of this was read in source or in its docs, not run.

**A. Structured chat ↔ CLI: a copy, or a replacement.**

- *Chat → terminal* is a **fork**. "Open a copy in terminal" runs `claude --resume <id>
  --fork-session` or `codex fork <id>` (`src/shared/agent-launch/startup/agent-resume-argv.ts`,
  `FORK_ARGV`). The chat keeps its own session and running work. Its queued prompts stay behind,
  after a confirmation (`native-chat-cli-fork-queued.ts`).
- *Terminal → chat* **adopts the same session**: it opens a chat, closes the terminal agent, waits
  for a proven exit, and imports the transcript (`cli-chat-resume-run.ts`,
  `cli-chat-resume-close-verdict.ts`, `agent-session-journal/history-import/`). The CLI stays open
  and the user is asked first if the pane is running something else.
- Resuming a chat's own session id in a terminal is deliberately off:
  `sameIdTerminalResumeEnabled()` returns `false`
  (`structured-provider-session-ownership.ts`). A comment in
  `structured-agent-session-history-adoption.ts` gives the reason: "Codex does not lock threads:
  concurrent writers silently diverge, so host ownership must reject them."
- After a rewind, opening the terminal is refused until another message is sent, because "a terminal
  resume can't cut where the rewind did" (`structured-chat-cli-fork.ts`). §3.1 confirms that.

**B. Terminal-backed chat: one TUI, two views.** The process is always the TUI. The chat view tails
the transcript (`src/main/native-chat/transcript-watch.ts`), and switching views leaves the process
alone. This is the only real toggle, and it applies only to sessions that began in a terminal.

**Status and approvals in terminal mode** come from two channels (`src/main/agent-hooks/README.md`):

1. Hooks installed per agent, posting to a loopback server. These carry the prompt, tool, session id
   and reply.
2. OSC 7501 status sequences in the terminal output, used as a fallback.

Claude's `PermissionRequest` hook can be held open, up to 122 s, so Orca can answer it
(`claude-permission-hook-hold.ts`).

**What is lost or limited in Orca:** the prompt queue, live identity (a fork is a new session), older
history beyond a retention cap, Antigravity tool steps (only words are shown,
`transcript-line-decoders-antigravity.ts`), and SSH and WSL support for structured chat.

**What to take from it:** strict single ownership, waiting for a proven exit, hooks for status with
the transcript for content, and refusing after a rewind. Kiln can improve on the fork: it owns both
the thread and the terminal, so it can hand over the same session.

## 3. Providers

Method: a Python script drove each CLI in a pseudo-terminal and each structured protocol over pipes
or a socket. Sessions were throwaway, in a temporary directory, on small models (Haiku, GPT-5.6
Luna). They used the installed logins, so the sessions landed in the real config folders; all were
deleted afterwards. No existing session was touched.

### 3.1 Claude Code

| Question | Result | |
|---|---|---|
| TUI resumes the session Kiln started | `claude --resume <uuid>`: recalled the word from the chat turn | Verified |
| Kiln resumes after TUI turns | `--resume <uuid>` recalled both; same session id, same file | Verified |
| Kiln's MCP server in the TUI | `--mcp-config` with a bearer header: connected and listed tools | Verified |
| Hooks for one launch only | `--settings '{"hooks":…}'`, nothing written to the user's config | Verified |
| Remote approval | A `PermissionRequest` hook answered `allow` after 4 s while the TUI also showed its prompt; the command ran with no key pressed | Verified |
| Both open, stale process continues | The old process did not see the TUI's turns. The transcript **forked** at the shared parent, and a later resume took the TUI's branch, losing the stale process's turn | Verified |
| `--resume-session-at` with Kiln's old head | The TUI's turns are gone from the conversation | Verified |
| `--resume-session-at` with the TUI's last message | Full history | Verified |
| `--resume-session-at` in the TUI | **Ignored**: an undone turn was back | Verified |

**Why Kiln loses terminal turns today.** Kiln records each turn's last assistant uuid as
`nativeConversationHeadRef` and always reopens Claude at it (`kiln-server/src/effects.rs:960-968`). Its
live process also never rereads the file. So terminal turns are lost both with the session open and
after a reopen. T3 handles the open case: it scans the transcript tail for messages its process did
not emit and restarts the process (`ClaudeAdapterV2.ts:1531`, `:14052`, `:14179`). It does not show
those turns in the thread.

**Details that matter:**

- *Transcripts* are `<config dir>/projects/<cwd slug>/<uuid>.jsonl`. Hook payloads carry
  `transcript_path`, so there is no need to guess it.
- *Which program wrote a row* is recorded: `entrypoint` is `cli` for the TUI and `sdk-ts` for Kiln.
  Every turn has a `promptId`, which hooks report as `prompt_id`.
- *Folder trust.* The TUI asks "Trust this folder?" with **"No, exit"** preselected, and exits on
  Enter. The structured mode never asks, so a new worktree will often hit this. Leave the choice to
  the user.
- *Custom instances:* same binary, environment (`CLAUDE_CONFIG_DIR`) and launch arguments as the
  adapter. *Inferred.*
- *Modes:* pass `--model`, `--effort` and `--permission-mode`. The TUI calls the default mode `manual`.
  Changes made in the TUI appear in hook payloads (`permission_mode`, `model`, `effort`).
- *Ephemeral rows.* The file also holds undocumented bookkeeping rows (`api-request`,
  `data-flow-records`, `session-owner`, …). A reader must ignore unknown types.
- *Not tested:* Esc during a turn. Claude's `Stop` hook is not expected to fire for a user interrupt
  (Orca has a separate interrupt tracker), so the transcript must be watched too.

### 3.2 Codex

Codex's TUI can attach to a running app-server: `codex resume <id> --remote unix://PATH`. The server is
started with `codex app-server --listen unix://PATH`.

| Question | Result | |
|---|---|---|
| TUI opens a thread that another client started | Showed its history | Verified |
| First client sees the TUI's turn | `turn/started`, items, deltas, token usage and `turn/completed`, all live | Verified |
| Approvals | The request reached **both**. The first client accepted, the TUI's prompt cleared and the command ran | Verified |
| TUI sees the first client's turn | Yes, live | Verified |
| TUI quits | The thread stays loaded; the first client carried on | Verified |
| Socket permissions | `0600` | Verified |
| `codex app-server proxy` as a drop-in for stdio | **No**: newline JSON got no answer. The socket speaks WebSocket | Verified |

So Codex needs no handover, transcript reader or hooks, and both sides can be used at once.

**Details that matter:**

- Kiln runs one app-server per instance over stdio, and `--listen` takes one address. The instance
  would move to WebSocket over a Unix socket (`tokio-tungstenite` is already a dependency).
- Kiln ignores root turns it did not start: with no open turn, `CodexSession::on_routed` drops their
  items (`codex/session.rs`, about `:733`). Such a turn has to open a run.
- Kiln answers some approvals by itself, by runtime mode. That still works, and the TUI's prompt
  clears.
- MCP configuration is per thread on the server. The TUI attached without restarting those servers, so
  Kiln's tools should be available to its turns. *Inferred.*
- Anyone at that TUI can open the instance's other threads with `/resume`.
- A plain `codex resume <id>` in another process shares only the file. *Not tested*; Orca's source says
  concurrent writers diverge.
- The TUI opened on an update menu. `-c check_for_update_on_startup=false` avoided it.

### 3.3 Antigravity

| Question | Result | |
|---|---|---|
| CLI opens a conversation Kiln started | **No**: "conversation not found". Kiln, like T3, uses `--app-data-dir antigravity-acp`; the CLI reads `antigravity-cli` and rejects that flag | Verified |
| Same, with ACP on its default folder | `agy --conversation <id>` recalled the word, and ACP then recalled the CLI's | Verified (CLI in print mode) |
| Both open | The stale ACP process reused step numbers 2 and 3, and the CLI's turn was lost on the next resume | Verified |

- Sharing the default folder would work for new threads only, would list Kiln's threads in the user's
  CLI history, and departs from T3.
- The CLI has no per-launch MCP flag, only `agy mcp add`, which writes the user's configuration.
  Kiln's per-thread token cannot go there safely.
- The store is SQLite plus `transcript.jsonl`, which has step types and token counts. Hooks exist but
  live in a global file (`~/.gemini/config/hooks.json`, from Orca's source).

### 3.4 Mistral Vibe

Not verified live: `session/new` answered "Sign in to Mistral to continue", in an isolated `VIBE_HOME`
and in the real one. From `--help`: `vibe --resume <id>` and `--session-id` exist, and `VIBE_HOME`
selects the store. No MCP or hook flag is listed. Repeat the test once signed in.

## 4. Getting CLI turns into the thread

| Approach | Content | Live status and approvals | Checkpoints | Robustness |
|---|---|---|---|---|
| **Shared app-server** (Codex) | Complete, same as chat | Complete, both sides | Exact | High: the protocol Kiln already uses |
| **Hooks + transcript** (Claude) | Text, tools and results, usage; no token streaming | Turn start and end, approvals | Exact: `UserPromptSubmit` runs before the turn | Medium: hooks are documented, the file format is not |
| **Transcript tailing only** | Same | Inferred from rows; no approvals | Approximate | Medium to low |
| **Import on return** | Same | None | One for the whole visit | Medium; simplest |
| **Drive the TUI** (type, scrape) | Same as hooks | Fragile | Exact | Low |
| **Fork, as Orca** | None; a second conversation | None needed | None | High, but not a round trip |

**Fidelity notes for Claude, hooks + transcript:**

- *Tool calls:* transcript rows hold the same `message.content` blocks as stream-json, so they can be
  converted to frames and fed to the existing mapper (`claude/turn.rs`).
- *Subagents:* they have their own transcripts (`agent_transcript_path` in `SubagentStop`). Show the
  subagent item first; import its contents later.
- *Rewind:* a turn's last assistant uuid is in the file, so imported turns can be rewound to like
  others.
- *Still to test:* that `UserPromptSubmit` blocks the turn until its hook returns (`PermissionRequest`
  did), and that the TUI accepts `--session-id` for a brand new thread. Both are *inferred*.
- *Existing importer:* `import/sessions/parse.rs` keeps user and assistant **text only**. It helps with
  Claude's command markup, but is not enough by itself.

**The closest precedent for driving the TUI** is T3 PR
[#25339](https://github.com/pingdotgg/t3code/pull/25339), "Claude sessions can run in the interactive
CLI". It ran Claude's TUI behind the normal adapter using typed prompts, hooks, the transcript and an
API proxy. It took about 4,600 lines, had unresolved findings from review bots, and the author closed
it the same day in favour of another approach. It confirms that hooks plus transcript carry enough,
and that hidden driving is expensive. It solved a different problem: the user never saw the TUI.

## 5. What wire compatibility allows

T3 has no such feature, in our clone or upstream: a search of the contracts, server, web app and docs
found only the stale-process check (§3.1) and the closed PR. So there is no wire shape to follow,
and the state must be expressed with what T3 clients already know.

| T3 concept | Use in terminal mode |
|---|---|
| Runs, items, checkpoints, requests | CLI turns become ordinary ones. Sidebar status, diffs, notifications, Telegram and mobile follow |
| `creationSource` (closed: `web, mobile, mcp, provider, server`) | `provider` for messages typed in the CLI, with `createdBy: "user"`. A new value would break clients |
| Provider session `status` (closed) | `ready` or `running`. No new value |
| `system_notice` item | "Continued in the terminal" and "Returned to chat" |
| `queueHeld` on a queued run | Messages waiting for the terminal. T3 web and mobile show a held queue; mobile offers Resume (`threadExecution.ts:491`) |
| Terminal RPCs keyed by `(threadId, terminalId)` | Mobile, web and linked clients can open the same CLI |
| Kiln's own state | A private field and our own RPC, as with `import.*`. T3 clients never see or need it |

**What each sender gets while Claude's terminal owns the thread:**

| From | Behaviour |
|---|---|
| T3 mobile or web, linked servers | The message is accepted and queued as held, with the notice. **Resume** means "return to chat and send" |
| Kiln desktop | The same, with a "Return to chat and send" button |
| Schedules, MCP (`t3_thread_send`), background wakes | Queued as held; released on return |
| Telegram | Queued, with a reply saying so and a "Return to chat" button |
| Stop from any client | Interrupts the CLI's turn, by sending Esc to our terminal |
| Approval from any client | Answered through the held hook. The terminal prompt works too; the first answer wins |
| Rewind, provider or model switch, archive | Refused with a clear message until the thread returns |

A message must never start a structured turn while the CLI is alive: §3.1 shows that loses work.

**With Codex** none of this is needed. Messages, stops and approvals go to the shared app-server and
appear in the TUI.

**One trap.** `terminal.attach` with `restartIfNotRunning` opens a *shell* under that terminal id once
the CLI has exited. The server must reserve the id and refuse that.

## 6. Recommended design

### 6.1 Ownership

Each thread's native session has one owner, stored on the server:

```
chat ──open──► opening ──CLI ready──► terminal ──return / exit──► returning ──► chat
                  └──── failed ────► chat
```

- The state belongs in the session module planned in #83, not beside it. It adds one ending reason,
  "handed to the terminal" (#98 makes that a small change), and one check in "run a turn" (#96).
- The CLI runs in the server's `TerminalManager` under a reserved id (`agent`), started directly
  rather than through a shell, and recorded by the provider `Supervisor`. `worktrunk_terminal.rs` is a
  precedent for a server-run thread terminal.
- The desktop app starts *local* terminals in its own process (`TerminalTarget::Local`). The agent
  terminal must use the server path that remote threads use. That also gives remote machines and
  mobile the feature at no extra cost.

### 6.2 One provider seam, two sources

Add an optional provider capability that returns a launch (program, arguments, environment) and a
source of `ProviderEvent`s. Everything downstream (pump, mapper, runs, alerts) stays as it is.

- **Claude source.** Hooks signal what happened and the transcript supplies the content.
  - `UserPromptSubmit`: create the run, take the baseline checkpoint, then let the hook return.
  - `PermissionRequest`: open a runtime request and hold the hook. If nobody answers in time, return
    nothing and leave it to the TUI.
  - `Stop`, or an interrupt seen in the transcript: import the turn's rows, advance the head, complete
    the run and capture the checkpoint.
  - The hook endpoint is loopback, with a per-launch token in the environment, not in the arguments.
- **Codex source.** The app-server connection Kiln already has. A root turn it did not start opens a
  run, and `serverRequest/resolved` closes a request that the TUI answered.

If hooks are missing (disabled by policy, say), fall back to importing on return and say so.

### 6.3 Returning to chat (Claude)

1. Wait for the turn to end, or stop it if the user chose that.
2. End the CLI and wait for proof that it exited. Do not go on without it.
3. Import any rows not yet seen, matched by uuid along the **active branch** from Kiln's last head.
   File order is wrong once the file has forked.
4. Set `nativeConversationHeadRef` to the last assistant uuid, add the notice, and release the queue.

If the old head is not on the branch (the user ran `/clear`, `/resume` or rewound in the TUI), or the
session id changed, stop and ask: follow the terminal's conversation, or return to where chat was.

### 6.4 User experience

- **Where:** a "Chat | Terminal" switch in the thread header, plus a command palette entry and
  shortcut. Terminal mode fills the thread pane; the sidebar, Changes and Files panels stay.
- **Per thread first**, with a per-provider default for new threads in a later phase. That default is
  what serves people who mainly work in the terminal.

| Situation | Behaviour |
|---|---|
| Turn running, or a pending approval | "Switch when this turn ends" or "Stop and switch". Never move a live turn |
| Background work running | Refuse, naming it: closing the session would kill it |
| Queued messages | Stay queued and held; the switch says how many |
| Just rewound, no message since | Refuse: "Send a message first." The TUI would bring the undone turns back |
| Thread with no turns yet | Allowed: start the CLI with `--session-id` |
| CLI exits normally | Return to chat automatically |
| CLI crashes, or exits before it starts (trust refused) | Keep its last output, import what was written, offer "Reopen" and "Return to chat" |
| Kiln restarts | The CLI ends with the server. Import what was written, stay in terminal mode and offer "Reopen" |
| Remote machine | The same, since the CLI runs beside the thread's server. Older servers and T3 servers do not offer the switch |
| Unsent text in the TUI | Lost on return. Warn whenever the return comes from another client |

### 6.5 Alternatives not chosen

- **Fork, as Orca does.** Safe and small, but gives two conversations and no way back. Useful as a
  separate "Open a copy in terminal" action.
- **Terminal-backed threads driven by typing.** Full control from any client, but it depends on the
  TUI's screen and keys (PR #25339).
- **Import on return only.** The first phase of this design, but weak as an end point: the sidebar and
  phone show nothing while the agent works.
- **Relying on OSC 7501.** Good for a status dot, but has no prompt, reply or session id.

## 7. Phases

Each phase can ship by itself. Phases 1 to 3 build on #95, #96 and #98.

0. **Stop losing terminal turns (Claude).** Before a turn, compare the transcript's active branch with
   Kiln's head. If a terminal added turns, resume from the new head and add a notice. No interface
   work. It is useful alone and is the core of phase 1.
1. **Claude round trip, smallest useful version.** Idle threads only, desktop only. Open the CLI in the
   agent terminal with Kiln's MCP server, hold all messages, and import the turns as runs with their
   tool calls on return or exit. One checkpoint covers the visit. The thread shows a notice while it is
   away, not live status.
2. **Claude live.** Hooks: runs, checkpoints and alerts per turn, remote approvals and Stop, Resume from
   mobile, Telegram wording and button.
3. **Codex shared.** App-server over a Unix socket, runs for turns the TUI starts, and requests answered
   on either side. Offered only when `codex resume --help` lists `--remote`.
4. **Terminal first.** A default per provider, new threads that open in the terminal, and reopening
   after a restart.
5. **Others.** Vibe after a signed-in test. Antigravity only if Matthew accepts the shared folder and
   Google adds per-launch MCP configuration.

**Tests.** Record hook payloads and transcripts from throwaway sessions as fixtures, including a forked
file, an interrupt, `/clear` and `/compact`. Extend the fake provider with a terminal source. Add an
oracle check that a real T3 client decodes a thread with terminal runs and a held queue.

## 8. Risks

| Risk | Mitigation |
|---|---|
| Two writers lose turns silently | One owner on the server, proven exit before any handover, phase 0's check before every turn |
| The user runs `claude --resume` elsewhere | Phase 0 detects it afterwards; it cannot be prevented |
| Claude changes its transcript format | Unknown rows ignored; if parsing fails, keep the session and the head, import text only, and say so |
| Claude changes or blocks hooks | Fall back to import on return |
| Codex's `--remote` and `--listen` change (the app-server is marked experimental) | Feature check, and keep the stdio path |
| Moving Codex to a socket affects every Codex thread | Its own change, tested before the terminal feature uses it |
| Kiln's per-thread MCP token is visible in the CLI's process arguments | Already true today for `--mcp-config`; a `0600` file would fix both |
| `T3CODE_THREAD_ID` and tokens reach a shell the user controls | Same access the agent has now; revoke the token on return |

## 9. Decisions for Matthew

1. **Which provider first?** Recommended: Claude, as planned above. Codex gives the better experience
   sooner if you use it more, at the cost of changing how every Codex thread connects.
2. **When a message arrives from your phone while the CLI is idle:** hold it until you tap Resume
   (recommended, since taking over would discard text typed in the TUI), or take the thread back
   automatically?
3. **Ship phase 0 now**, separately from the feature? Recommended: yes.
4. **Wait for #95, #96 and #98?** Recommended: yes for phase 1. Phase 0 does not need them.
5. **Also offer "Open a copy in terminal"?** Recommended: not at first.
6. **Antigravity:** keep T3's separate store, leaving terminal mode unavailable (recommended), or move
   new threads to the CLI's store?
