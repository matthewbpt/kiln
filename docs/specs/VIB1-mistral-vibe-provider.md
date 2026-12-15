# VIB1: Mistral Vibe as a provider

Status: implemented 2026-12-15 (see *As built* at the end). Written 2026-12-15 against T3 Code `1068d8a6`. Crates: `kiln-providers`,
`kiln-server`, `kiln-app`. Kiln-only: T3 has no Vibe driver, but nothing new is invented on the wire
(`ProviderDriverKind` is an open slug in T3's contracts, `packages/contracts/src/providerInstance.ts:17`).

Starting point: the spike on [PR #4](https://github.com/matthewbpt/kiln/pull/4), branch
`feat/vibe-provider-skeleton` (4 commits, merges into `main` cleanly as of 2026-12-15). Its last commit
(`e41d835`) settled every SPIKE against a live `vibe-acp` 3.2.3 and its findings are written up in the
PR's `docs/reference/providers.md` §4b. Read that section first; this spec does not repeat it.

## Problem Statement

I use Mistral Vibe as a coding agent alongside Claude and Codex, and Kiln can't drive it. I want to
pick Vibe in the model picker, run threads with it in my projects and worktrees like any other
provider, approve its commands, stop it, resume its threads after a restart, and let it use Kiln's
orchestration tools (T3 MCP) like the other agents can.

What exists:

- A generic ACP adapter (`kiln-providers/src/acp`) with Antigravity as its one flavour, replay tests
  over recorded transcripts (`acp::replay`), and a recorder example (`examples/acp_record.rs`).
- PR #4: a `vibe` flavour (`kiln-providers/src/vibe/{mod,policy}.rs`), the `"vibe"` driver kind, a
  `provider_settings::DRIVERS` entry (binary `vibe-acp`, `homePath` → `VIBE_HOME`, off by default),
  a `real_drivers` arm, three recorded fixtures (`simple`, `tool_permission`, `cancel`) with
  `tests/vibe_replay.rs`, the recorder generalised to `<provider> <scenario>`, and providers.md §4b.

What's missing:

- The PR is not on `main`, and parts of it still read as a skeleton (module docs mention SPIKEs, the
  PLAN row says `wip`/spike).
- The fallback model list is a guess (`mistral-large-4`) that doesn't match the id vibe-acp actually
  reports (`mistral-large-4-0`).
- The desktop app does not know Vibe: `ProviderKind` (`kiln-app/src/model/types.rs`) has three
  variants and `from_instance` falls back to Codex, so a Vibe instance would show Codex's name and
  icon. `model/providers.rs` `DRIVERS` (Add-provider list) and `runtime_fields` omit it, and the
  model picker has no Vibe icon.
- Nobody has checked a real T3 client against a server that reports a `driver: "vibe"` provider.
- Model-generated thread titles (`text_generation`) don't cover Vibe. That is fine: it falls through
  to "This provider cannot generate text."

## Solution

Land PR #4's flavour on `main` and finish it as a first-class, opt-in provider. Enabled in Settings →
Providers, Vibe shows up in the model picker with its own name, icon and the models the
installed `vibe-acp` reports for the signed-in account. Threads run over the ACP adapter: replies
stream, commands ask for approval in Approval-required mode, Stop cancels, runtime-mode and model
changes apply live, resume replays history via `session/load`, and the thread's T3 MCP server is
handed to `session/new` over HTTP so Vibe gets orchestration tools. Sign-in stays the user's job
(`vibe` CLI or `MISTRAL_API_KEY`); Kiln never authenticates on its behalf.

## User Stories

1. As a Vibe user, I want to enable Vibe in Settings → Providers, so that Kiln can run it.
2. As a user who doesn't use Vibe, I want it off by default, so that nothing changes for me.
3. As a user, I want Kiln to find `vibe-acp` on my PATH, or use a binary path I set, so that a custom install works.
4. As a user, I want to set a Vibe home directory (`VIBE_HOME`), so that I can keep separate configs or accounts.
5. As a user, I want a clear status when `vibe-acp` is missing or too old (< 3.0.0), so that I know what to fix.
6. As a user, I want Vibe shown with its own name and icon in the picker, sidebar and settings, never as Codex.
7. As a user, I want the picker to list the models my Vibe install reports, so that I only choose models I can use.
8. As a user, I want a sensible default before the probe answers, so that the picker isn't empty.
9. As a user, I want a model I pick to be applied to the session, and an unavailable one to fail with a clear message.
10. As a user, I want to switch model mid-thread, so that I can try another model without a new thread.
11. As a user, I want the reply to stream into the conversation, so that I can follow along.
12. As a user in Approval-required mode, I want Vibe's commands to ask me first, and my answer (approve or decline) to reach Vibe.
13. As a user in Full-access mode, I want Vibe to run without asking (its `auto-approve` policy).
14. As a user in Auto-accept-edits mode, I want file edits accepted and commands still asked about.
15. As a user, I want changing the runtime mode mid-thread to change Vibe's approval policy live.
16. As a user, I want Stop to cancel Vibe's turn and mark it interrupted.
17. As a user, I want Vibe threads to resume after a Kiln restart with their history.
18. As a user, I want Vibe to see Kiln's orchestration tools (T3 MCP), so that it can launch threads, delegate and read other threads like other agents.
19. As a user whose account can't serve a model, I want Vibe's error (e.g. "requires a plan upgrade") shown, not a hang.
20. As a user of the T3 mobile app or T3 web client connected to Kiln, I want Vibe threads and the provider list to keep working (shown generically if T3 doesn't know Vibe), so that enabling Vibe never breaks my other clients.
21. As a screen-reader user, I want Vibe's entries in the picker and in Add provider to have accessible names.

## Implementation Decisions

**Start from PR #4.** Merge (or cherry-pick) `feat/vibe-provider-skeleton` onto the implementation
branch off current `main`; keep its authorship. Then:

- Remove skeleton wording: module docs in `vibe/mod.rs` and `policy.rs` describe settled behaviour,
  not SPIKEs; the `driver_kind::VIBE` comment states what the oracle check found.
- Keep the flavour's decisions as the spike settled them (providers.md §4b): no `authenticate`;
  `ResumeMethod::Load`; MCP via `session/new.mcpServers` `type: http` with `supports_mcp_tools` on;
  modes via the `mode` select config option (`session/set_config_option`), falling back to the
  agent's default when the wanted policy isn't offered (`smart-approve` can be missing at open);
  models only via the `model` select config option, error on unlisted ids; no system prompt in
  `_meta` (instructions ride in the first prompt); generic ACP permission table.

**`kiln-providers`**

- `VibeDriver::create` must honour everything the server puts in `InstanceConfig` (binary path, env
  incl. `VIBE_HOME` from `homePath`, attachments dir if the Antigravity driver passes one). Mirror
  `AntigravityDriver::create` exactly; no Vibe-only plumbing in the server.
- Model probe (`VibeInstance::list_models`) opens a throwaway session with no MCP and reads the
  `model` config option. Make sure `session.models()` for ACP actually derives models from a
  `model` select config option when `models.availableModels` is absent; if the generic adapter
  doesn't, add that to the ACP base (it's ACP-standard, not Vibe-specific), with a unit test.
- Thinking levels: the handshake also reports a `thinking` select option (`category:
  "thought_level"`, values low/medium/high) and each model option carries
  `_meta.thinking_levels`. If the ACP base already maps a `thought_level` option onto a model
  option descriptor (as Codex/Claude reasoning effort), wire Vibe through it; otherwise defer it and
  note it in *Out of Scope* below — don't build new option machinery for this ticket.
- Text generation stays unsupported for Vibe (falls through to the existing error).

**`kiln-server`**

- `provider_settings::DRIVERS` entry and default-off as in PR #4.
- `real_drivers` fallback model: `mistral-large-4-0` "Mistral Large 4" (the id vibe-acp reports),
  replacing the guessed `mistral-large-4`. The probe's list replaces it once it answers.

**`kiln-app`**

- `ProviderKind::Vibe` (`model/types.rs`): `ALL`, `default_instance_id` `"vibe"`, `label`
  `"Vibe"`, `from_instance` matches ids containing `vibe` or `mistral`, demo `models`
  `["mistral-large-4-0"]`.
- `model/providers.rs`: `DRIVERS` gains `("vibe", "Vibe")`; `runtime_fields("vibe")` = binary path
  (description "Custom vibe-acp executable. Leave empty to select automatically.") — check what
  Settings already offers for `homePath` on other drivers and give Vibe the same.
- Model picker icon: a Vibe/Mistral mark as a committed SVG asset next to the others
  (`assets.rs`), rendered like Antigravity's (`img`, keeps its colours) if multi-colour or tinted
  like Codex's if monochrome. If no suitable mark can be obtained, use `Glyph::Bot` and note it.
- Anywhere else that matches exhaustively on `ProviderKind` gets a Vibe arm (compiler will list
  them). `UsageProviderKind` (usage page) is out of scope — Vibe has no usage transcripts reader.

**Wire compatibility (must check, not assume)**

Run the compatibility oracle (CLAUDE.md): a real T3 server/client against a Kiln server with Vibe
enabled. Confirm that (a) a T3 client (web UI of `t3 serve`, connected to our server, or the
mobile app if available) loads the provider list and threads with a `driver: "vibe"` provider
without errors, and (b) our client connected to a real T3 server is unaffected. Record the result
in providers.md §4b and the `driver_kind::VIBE` doc comment. If a T3 client breaks on an unknown
driver kind, stop and report rather than inventing a workaround.

**Docs**

- providers.md: keep §4b from the PR; add the oracle result and anything learned while finishing.
- `docs/PLAN.md`: VIB1 row → `wip` while working; on finishing move it to `docs/DONE.md` per
  convention, with an *As built* section at the end of this spec.

## Testing Decisions

Test external behaviour at existing seams; no new seams expected.

- **Replay tests** (`tests/vibe_replay.rs`, PR #4): keep and extend. Must cover: a prompt streams
  the reply; a command asks in Approval-required mode and approve → `allow_once`, decline →
  `reject_once`; Full-access writes `mode` = `auto-approve`; Auto falls back to the default when
  `smart-approve` is absent; Stop sends `session/cancel` and the turn is interrupted. Add: a
  model switch writes the `model` config option; resume sends `session/load`; the thread's MCP
  server appears in `session/new.mcpServers` as `type: http` with the Authorization header.
  Prefer re-recording with `acp_record` (`vibe` provider, isolated `VIBE_HOME`, scratch dir) over
  hand-editing transcripts when a new one is needed; `vibe-acp` 3.2.3 is installed at
  `~/.local/bin/vibe-acp` and signed in.
- **Probe**: a replay test that `list_models` returns the models in the `model` config option.
- **Unit tests** in `vibe/` (version gate, launch env, model resolution, policy mapping) as in PR #4.
- **Server**: the provider-settings tests cover `vibe` default-off and `homePath` → `VIBE_HOME`
  (follow the existing tests for Antigravity in `provider_settings.rs`).
- **App**: `ProviderKind::from_instance("vibe")`/`("vibe_work")` → Vibe; `DRIVERS` lists Vibe.
  Accessibility check per CLAUDE.md for the picker's Vibe entry and Add-provider entry
  (`agent-desktop`, isolated Kiln instance).
- **Live smoke** (manual, not CI): one real Vibe thread in a scratch project through an isolated
  Kiln (`KILN_HOME=$(mktemp -d)`, port ≠ 3773): reply streams, approval round-trip, the agent can
  call a T3 MCP tool (e.g. list threads). Report what you ran.

## Out of Scope

- Native (non-ACP) Vibe adapter.
- Usage page / token accounting for Vibe.
- Text generation (thread titles) via Vibe.
- Kiln-driven sign-in (`browser-auth`): the user signs in with `vibe` or sets `MISTRAL_API_KEY`.
- Rewind for ACP threads (already deferred as F4).
- Importing existing Vibe CLI sessions (IMP2 covers Claude/Codex only).

## Further Notes

- `-31202 model_requires_upgrade` is the expected error when the account can't use the default
  model; the live smoke may need picking another model the account lists.
- `echo` is allowlisted in Vibe's `ask` mode; use another command to trigger a permission request.
- Never point recordings or the smoke test at the user's real `~/.vibe` session list: use an
  isolated `VIBE_HOME` (sign-in tokens live in the OS keyring and are shared).

## As built (2026-12-15)

Branch `kiln/vib1-mistral-vibe`: PR #4 merged as is, then finished.

- **Late model catalog (new finding).** vibe-acp's `model` option lists only the account's
  unlocked models. On a cold `VIBE_HOME`, `session/new` answers with a placeholder
  (`mistral-large-4-0`), and the real list arrives about 0.3 s later in `config_option_update`s.
  Those updates can also switch the active model and add `smart-approve`. To handle this:
  - The ACP base now keeps the session's models current from every reported options list
    (generic, `acp/session.rs` `replace_config_options`).
  - `VibeInstance::list_models` waits 1 s (`PROBE_SETTLE`) before reading the models, on
    every probe.

  Known limits:
  - A thread opened in a cold home's first ~0.3 s still resolves its model against the
    placeholder.
  - Every model shows the active model's thinking levels; per-model
    `_meta.thinking_levels` is ignored.
- **Thinking levels** needed no new code. The base already turns the `thought_level` option
  (`thinking`) into a model option descriptor; the probe test checks it.
- **Tests:**
  - Recorded live with `acp_record`, which gained the vibe `probe` and `resume` scenarios:
    `probe.ndjson` (cold home) and `resume.ndjson` (`session/load` after an unrecorded
    seed session).
  - Derived from `simple`, because the account has a single unlocked model, so a live
    switch can't be recorded: the model-switch test (model write before the mode write) and
    the MCP-over-HTTP test.
  - A mid-thread switch reopens the session with the new selection (the server's path), so it
    goes through the same open-time code these tests cover; no live-session switch test was
    added.
  - Also added: an unlisted-model error test, a server settings test (default off,
    `homePath` → `VIBE_HOME`), and app tests (`from_instance`, `DRIVERS` / `runtime_fields`).
- **App.** The Add provider form offers *Binary path* and *VIBE_HOME path*. The icon is Simple
  Icons' `mistralai.svg` (CC0, noted in `assets/model-picker/LICENSES.md`). It is
  monochrome, so it is tinted Mistral orange (`#fa520f`) the way Claude's mark is, instead of
  using the theme foreground like Codex's. The picker and Add-provider entries take their
  accessible names ("Vibe") from the existing shared code.
- **Oracle and live smoke** (one run, providers.md §4b.2): an isolated Kiln (port 3792) with
  Vibe enabled, added to an isolated `t3 serve` v0.1.14 web client.
  - T3 lists the provider as `vibe` (slug, "VI" monogram, "not available in this build") and
    nothing errors.
  - From T3's client a Vibe thread:
    - streamed its reply;
    - called `t3_thread_list` over the injected MCP server;
    - had both that call and a shell command approved;
    - stopped (*Run interrupted*);
    - resumed the same Vibe session after a Kiln restart.
  - `kiln-client` `real_t3 --ignored` passes against a real T3 server.
- **Not verified:** the `agent-desktop` accessibility check. macOS denied the Accessibility
  permission.
