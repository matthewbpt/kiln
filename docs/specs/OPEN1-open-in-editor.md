# OPEN1: Open the worktree or checkout in VS Code or Zed

Status: ready-for-agent. Written 2026-12-10 against T3 Code `afdba59e`.

## Problem Statement

I read and review what agents do in Kiln, but I edit in VS Code or Zed. To get there I have to read
the worktree path off the thread header and open it by hand. Worktrees live in long generated paths,
and for a thread on another machine I also have to work out the SSH host and build the remote
connection myself.

## Solution

The thread header gets an **Open in editor** split button. The main part opens the thread's folder
(its worktree, else its project's checkout) in my preferred editor, in a new window. The chevron
lists the editors available (VS Code, VS Code Insiders, Zed); choosing one makes it preferred.
`⌘O` / `Ctrl+O` does the same as the main part.

For a thread on another machine, the editor still opens on the computer I'm sitting at, connected
to that machine over SSH. If Kiln knows no SSH route to the machine, the button says so.

Kiln's server also implements T3's side of this (editor detection, `shell.openInEditor`, advertised
SSH targets), so T3 clients connected to a Kiln environment get their own "Open" button working.

## What Kiln has and what is missing

Has:

- `ServerConfig.availableEditors` on the wire, but the server always sends `[]`
  (`protocol.md` lists it as such).
- `shell.openInEditor` listed in `rpc-catalogue.md`, but no handler and no wire types.
- The folder rule the Files list already uses: the thread's worktree, else its project's
  workspace root.
- Local versus remote environments in the app (local means the embedded or attached server of this
  computer).
- A client that replaces its config on every `snapshot` event, which is how T3 delivers late
  discovery results to clients that don't opt in to deltas.
- Login-shell `PATH` repair at startup in both `kiln` and `kiln-server` (MAC1).
- A header with a split-button precedent (git actions), per-client preferences saved to disk, a
  command palette and a keymap.

Missing: editor detection and launching, the `shell.openInEditor` handler, `remoteOpenTargets`,
the remote URL builder, the button, the preference and the shortcut. Kiln has no SSH connection
profiles (T3's desktop does); `~/.ssh` is only read for machine discovery.

## User Stories

1. As a Kiln user, I want a button in the thread header that opens the thread's worktree in my editor, so that I can start editing in one click.
2. As a Kiln user, I want a thread without a worktree to open its project's checkout, so that the button always means "where this thread works".
3. As a Kiln user, I want to choose between VS Code and Zed from a menu beside the button, so that I can use either.
4. As a Kiln user, I want my last choice remembered across restarts, so that I don't pick it every time.
5. As a Kiln user, I want the button to name the editor it will open, so that I know what a click does.
6. As a Kiln user, I want only installed editors listed, so that I'm never offered one that fails.
7. As a Kiln user, I want editors found even when I never installed their shell command, so that a normal drag-to-Applications install works.
8. As a Kiln user who launched Kiln from the Dock or a desktop launcher, I want editors found despite the GUI's minimal `PATH`, so that it behaves as it does from a terminal.
9. As a Linux user, I want Zed found when my distribution calls it `zeditor`, so that it appears.
10. As a Linux user with ZFS, I want OpenZFS's `zed` daemon not mistaken for the Zed editor, so that clicking doesn't run the wrong program.
11. As a VS Code Insiders user, I want it offered separately from VS Code, so that I open the one I mean.
12. As a Kiln user with no supported editor, I want the menu to say none was found, so that I know why nothing opens.
13. As a Kiln user who installs an editor while Kiln runs, I want it to appear within about a minute on the next connection or app start, so that I needn't hunt for a refresh.
14. As a Kiln user, I want the folder opened in a new window, so that my current editor window isn't replaced.
15. As a Kiln user, I want a shortcut (`⌘O` / `Ctrl+O`) to open the preferred editor, so that I needn't reach for the mouse.
16. As a Linux user, I want `Ctrl+O` to reach the terminal when it is focused, so that terminal programs keep working.
17. As a Kiln user, I want the action in the command palette, so that I can find it by name.
18. As a Kiln user, I want a clear message when the editor fails to launch, so that I can fix my install.
19. As a Kiln user, I want a clear message when the worktree folder no longer exists, so that I don't get an empty editor window on a missing path.
20. As a user of a thread on a remote machine, I want the editor to open on my computer connected to that folder over SSH, so that I edit the files the agent is editing.
21. As a remote-thread user on Tailscale, I want the machine's MagicDNS name used, so that it works away from home.
22. As a remote-thread user on a LAN without Tailscale, I want the machine's `.local` name used, so that it still works.
23. As a remote-thread user, I want the menu to tell me the first time that this opens over SSH and needs my key on that machine, so that an authentication prompt is no surprise.
24. As a remote-thread user whose machine advertises no SSH route, I want the button disabled with the reason, so that I know to enable SSH there.
25. As a user connected to a real T3 Code environment, I want the same button to work from what that server advertises, so that Kiln and T3 machines behave alike.
26. As a T3 mobile or web user connected to a Kiln environment, I want Kiln to report its editors and SSH targets, so that T3's own "Open" controls work.
27. As a T3 desktop user on the same computer as a Kiln server, I want `shell.openInEditor` to open the file or folder I asked for, including a line and column, so that file links land in the right place.
28. As the owner of a machine, I want only sessions with `orchestration:operate` able to launch programs on it, so that read-only clients can't.
29. As a Linux user running `kiln-server` as a user service, I want editors it launches to appear on my desktop, so that a click isn't silently lost.
30. As a screen-reader user, I want the button and the chevron to have descriptive names and activate through accessibility actions, so that I can use them.
31. As a keyboard user, I want to reach and use the menu without a mouse, so that the feature is fully operable.
32. As a user with a narrow window or the right panel open, I want the control to stay compact and visible, so that it isn't clipped.

## Implementation Decisions

### Wire contract (match T3 exactly)

- **`shell.openInEditor`**: unary, scope `orchestration:operate`, success `null`. Input
  `LaunchEditorInput`:
  - `cwd`: non-empty string, **not trimmed**. It may name a file or a folder.
  - `editor`: `EditorId`.
  - `position?`: `{line?: positive int, column?: positive int}`. When present, `cwd` is an exact
    path; when absent, a trailing `:line[:column]` on `cwd` is parsed.
  - `projectRoot?`: trimmed non-empty string (JetBrains only; decoded and ignored).
  - `reveal?`: boolean (file manager only; decoded and ignored).
- **Errors**: `EnvironmentAuthorizationError`, or T3's tagged `ExternalLauncher*Error` family.
  Kiln produces `ExternalLauncherCommandNotFoundError {editor, command}` (not installed),
  `ExternalLauncherUnsupportedEditorError {editor}` (a known id Kiln does not launch) and
  `ExternalLauncherEditorSpawnError {editor, target, command, args, cause}`. Capture the encoded
  shape, `cause` in particular, from a real T3 server.
- **`EditorId`** is T3's whole literal set, so any id a T3 client sends decodes. A value outside it
  fails payload decoding as other bad payloads do.
- **`ServerConfig.availableEditors`**: the ids this server found, in T3's `EDITORS` order. Kiln
  never lists `file-manager`, so it omits `shellRevealInFileManager` and
  `shellRevealInFileManagerKind`.
- **`ServerConfig.remoteOpenTargets`**: optional array of
  `{kind: "tailscale" | "mdns", host, username?}`, preferred first.
- Discovery must not stall `subscribeServerConfig`. Cache both results for 60 s, serving the stale
  value while refreshing. Whatever isn't ready when the snapshot is built is sent in a new
  `snapshot` event when it resolves. T3 clients that ask for `discoveryDeltas` may receive snapshots
  too; Kiln does not implement `discoveryUpdated` here, and the Kiln client does not opt in.

### Modules

- **`kiln-protocol`** (pure, as T3's `contracts/editor.ts`): `EditorId` with each supported editor's
  label, commands, launch style and remote scheme; `LaunchEditorInput`; `RemoteOpenTarget`; the
  launcher errors; and `build_remote_open_url`.
- **`kiln-server`**, one editor-launcher module with a small interface: *which editors are here*
  and *launch this input*. It takes the host (platform, environment, home, application roots) as a
  value so tests can substitute a temporary one. A second small piece discovers SSH targets.
- **`kiln-app` model**: one function from state to the control's view (hidden, ready with an editor
  list and a preferred one, or unavailable with a reason) and one from an activation to its effect
  (call `shell.openInEditor`, or open a URL). The UI only renders and forwards.

### Editors offered

VS Code (`vscode`, command `code`), VS Code Insiders (`vscode-insiders`, `code-insiders`) and Zed
(`zed`; commands `zed`, `zeditor`). More editors are added later as table rows.

### Detection (port of T3's `resolveEditorCommand` for these three)

- VS Code and Insiders: the command on `PATH` first; then, on macOS,
  `Contents/Resources/app/bin/code[-insiders]` in `Visual Studio Code.app` /
  `Visual Studio Code - Insiders.app` under `~/Applications` and `/Applications` (versioned bundle
  names too); on Linux, `~/.local/bin`, `/usr/local/bin`, `/usr/bin`, `/snap/bin`.
- Zed on macOS: the bundle's `Contents/MacOS/cli` first, then `PATH`.
- Zed on Linux: `zeditor`, then `zed`, each on `PATH` and in the directories above.
- Any candidate named `zed` must answer `--version` with output starting `Zed` within 2 s, and later
  `PATH` matches are tried when an earlier one is rejected.
- Detection and launching resolve the same way, so what is listed is what runs.

### Launching

- VS Code family: a folder gets `--new-window <path>`; a positioned file gets
  `--goto path:line[:column]` (a name with numeric colon segments is passed literally); otherwise the
  path alone.
- Zed: the path, with `:line[:column]` appended when positioned, unless that spelling would collide
  with an existing path.
- Expand a leading `~/`. No shell. Detached from Kiln's process group, null stdio, child reaped.
  Quitting Kiln leaves the editor running.
- Drop `ELECTRON_RUN_AS_NODE` from the child's environment, and the AppImage runtime variables
  when Kiln itself runs from an AppImage.
- Linux without `DISPLAY` or `WAYLAND_DISPLAY`: read `DISPLAY`, `WAYLAND_DISPLAY` and `XAUTHORITY`
  from the systemd user manager over D-Bus (`busctl --user`, 2 s limit) and add them, as T3 does.

### SSH targets (port of T3's `RemoteOpenTargets`)

- If something listens on port 22 on `127.0.0.1` or `::1`: the Tailscale MagicDNS name (if
  Tailscale is running), then `<first hostname label>.local`.
- Otherwise only a Tailscale target, and only if sshd listens on a tailnet address or Tailscale SSH
  is enabled; else none.
- `username` is the account the server runs as. Reuse the server's existing injectable Tailscale
  status source.

### Choosing local or remote

- **Local environment** (this computer's own server): editors are its `availableEditors`; opening
  calls `shell.openInEditor` on it. The app first checks the folder exists and, if not, shows
  "Folder no longer exists" instead.
- **Any other environment**, Kiln or T3: the editor runs here, so the editors are the **local**
  environment's `availableEditors` that have a remote scheme, falling back to VS Code when there are
  none (T3's fallback). The host is the first entry of that environment's `remoteOpenTargets`. With
  none, the control is disabled: "No SSH route to <machine>".
- A server on the same computer that isn't Kiln's own (say T3 on 3773) counts as another
  environment, as in T3.
- `shell.openInEditor` is never sent to another environment: it would open the editor on that
  machine's screen.

### Remote URLs (T3's `buildRemoteOpenUrl`, byte for byte)

- VS Code: `vscode://vscode-remote/ssh-remote+<destination><path>?windowId=_blank`
  (`vscode-insiders://` for Insiders). `<destination>` is `user@host`, percent-encoded; if it
  contains `+`, use the hex-encoded JSON `{hostName, user}` form.
- Zed: `zed://ssh/<user>@<host><path>` with the `@` literal and each part and path segment
  percent-encoded.
- The app opens the URL with the system opener (`open` / `xdg-open`), passed as one argument with no
  shell, and reports a non-zero exit as "Couldn't open <editor>".

### UI

- A split button in the thread header, beside the git actions control: the main part reads the
  preferred editor's name ("VS Code", "Zed"), the chevron opens the editor list. It is shown for
  every thread with a project, git or not.
- Accessible names: "Open in <editor>" and "Choose editor", each with a Click action routed through
  the same handler as pointer and keyboard. Tooltips match. The header's title-bar drag handling
  must not swallow the press.
- Choosing from the menu sets the preference and does **not** open (T3's toolbar behaviour).
- The preference is one client-wide `lastEditor` in the app's preferences, shared by local and
  remote threads. If it isn't in the current list, use the first available in `EDITORS` order
  without overwriting the saved choice.
- Shortcut `secondary-o` for T3's `editor.openFavorite`, following the keymap's existing terminal
  rule on Linux. `Ctrl+Shift+O` is already New Thread, so no replacement chord is bound inside the
  terminal. It does nothing when the control is disabled.
- Command palette: "Open in <editor>".
- Remote first use: a disabled menu line "Opens over SSH. Needs your key on <machine>" until the
  first successful open.
- With no editors: the menu shows "No installed editors found" and the main part is disabled.
- A launch failure uses the app's existing error notice, with the error's message.

### Docs

Update `protocol.md` (the `availableEditors` row, `remoteOpenTargets`) and record the behaviour in
the relevant reference doc.

## Testing Decisions

Test what a client or user can observe: wire frames, the argv a launched program receives, the URL
produced, and the control's state and effects. Not which helper ran.

Three seams:

1. **Server over the WebSocket RPC** (highest, and where most behaviour lives). A test server given
   a temporary host: fake `code` / `zed` / `zeditor` scripts that record their argv and environment,
   fake application bundles, and a fake Tailscale status. Cover: `availableEditors` per install
   layout and platform, including a fake OpenZFS `zed`; folder, positioned-file and suffixed-path
   launches; each error's encoded shape; refusal without `orchestration:operate`;
   `remoteOpenTargets` cases; the late `snapshot` when discovery is slow. Prior art: the
   `kiln-server` RPC integration tests (`rpc_session`, `workspace_files`) and the `*_oracle` tests
   for frames captured from real T3.
2. **`build_remote_open_url`**, a pure function, with vectors copied from T3's tests
   (`remoteOpen.test.ts` and the contracts' editor cases): spaces, `#`, `+` in user or host, no
   username, Zed's literal `@`.
3. **App state model**: which folder; local versus remote versus no route; preference fallback;
   activation yields the right effect; choosing doesn't open. Prior art: the model tests in
   `kiln-app` (files, git actions) and the UI tests for header controls.

Manual acceptance, noted in the final report: with headless `agent-desktop` on an isolated Kiln
instance, find both controls in the accessibility tree, invoke them and confirm the state; open a
real folder in VS Code and Zed on macOS and on Linux; open a thread on a second machine over SSH in
both.

## Out of Scope

- Other editors (Cursor, VSCodium, JetBrains, Antigravity, …) and "reveal in Finder / Files".
- Opening a single file or line from Kiln's own transcript, file viewer or diff.
- Windows and WSL; Flatpak installs of either editor.
- A per-machine SSH host or user override, and SSH connection profiles.
- Running the editor on a remote machine's own screen.
- A custom editor command, and a settings page for editors.
- The button on the new-thread (draft) screen.
- Editing the keybinding (Backlog: custom keybindings).

## Further Notes

- The launched program is chosen from a fixed table and the path is a single argument, so
  `shell.openInEditor` can't run arbitrary commands. It can open any path the server's user can
  read; that matches T3 and is covered by the `operate` scope.
- `remoteOpenTargets` tells paired clients the machine's account name, as T3 does.
- A remote open can't confirm that SSH or the editor's remote support succeeded; the editor reports
  that itself. VS Code needs the Remote - SSH extension.
- A `.local` target only resolves on the same network.

### Open questions

1. **Only VS Code, Insiders and Zed?** Recommended: yes. Cursor and VSCodium are cheap later, but
   each adds detection quirks and testing.
2. **Remote threads: SSH link or hide the button?** Recommended: SSH link as T3 does, disabled with
   a reason when there is no route.
3. **Should a click on a menu item also open?** Recommended: no, match T3 (it only sets the
   preference). Opening immediately would save a click if you often switch editors.
4. **Editor name or brand icon on the button?** Recommended: the name; no brand assets to ship.
5. **`⌘O` / `Ctrl+O`?** Recommended: yes, T3's default.
6. **Do you need to override the SSH host per machine** (an `~/.ssh/config` alias, another user,
   a jump host)? Recommended: not in this ticket; add it if the advertised name fails you.
7. **Also on the new-thread screen?** Recommended: no for now; there is no agent work to inspect.
