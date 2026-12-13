# Open in editor

The thread header and `editor.openFavorite` shortcut (⌘O on macOS, Ctrl+O outside
the Linux terminal) act on the worktree or, when the thread has none, the project
checkout. The command palette exposes the same action. The menu saves one client-wide
`lastEditor` preference. If that editor is unavailable, the first available editor
is used and the saved preference is retained.

Kiln detects VS Code, VS Code Insiders and Zed from the restored login-shell PATH
and standard installation locations, including macOS app bundles and Linux
`zeditor`. A `zed` candidate must identify itself as Zed. Discovery is cached for
60 seconds and starts on config requests. The server sends discovery changes as
new config snapshots so clients can connect while the probes run.

- The client's own Kiln environment opens the folder via `shell.openInEditor`
  after checking that it still exists. The RPC accepts a folder or file path and
  an optional line and column, requires `orchestration:operate`, and returns
  `null` after spawning the editor. Its errors use T3's
  `ExternalLauncher*Error` tags. Other valid T3 editor IDs return
  `ExternalLauncherUnsupportedEditorError`.
- Other environments use local editors and the first SSH route in
  `remoteOpenTargets`. The app uses the system URL opener. VS Code is the remote
  fallback when local discovery finds no editors. The menu explains the SSH key
  requirement until the first successful handoff for that environment.
- A server with a port 22 listener on loopback advertises its Tailscale MagicDNS
  name first when available, followed by its short hostname under `.local`. A
  tailnet-only listener or enabled Tailscale SSH can advertise the MagicDNS
  target on its own.

The wire contract lives in T3's `packages/contracts/src/editor.ts`. URL vectors
come from `apps/web/src/remoteOpen.test.ts`. A malformed path containing a NUL
character was checked against an isolated T3 CLI and returned
`ExternalLauncherEditorSpawnError` with
`cause: {name: "PlatformError", message: "ChildProcess.spawn: Argument 1 contains a NUL character"}`.
