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
cargo run -p kiln-app --bin kiln
```

State lives in `~/.kiln` (or `$KILN_HOME`). A `~/.t3r` folder from before the rename is moved there
on first start and a `~/.t3r` symlink left behind. The old `T3R_*` variables still work, with a
warning. Generated worktree branches are named `kiln/<hex>`; set `"worktreeBranchPrefix"` in
`~/.kiln/settings.json` to change the prefix. Branches T3 made (`t3/<hex>`) are still recognised.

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
`--install-dir DIR` installs somewhere else; `--skip-build` reuses `target/release/kiln`. The bundle
is signed ad hoc, not notarised, so it is meant for the Mac it was built on.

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
scripts/check-linux-package.sh       # inspects them (control fields, desktop entry, icons, libraries)
sudo apt install ./target/release/packages/kiln_*.deb
```

Both packages hold `kiln` (the desktop app, with the server built in) and `kiln-server`, plus
`kiln.desktop` (category Development, `StartupWMClass=kiln`, the app id the window carries), the
hicolor icons (16–512 px and scalable) and AppStream metainfo (`dev.kiln.Kiln`). libghostty-vt is
linked statically, so nothing else ships. The .deb installs under `/usr`; its `Depends` come from
`dpkg-shlibdeps` on the binaries plus the two libraries gpui opens at runtime (the Vulkan loader and
the Wayland client library); Mesa's EGL and Vulkan drivers are recommended. The AppImage
(`chmod +x Kiln-*.AppImage && ./Kiln-*.AppImage`) uses AppImage's static runtime, so FUSE 3 alone
is enough, and expects the same libraries on the host. Both need the glibc of the machine that
built them or newer (`libc6 (>= …)` in the .deb): build on the oldest distribution you target.

`--deb`, `--appimage` and `--skip-build` (reuse the release binaries) narrow it down;
`CARGO_TARGET_DIR` is respected. Building needs `dpkg-dev`, `squashfs-tools`, and `curl` once to
fetch the pinned AppImage runtime (checked against its sha256 and cached in the target dir).

Unlike T3 Code (`t3code://`), Kiln registers no URL scheme, so the packages declare none. If you ran
`kiln --install-desktop-entry` before, delete `~/.local/share/applications/kiln.desktop`: it
shadows the package's entry and launches the build it was written from.

## Worktrees share one build folder

Every git worktree used to build Rust into a `target/` of its own, several GB each. When Kiln starts
an agent, a terminal or a setup script inside a linked worktree, it sets `CARGO_TARGET_DIR` to one
folder per repository, `~/.kiln/build/<repo>-<hash>`, so dependencies are built once for all of its
worktrees. The main checkout keeps its own `target/`, so your builds there never wait on an agent's
lock. Nothing changes when a target dir is already chosen: `CARGO_TARGET_DIR` or
`CARGO_BUILD_TARGET_DIR` in the environment Kiln runs with, or `build.target-dir` in a
`.cargo/config.toml` cargo would read (the repository's, or `$CARGO_HOME`'s). Agents building in
several worktrees at once take turns on cargo's build lock.

Settings → Threads → Build folder turns it off (`sharedBuildFolderEnabled` in
`~/.kiln/settings.json`) and has **Clear build cache (size)**, which deletes `~/.kiln/build`.
Removing a worktree deletes a `target/` inside it with the rest of its files and never touches the
shared folder. Binaries land in the shared folder: use `cargo run`, or `$CARGO_TARGET_DIR/debug/…`.

## Running the server and pairing a phone

```sh
cargo run -p kiln-server --bin kiln-server -- serve            # 0.0.0.0:3774, state in $KILN_HOME or ~/.kiln
cargo run -p kiln-server --bin kiln-server -- auth pairing create   # QR + pairing link, valid 5 minutes
```

Scan the QR code with the T3 Code mobile app (or enter the host and token by hand). The default port
is **3774**, so a real T3 Code install on 3773 is unaffected. `--base-url http://<host>:<port>`
overrides the address put in the link (e.g. a Tailscale name). Home directory contents:
`environment-id`, `auth.sqlite` (pairing codes, sessions, signing key), `server-runtime.json`.

## Linking two machines

A link lets the agents on one machine work on another (T3's peer links; Settings → Labs → Linked
environments must be on at both ends). A link is **one-way**: machine A links to B with a pairing
code minted on B. Kiln adds three things so you don't have to walk codes back and forth
(`docs/reference/mcp-and-peers.md` §3.11 has the details and the threat model):

- **Link both ways.** In Settings → Connections → Link, turn on *Link both ways* and pick what B's
  agents may do here. Once A is linked, A mints a code for itself and asks B over the new link to
  link back. B only does this for a **Full access** link (a lower link may not change B's links),
  and never replaces a link it already has. A real T3 machine doesn't support it: the link stays
  one-way and Kiln tells you to link from there.
- **Available machines.** *Find machines* (in the link form and Add environment) lists Tailscale
  peers (`tailscale status --json`, if Tailscale is installed) and hosts from `~/.ssh/config` and
  `~/.ssh/known_hosts` that answer as Kiln or T3 on port 3773 or 3774, and says which are already
  linked or saved. Picking one fills in its address.
- **Access requests.** On a found Kiln machine, *Request access* asks it to link you, without a
  code: that machine shows a prompt with who is asking (its source address and Tailscale name), lets
  its user choose the access, and approves or denies. Approving links you. Requests are **off by
  default** (Settings → Sharing & access → *Allow access requests*), accepted only from this
  machine, a private LAN or the tailnet, rate-limited, and expire after 5 minutes.

Agents can also ask: `t3_environment_link` puts a card in the thread where you pick the machine
and access and paste a pairing code (or choose an existing link). The code goes straight to the
link and never into the transcript; the agent hears how it went as a message.
