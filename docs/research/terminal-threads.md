# Terminal threads: running a thread in the provider's CLI

Research and design, 2026-12-24. Nothing here is implemented.

The first draft recommended moving an existing thread between chat and the CLI. Matthew chose a smaller
start: **pick Chat or Terminal when a thread starts**, keep the features around it working, and refuse
messages from outside the terminal for now. Switching is kept as a later option (§9).

**Evidence labels.** *Verified*: seen in a live run or read in source at the commit named. *Inferred*:
follows from what was verified, but not itself tested.

| Source | Version |
|---|---|
| Orca (`stablyai/orca`, MIT) | `edb9aa17` (2026-12-24), read only, never built or run |
| T3 Code clone | `1068d8a6` (2026-11-28) |
| T3 Code upstream | `6fbb2164` (2026-12-24) |
| Installed CLIs | `claude` 2.1.358, `codex` 0.177.4, `agy` 1.6.2, `vibe` 3.2.3 |

## 1. Summary

**Recommendation.** A thread gets a *surface*, Chat or Terminal, chosen when it starts and then fixed. A
Terminal thread runs the provider's own CLI in a terminal on the Kiln server. Hooks report what the CLI
does, and the server records it as ordinary T3 runs, so the features around the thread keep working.
Claude Code comes first, Codex second.

Compared with switching, this drops the riskiest part: one session never has two writers under Kiln's
control, and there is no handover, proven exit or resume point to get right.

| Provider | Terminal threads | Why |
|---|---|---|
| **Claude Code** | Yes, first | The signals it needs were verified: hooks set for one launch, plus the transcript for interrupts |
| **Codex** | Yes, second | Best result (both sides live), but changes how every Codex thread connects |
| **Antigravity** | Not yet | No per-launch MCP or hook configuration found |
| **Mistral Vibe** | Unknown | Signed out here; no hook or MCP flag in `--help` |

**A separate hazard exists today** in Chat threads: if someone runs `claude --resume` on a Kiln thread's
session, Kiln's next turn drops those terminal turns without a word (§3.1). Fixing it is part of this spec, as its own piece (§8).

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
| New session in the TUI with an id we choose | `--session-id <uuid>` worked; every hook carried that id | Verified |
| Baseline before the turn | A `UserPromptSubmit` hook held for 5 s delayed the turn until it answered | Verified |
| Esc during a tool call | **No hook fires.** The transcript gets a `[Request interrupted by user for tool use]` row | Verified |
| Claude's own subagents | `SubagentStart` and `SubagentStop`, and tool hooks marked with `agent_id` (§5) | Verified |
| Automatic follow-up after a background subagent | Fires `UserPromptSubmit` like a typed prompt; the transcript marks it `origin.kind: task-notification` | Verified |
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

## 4. Getting CLI activity into the thread

| Approach | Content | Live status and approvals | Checkpoints | Robustness |
|---|---|---|---|---|
| **Hooks** (Claude, chosen) | Prompts, tool calls and results, final replies, subagents | Yes | Exact | Good: hooks are documented |
| **Shared app-server** (Codex, chosen) | Complete, same as chat | Complete, both sides | Exact | Good: the protocol Kiln already uses |
| **Transcript as the main source** | Also thinking and text between tools | Inferred; no approvals | Approximate | Lower: undocumented format |
| **Type into the TUI and scrape it** | As hooks | Fragile | Exact | Low |

Hooks alone nearly suffice for Claude. In the test runs they carried `prompt`, `tool_name`,
`tool_input`, `tool_response`, `last_assistant_message`, `model`, `permission_mode` and
`background_tasks`. The transcript is needed for one thing: noticing an interrupt.

**What the recorded conversation lacks** compared with a Chat thread: streaming, thinking, and text the
agent writes between tool calls. The terminal itself shows all of it. Token usage per turn is also not in
the hooks seen.

**Precedent.** T3 PR [#25339](https://github.com/pingdotgg/t3code/pull/25339) ran Claude's TUI hidden behind
the normal chat, using typed prompts, hooks, the transcript and an API proxy. It took about 4,600 lines
and its author closed it the same day in favour of another approach. Terminal threads avoid its costly
half, because the user drives the TUI.

## 5. What keeps working

For a Claude Terminal thread:

| Feature | How | Phase |
|---|---|---|
| Worktree, branch, Files, current changes | Do not depend on the conversation | 1 |
| Kiln's MCP tools | `--mcp-config` at launch (verified) | 1 |
| Sidebar status, notifications, Telegram alerts | Runs recorded from hooks | 1 |
| Per-turn diffs and checkpoints | Baseline in `UserPromptSubmit`, capture at the end of the turn | 1 |
| Conversation on mobile and web | The same runs; replies appear when finished | 1 |
| Pull request links | Follow the thread and branch as today. *Inferred* | 1 |
| **Subagents list** | See below | 1 |
| Using the CLI from mobile, or on a remote machine | The terminal lives on the thread's server | 1 |
| Approving from a phone or Telegram | `PermissionRequest` hook held open (verified) | 2 |
| Stop from elsewhere | Send Esc to the terminal. *Inferred* | 2 |
| Messages from outside the terminal | Refused | later |
| Rewind, model or provider switch from Kiln | Refused; use the CLI's own commands | later |

### Subagents

**Claude's own subagents: yes, the list keeps working.** A test launched one from the TUI:

- `PreToolUse` for `Agent` gives the description, prompt and type. `SubagentStart` gives its `agent_id`, and
  the tool's response links that id to the launch.
- Its tool calls arrive as hooks carrying its `agent_id`, so its read-only child thread can show them live.
- `SubagentStop` gives its final reply.

That fills everything the existing `NativeSubagent` report needs, so the list, the cards and the child
threads need no changes. Child threads lack thinking and in-between text, like the parent.

Details for the implementer, all seen in the test:

- Claude also fires `SubagentStop` for hidden helpers of its own, with an empty `agent_type` and no
  `SubagentStart`. Ignore any id that never started.
- `SubagentStop` still lists the stopping subagent as running in `background_tasks`.
- The subagent ran in the background even when asked for the foreground, so the parent's turn ended first.
  Keep the thread in Working from `Stop`'s `background_tasks`, as Chat threads do.
- Claude then starts a turn by itself. Record it as a provider wake, not as something the user typed.
- Nested subagents should be linked by the launching hook's own `agent_id`. *Not tested.*

**Tasks delegated through Kiln's MCP tools** (`delegate_task`) are Kiln threads, so they appear in the list
too. But when one finishes, Kiln normally wakes the parent **with a message**, which a Terminal thread
refuses. The agent has to collect the result itself, with `t3_thread_wait` or `task_status`. Tell it so in
the appended system prompt, and settle the delivery instead of retrying it.

**Codex** subagents would arrive over the shared app-server exactly as they do now. *Inferred.*

## 6. What T3 clients see

T3 has nothing similar, in our clone or upstream: a search of the contracts, server, web app and docs
found only the stale-process check (§3.1) and the closed PR. The state must use what T3 already knows.

- Runs, items, requests, subagents and checkpoints are ordinary ones.
- A prompt typed in the CLI has `createdBy: "user"` and `creationSource: "provider"`. That list is closed
  (`web, mobile, mcp, provider, server`), so a new value would break clients.
- The surface is Kiln's own state, read through a Kiln RPC. T3 clients never need it, but they will show a
  normal composer, so a refusal must explain itself.
- T3 clients can open the thread's terminal, since terminals are keyed by `(threadId, terminalId)`.
- **Trap:** `terminal.attach` with `restartIfNotRunning` would open a plain shell under that id once the CLI
  has exited. Reserve the id and refuse that.

### Refusing messages

The server refuses them, in `message.dispatch`, so every route is covered. There is a precedent: messages
to a provider's own subagent thread are rejected there (`Rejection::SubagentReadOnly`,
`kiln-domain/src/decide/message.rs`). Nothing is queued.

> This thread runs in the terminal. Open its terminal to reply.

| Sender | Result |
|---|---|
| T3 mobile and web, linked servers | The command fails with that text |
| Kiln desktop | No composer; the terminal takes its place |
| Telegram | The bot replies with that text |
| `t3_thread_send` from another agent | A tool error with that text |
| Scheduled tasks | Cannot target a Terminal thread; an existing one records a failed run |
| Usage-limit auto-resume, delegated results | Not sent |

Only prompts reported by the CLI's own hooks may create runs.

## 7. Design

### Starting and running

- The new-thread composer has a **Chat | Terminal** choice, shown when the provider supports it. The first
  message is optional and is passed as the CLI's initial prompt.
- The CLI runs in the server's `TerminalManager` under a reserved id (`agent`), started directly rather than
  through a shell, and recorded by the provider `Supervisor`. `worktrunk_terminal.rs` is a precedent for a
  server-run thread terminal.
- The desktop app runs *local* terminals in its own process (`TerminalTarget::Local`). The agent terminal must
  use the server path that remote threads use, which also covers remote machines and mobile.
- `create_threads`, `delegate_task` and `t3_thread_launch` offer no surface choice and always start Chat threads.
- Claude is launched with the instance's binary, environment and arguments, plus `--session-id`, `--model`,
  `--effort`, `--permission-mode`, `--mcp-config`, `--append-system-prompt` and `--settings` for the hooks.

### Recording

A Terminal thread has its own event source that emits the `ProviderEvent`s adapters emit today, so the
mapper, runs and alerts stay as they are.

| Signal | Action |
|---|---|
| `UserPromptSubmit` | Create the run, take the baseline checkpoint, then answer the hook |
| `PreToolUse`, `PostToolUse` | Start and finish a tool item, in the subagent's thread if there is an `agent_id` |
| `PermissionRequest` | Phase 1: mark the thread as waiting. Phase 2: hold the hook for a remote answer |
| `Stop` | Record the reply, finish the run, capture the checkpoint |
| Interrupt row in the transcript | Finish the run as interrupted |
| `SessionEnd`, or the process exits | Finish any open run and mark the session stopped |

Hooks post to a loopback endpoint with a token made for that launch. **They must never block the CLI:** if
Kiln is slow or gone, the hook gives up and the CLI carries on.

### Exits and special cases

| Situation | Behaviour |
|---|---|
| CLI exits | The thread stays, showing its last output and a **Resume** button (`claude --resume <id>`) |
| Kiln restarts | The CLI ends with the server and **reopens by itself** when the server starts (below) |
| Folder trust prompt | The user answers it in the terminal. Its preselected answer is "No, exit", so explain that exit |
| `/clear` or `/resume` inside the CLI | The session id changes. Follow the new id, so Resume continues what the user last saw, and add a notice |
| Hooks disabled by policy | The CLI works but Kiln sees nothing. Say so if no hook arrives after a prompt |
| Archive or delete | Ends the CLI, after confirmation if it is working |

### Reopening after a restart

- The server stores whether each Terminal thread's CLI is *meant* to be running. A Kiln shutdown or crash
  leaves that set; the user exiting the CLI, or archiving the thread, clears it.
- On startup, after recovery has marked open runs as interrupted and leftover provider processes are gone,
  the server starts `claude --resume <id>` for each such thread, a few at a time. No client needs to be
  open. Each launch gets new hook and MCP tokens.
- A thread with no prompt yet has no saved session to resume, so it starts again with `--session-id`.
- A turn that was cut off is **not** continued: the CLI reopens at its prompt, with a notice in the thread.
  Restarting work by itself could repeat a half-finished command. *How the TUI presents a session killed
  mid-turn is not tested.*
- If the CLI exits straight away (trust refused, session gone, signed out), do not retry. Show its output
  and **Resume**.

## 8. Phases

Each item is meant to become one or more subtickets.

0. **Stop losing terminal turns in Chat threads (Claude).** Before a turn, compare the transcript's active
   branch with Kiln's last known message. If a terminal added turns, continue from the newest one and add
   a notice. Independent of the rest.
1. **Claude Terminal threads.** The choice at start, the server-run terminal, MCP tools, runs from hooks,
   status, alerts, checkpoints, subagents, refused messages, Resume, reopening after a restart.
2. **Approvals and Stop** from other devices.
3. **Codex Terminal threads.** The app-server moves to a Unix socket (its own change, tested first), and the
   TUI attaches with `--remote`. Root turns Kiln did not start open runs. Outside messages could be allowed
   here, since they reach the same conversation.
4. **A default per provider** for new threads.

**Dependencies.** Phase 1 does not need #83: a Terminal thread never has a live structured session. It does
have to make sure none is ever opened for one.

**Tests.** Record hook payloads from throwaway sessions as fixtures: a plain turn, tools, a background
subagent with its follow-up turn, an interrupt, `/clear`, `/compact`. Replay them against an in-crate
orchestrator. Check that a real T3 client decodes such a thread and shows the refusal.

## 9. Later: switching an existing thread

Possible for Claude and Codex, using §3. For Claude it needs:

1. One owner per session on the server (#83, #95 to #98), and proof that one side has exited before the
   other starts.
2. The turns since the last switch, followed along the transcript's **active branch**. File order is wrong
   once a file has forked.
3. The resume point (`nativeConversationHeadRef`) moved to the last terminal message.
4. A refusal right after a rewind, because the TUI brings undone turns back.

Terminal threads already record their turns, so Terminal to Chat would be the easier direction.

## 10. Risks

| Risk | Mitigation |
|---|---|
| A hook is missed, leaving a thread stuck in Working | End runs on process exit, on the next prompt, and on the interrupt row |
| Claude changes its hooks | Ignore unknown fields; recorded fixtures; the terminal itself keeps working |
| The interrupt row changes | Only the interrupted status is late; the next prompt or exit ends the run |
| The refusal confuses someone on T3 mobile | Text that names the terminal; add sending later if it hurts |
| The user resumes the session in another terminal | Those turns bypass Kiln. It cannot be prevented |
| Tokens are visible in the process arguments | Already so today for `--mcp-config`; use `0600` files for both |
| Moving Codex to a socket affects every Codex thread | Do it as a separate change and keep stdio as a fallback |

## 11. Decisions

Made by Matthew:

1. The surface is chosen when a thread starts.
2. Messages from outside the terminal are refused for now.
3. The fix for lost terminal turns in Chat threads stays in this spec and becomes a subticket.
4. Agents cannot start Terminal threads through Kiln's MCP tools. Nobody would be at the terminal, and the
   agent could not send follow-ups.
5. The CLI reopens by itself after Kiln restarts.
