<img src="assets/icon.svg" width="64" height="64" alt="">

# Kiln

Kiln: a native Rust harness for coding agents. Inspired by [T3 Code](https://github.com/pingdotgg/t3code)
and wire-compatible with it: the T3 mobile app and T3 environments can connect to Kiln, and Kiln can
connect to them.

Claude Code, Codex and Antigravity run as providers. A Tokio server, a GPUI desktop app and libghostty
terminals; macOS and Linux.

Settings → Providers configures them as T3 does: switch each on or off, set its binary path, config
directory, launch arguments, environment variables (values of sensitive ones are kept in
`~/.kiln/secrets` and never shown again) and custom models, or add a second instance (say a Claude
with a work config directory). Changes apply to new threads at once; running ones keep theirs.
Antigravity starts off until you switch it on. T3 clients connected to Kiln can do the same.

## Running the app

```sh
cargo build -p kiln-app -p kiln-server && target/debug/kiln
```

The app starts its server, the `kiln-server` beside it, as a process of its own. The server goes on
working when the app quits or crashes, and the next start of the app finds it; so build both
programs. Stop it with *Quit and Stop Server*, in Settings → Server, or with `kiln-server stop`; until
then it lasts, at most until the computer restarts. Logging out may not stop it (untested on macOS),
and `kiln-server stop` does. On Linux, logging out stops a server whose app was started from GNOME's
launcher, as systemd ends that app's scope with the session. For one started from a terminal it
depends on systemd's `KillUserProcesses` and on lingering (`loginctl enable-linger`).
The first time you quit, the app says that the server goes on. `--stop-server-on-quit`, implied by `KILN_EXIT_AFTER`, has the app stop a server that it
started, however the app ends. Use it for development, with a home and port of your own:

```sh
KILN_HOME=$(mktemp -d) KILN_PORT=0 target/debug/kiln --stop-server-on-quit
```

The server reads your login shell's environment each time it starts; a running one doesn't notice
changes, so restart it after installing a CLI somewhere new. It logs to `~/.kiln/logs/server.log` (the
previous one's in `server.previous.log`). Settings switches its network access and built-in
Tailscale as it runs, for a server that an app started. `--remote-access` and `--local-only` reach a
running one too: they aren't saved, and last until it stops or the setting is changed. For a
`kiln-server` you started yourself the switches are off and the flags are ignored, with a notice in
Settings. `--no-embedded-server` starts and uses no server here, only remote environments.

Settings → Server shows that server's state, version, build, uptime and process ID, with Restart,
Stop and Open log. A restart keeps the port and the paired devices. It asks first when it would cut work off:
turns, what agents left running in the background, open CLIs of Terminal threads, commands in
terminals, Git actions, setup and settle scripts, updates of the agents' CLIs and requests for access
to other machines. Watched pull requests are saved and go on with the next server.
If the server crashes while the app is open, the sidebar says so and offers to restart it. A server
you started yourself is shown too, but the app doesn't stop or restart it.

After an update the app can find a server of an older build still running. The sidebar and Settings →
Server then say so, name what a restart would cut off and offer *Restart now*, which starts the app's
own server instead. They also say when the app is the older one. `kiln --version` and
`kiln-server --version` print the build: version, git commit and build time.

Versions before this ran the server inside the app. Updating from one keeps threads, settings, the
port and paired devices. If the old app is still open, the new one uses its server and says so; quit
the old app and choose *Start server* to move to a server of its own.

State lives in `~/.kiln` (or `$KILN_HOME`). A `~/.t3r` folder from before the rename is moved there
on first start and a `~/.t3r` symlink left behind. The old `T3R_*` variables still work, with a
warning. Generated worktree branches are named `kiln/<hex>`; set `"worktreeBranchPrefix"` in
`~/.kiln/settings.json` to change the prefix. Branches T3 made (`t3/<hex>`) are still recognised.

To have [worktrunk](https://worktrunk.dev) make and remove worktrees, turn on Settings → Threads →
Worktrees → *Manage worktrees with worktrunk* (or set `"worktreeManager": "worktrunk"` in
`~/.kiln/settings.json`; default `"git"`). Kiln then runs
`wt switch --create` / `wt remove`, so worktrunk's `worktree-path` template decides where worktrees
go and its user and project hooks run. Project hooks must be approved first (`wt config approvals
add` in the repository); Kiln never passes `--yes`, so an unapproved hook fails the worktree with
worktrunk's message. For a thread, `wt` runs in the thread's `worktrunk` terminal, so hooks get
your shell's environment (`.zshrc`: `nvm`, `NPM_TOKEN`, …) and you can read what they printed there.

### App icon

`assets/icon.svg` is the source. `cargo run -p kiln-icons` regenerates what's derived from it, all
committed: the macOS icon on Apple's grid (`icon-macos.svg`, `macos/kiln-<n>.png`, `AppIcon.icns`)
and the Linux hicolor PNGs (`hicolor/<n>x<n>/apps/kiln.png`). On macOS the app sets its dock icon
itself, so `cargo run` shows it too. On Linux, put Kiln in your launcher with its icon once (windows
carry the app id `kiln`, matching `assets/kiln.desktop`):

```sh
cargo build --release -p kiln-app && target/release/kiln --install-desktop-entry
```

It writes `kiln.desktop`, launching that binary, to `~/.local/share/applications/` and the icons to
`~/.local/share/icons/hicolor/` (or under `$XDG_DATA_HOME`).

## Install on macOS

```sh
scripts/bundle-macos.sh            # builds target/release/Kiln.app (release, ad-hoc signed)
scripts/bundle-macos.sh --install  # …and copies it to /Applications
```

Then launch Kiln from the Dock, Spotlight or Finder. To update, quit Kiln, pull, and run
`scripts/bundle-macos.sh --install` again: it rebuilds and replaces `/Applications/Kiln.app`.
`--install-dir DIR` installs somewhere else; `--skip-build` reuses the release binaries. The bundle
is signed ad hoc, not notarised, so it is meant for the Mac it was built on.

`Kiln.app` holds two programs: `kiln`, the app, and `kiln-server`, which the app starts as its server.
From inside the bundle the server has the access to
Documents, Desktop and other folders that you gave Kiln, also while the app is closed. Replacing the
bundle doesn't disturb a server that runs from it; that one stays the old version until it is
stopped. macOS takes each ad-hoc-signed build for a new app, so after an update it asks for those
folders again, sometimes while only the server is running. `scripts/check-macos-bundle.sh` checks the
bundle, the server in it included.

An app started from Finder, the Dock or a Linux launcher gets a minimal `PATH`. Like T3 Code, Kiln
(and `kiln-server`) asks your login shell at startup (`$SHELL -ilc`, 5 s, one 20 s retry, then
`launchctl getenv PATH` on macOS) and puts its `PATH` first, plus a few variables such as
`SSH_AUTH_SOCK`, `JAVA_HOME` and Homebrew's, so `claude`, `codex` and `agy` are found as they are in
a terminal. Started from Finder the app also moves from `/` to your home directory, and when stderr
isn't a terminal it logs to `~/.kiln/logs/kiln.log` too (the previous run's in `kiln.previous.log`;
`RUST_LOG=info` for more).

## Install on Linux

```sh
scripts/package-linux.sh             # release build → target/release/packages/kiln_<v>_<arch>.deb
                                     #                 and Kiln-<v>-<arch>.AppImage
scripts/check-linux-package.sh       # inspects them (control fields, desktop entry, icons, libraries, the server)
sudo apt install ./target/release/packages/kiln_*.deb
```

Both packages hold `kiln` (the desktop app) and `kiln-server`, which the app starts as its server, plus
`kiln.desktop` (category Development, `StartupWMClass=kiln`, the app id the window carries), the
hicolor icons (16–512 px and scalable) and AppStream metainfo (`dev.kiln.Kiln`). libghostty-vt is
linked statically, so nothing else ships. The .deb installs under `/usr`; its `Depends` come from
`dpkg-shlibdeps` on the binaries plus the two libraries gpui opens at runtime (the Vulkan loader and
the Wayland client library); Mesa's EGL and Vulkan drivers are recommended. The AppImage
(`chmod +x Kiln-*.AppImage && ./Kiln-*.AppImage`) uses AppImage's static runtime, so FUSE 3 alone
is enough, and expects the same libraries on the host. Both need the glibc of the machine that
built them or newer (`libc6 (>= …)` in the .deb): build on the oldest distribution you target. CI
builds them on Ubuntu 22.04, so its packages run with glibc 2.35 or newer (Ubuntu 22.04, Debian 12).

An AppImage's files are there only while the app runs, so its app starts the server from a copy in
`~/.kiln/server-copies`. Starting a server deletes the copies of other versions, except one that a
server still runs from. The .deb's app starts the installed `/usr/bin/kiln-server`.

`--deb`, `--appimage` and `--skip-build` (reuse the release binaries) narrow it down;
`CARGO_TARGET_DIR` is respected. Building needs `dpkg-dev`, `squashfs-tools`, and `curl` once to
fetch the pinned AppImage runtime (checked against its sha256 and cached in the target dir).

Unlike T3 Code (`t3code://`), Kiln registers no URL scheme, so the packages declare none. If you ran
`kiln --install-desktop-entry` before, delete `~/.local/share/applications/kiln.desktop`: it
shadows the package's entry and launches the build it was written from.

## CI

`.github/workflows/ci.yml` runs the Linux job on pull requests to
`main`, and every job on pushes to it:

| Job | Runner | Does | Artifact |
| --- | --- | --- | --- |
| Linux | `ubuntu-24.04` | `cargo test --workspace --no-fail-fast` | |
| Linux packages | `ubuntu:22.04` container, x86_64 | `scripts/package-linux.sh`, `scripts/check-linux-package.sh`, and `kiln-git`'s tests against that release's git | the `.deb` and AppImage |
| macOS | `macos-26`, arm64 | the same tests, then `scripts/bundle-macos.sh`, `scripts/check-macos-bundle.sh` | `Kiln.app`, signed ad hoc, zipped |

Artifacts are on the run's page for 7 days. The container sets the oldest distribution the packages
run on (glibc 2.35, git 2.34). The runners have no provider CLIs or logins: tests that need them are
`#[ignore]`d. `Kiln.app` isn't notarised: after downloading it, clear the quarantine flag with
`xattr -dr com.apple.quarantine Kiln.app`.

## Running the server and pairing a phone

```sh
cargo run -p kiln-server --bin kiln-server -- serve            # 0.0.0.0:3774, state in $KILN_HOME or ~/.kiln
cargo run -p kiln-server --bin kiln-server -- auth pairing create   # QR + pairing link, valid 5 minutes
```

Scan the QR code with the T3 Code mobile app (or enter the host and token by hand). The default port
is **3774**, so a real T3 Code install on 3773 is unaffected. `--base-url http://<host>:<port>`
overrides the address put in the link (e.g. a Tailscale name). Home directory contents:
`environment-id`, `auth.sqlite` (pairing codes, sessions, signing key), `server-runtime.json`,
`server.lock`, `control.sock`, and `server-copies` with an AppImage.

A home has one server. While it runs it holds a lock on `server.lock`; a second `kiln-server serve`
is refused with the first one's process ID and port, and the app uses the running server, whatever
port it is on. The lock ends with the process, so there is nothing to clean up after a crash.

`kiln-server stop` stops the home's server as SIGTERM does and waits until it has stopped (30 s, or
`--timeout <seconds>`). The command uses
`control.sock`, a Unix socket that only your account can open. Paired devices can't reach it, but
whatever runs as you can, such as an agent without a sandbox.

### Built-in Tailscale

The server can join your tailnet as its own device, with Tailscale built into Kiln, so the machine
needs no Tailscale install (a VPS, a container, a work laptop signed in to another tailnet):

```sh
kiln-server serve --host 127.0.0.1 --tailscale          # https://kiln-<machine>.<tailnet>.ts.net
kiln-server serve --host 127.0.0.1 --tailscale --tailscale-hostname kiln-vps \
  --tailscale-auth-key-file key.txt                     # or `-` to read the key from stdin
kiln-server status                                      # the address, or the sign-in link
```

The device is named `kiln-<this machine's name>` (as a DNS label: `kiln-matts-macbook`) unless
`--tailscale-hostname` or the app's *Device name* field says otherwise; renaming a device that is
on puts it back on the tailnet under the new name. The first start prints a sign-in link (also in `kiln-server status`); an auth key signs in without
a browser. The login is kept in `<home>/tailscale/` (owner-only), so the key is needed once. The
device serves HTTPS with a real certificate, which the hosted web app, `/mcp` OAuth and phone video
need; your tailnet must have **MagicDNS** and **HTTPS certificates** turned on. `--host 127.0.0.1`
keeps the normal port off every other network, so the tailnet device is the only way in from
outside; pairing still gates every client. While the device serves, `auth pairing create` puts its
`https://…ts.net` address in the link. In the app: Settings → Sharing & access → *Built-in
Tailscale*.

It is a cargo feature because Tailscale's tsnet is Go: build `kiln-server`, which the
app starts too, with `--features kiln-server/tailscale`. That needs Go 1.27.4 or newer on
`PATH` or `KILN_GO`. The packaging scripts turn it on when Go is found. The embedded node uploads
no logs to Tailscale (`ts_omit_logtail`); `KILN_TAILSCALE_VERBOSE=1` prints its log to stderr.
`cargo run -p kiln-tailnet --features tailscale --example hello -- <dir>` tries the node alone.

## Telegram

A server can run your own Telegram bot, so that alerts, approvals, questions and chat reach your
phone with no desktop open. Make a bot with @BotFather and turn on topics in private chats for it,
then in Settings → Telegram connect its token, get a pairing code and send that code to the bot.
*Full content* sends what agents say and takes messages and commands; *Alerts only* sends thread
titles and reasons. Remote approvals are off until you turn them on. Bot chat text passes through
Telegram and is not end-to-end encrypted.

`KILN_TELEGRAM_API_BASE` points the server at another Bot API origin than Telegram's own.

## Machines: environments and links

Settings → Connections lists every other machine this app knows of, one row each, with three
separate switches:

- **In this app** — this app connects to that machine's server as a client, so its projects and
  threads appear in your sidebar (T3 calls this an *environment*).
- **Agents here can use it** — this computer's server holds a link to it, so agents here can read
  and run threads there, at the access you chose (T3's *peer link*).
- **Its agents can use this machine** — it holds a link to this computer: the same, the other way.

A link is between the two servers, not this app, and each direction is its own link with its own
access. Linked environments (Settings → Labs) must be on at both ends. Rows come from the
environments you added, the links either machine holds, and *Find machines* (Tailscale peers and
`~/.ssh/config` / `known_hosts` hosts that answer as Kiln or T3 on port 3773 or 3774).
`docs/reference/mcp-and-peers.md` §3.11 has the details and the threat model.

- **Linking a machine you added, either way, in one click.** When this app holds sessions on both
  this computer and the other machine that may manage access (`access:write`), turning on either
  link mints a one-use code on one side with this app's session there and links from the other, as
  T3's "Also link back" does. Only T3 wire is used, so it works with T3 machines too. If the
  session there can't, the row says why and offers *Request access* or a link code.
- **Request access** (a found Kiln that takes requests): tick any of *Show it in this app*, *Agents
  here can use it* and *Its agents can use this machine*, each with an access. The other machine's
  user sees one prompt listing exactly that, unticks or lowers each part, and approves. Then this
  app adds it, this computer links to it, and it links back, as approved. Requests are **off by
  default** (Settings → Sharing & access → *Allow access requests*), accepted only from this
  machine, a private LAN or the tailnet, rate-limited, and expire after 5 minutes. An older Kiln
  only grants the link.
- **Link with a code** (any machine, T3 too): paste a link code from its Sharing & access; *Link
  both ways* asks it to link back over a Full access link.
- Turning anything off asks first: a link is forgotten on the machine that holds it (the reverse
  one through this app's session there), and removing it from this app forgets the pairing only.

Agents can also ask: `t3_environment_link` puts a card in the thread where you pick the machine
and access and paste a pairing code (or choose an existing link). The code goes straight to the
link and never into the transcript; the agent hears how it went as a message.
