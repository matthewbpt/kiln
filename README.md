<img src="assets/icon.svg" width="64" height="64" alt="">

# Kiln

Kiln: a native Rust harness for coding agents. Inspired by [T3 Code](https://github.com/pingdotgg/t3code)
and wire-compatible with it: the T3 mobile app and T3 environments can connect to Kiln, and Kiln can
connect to them.

Claude Code, Codex and Antigravity run as providers. A Tokio server, a GPUI desktop app and libghostty
terminals; macOS and Linux.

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

## Running the server and pairing a phone

```sh
cargo run -p kiln-server --bin kiln-server -- serve            # 0.0.0.0:3774, state in $KILN_HOME or ~/.kiln
cargo run -p kiln-server --bin kiln-server -- auth pairing create   # QR + pairing link, valid 5 minutes
```

Scan the QR code with the T3 Code mobile app (or enter the host and token by hand). The default port
is **3774**, so a real T3 Code install on 3773 is unaffected. `--base-url http://<host>:<port>`
overrides the address put in the link (e.g. a Tailscale name). Home directory contents:
`environment-id`, `auth.sqlite` (pairing codes, sessions, signing key), `server-runtime.json`.
