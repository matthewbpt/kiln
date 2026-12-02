# GPUI + libghostty: dependency choices and terminal spike

Status: **feasible, spike runs on macOS (Apple Silicon)**. Researched 2026-11-28/29.
Spike: [`spikes/gpui-terminal/`](../../spikes/gpui-terminal/).

| Shell + colors | Alt screen (vim) | Wide glyphs |
| --- | --- | --- |
| ![shell](img/gpui-libghostty-shell.png) | ![vim](img/gpui-libghostty-vim.png) | ![wide](img/gpui-libghostty-wide-glyphs.png) |

## TL;DR

```toml
[dependencies]
gpui-kit     = "=0.11.0"  # GPUI (gpui-pre 0.3.14 = zed@f126950) + gpui-base + gpui-component
ghostty-vt   = "=0.9.0"   # safe bindings to the official libghostty-vt 1.0.1 release
portable-pty = "0.9"
async-channel = "2"

[target.'cfg(target_os = "linux")'.dependencies]
# gpui-kit only forwards `x11`; turn Wayland on via the platform crate.
gpui_platform = { package = "gpui-pre-platform", version = "=0.3.14", features = ["wayland", "x11"] }
```

Architecture: **libghostty-vt does VT parsing and holds the screen state. We render
the cell grid with GPUI text and quads, and `portable-pty` runs the shell.**
We don't use Ghostty's own renderer.

Toolchain used: rustc/cargo 1.99.0, Xcode 27.2 SDK, Zig 0.17.1 (Homebrew; macOS doesn't need it).

## 1. GPUI: which crate

| Option | Version | Verdict |
| --- | --- | --- |
| `gpui` on crates.io (official, zed-industries) | 0.2.2, published **2025-10-22** | Too old: a year behind zed, and no component library targets it. |
| git dep on `zed-industries/zed` | any rev | Works, but pulls the whole zed workspace, the rev pinning is manual, and nothing from crates.io (gpui-component etc.) can share it without `[patch]`. |
| **`gpui-pre`** family (weekly snapshots of zed published by huacnlee/Longbridge) | **0.3.14 = zed@f126950** (2026-11-23) | **Chosen**, via `gpui-kit`. Every crate in the family (`gpui-pre-*`) has the same exact version pin. |
| `gpui-fast` (Longbridge's optimised fork) | 0.1.19 | Optional, through the `gpui-kit/gpui-fast` feature. Not needed now. |

**`gpui-kit` 0.11.0** (longbridge/gpui-kit) is the facade: `use gpui_kit::*;` *is*
GPUI, and `gpui_kit::component::*` is **gpui-component** (60+ widgets: sidebar,
dock, input/editor, markdown, tables, virtual list, diff, theme). It pins
`gpui-pre =0.3.14`. A new gpui-kit release ships about every week with a new snapshot, so
**pin with `=`** and upgrade on purpose, because GPUI APIs do change between snapshots
(e.g. this snapshot renamed `ScrollWheelEvent`→`ScrollEvent` and `on_scroll_wheel`→`on_scroll`).
Facts:
- `gpui_kit::application()` builds the platform `Application`, and `gpui_kit::init(cx)` initializes the components and theme.
- `gpui_kit::open_window(opts, cx, |window, cx| cx.new(..))` wraps your view in a `base::Root`, which component overlays and dialogs need.
- Macros: GPUI's derive macros expand to `gpui::…`. gpui-kit re-exports itself as
  `gpui_kit::gpui`. If a derive fails to resolve, add `extern crate gpui_kit as gpui;`.
- Cold build of the spike's deps on an M-series Mac: about 60 s (debug), and incremental builds take about 3 s.

### Linux system deps (GPUI)
On Linux, GPUI renders through **wgpu 30 (Vulkan, with GLES fallback)**. It uses cosmic-text/swash for text,
calloop + wayland-client / x11rb for windowing, xkbcommon for keymaps, and zbus/ashpd for portals.
For Debian/Ubuntu, this is a subset of zed's `script/linux`:

```sh
sudo apt install build-essential clang pkg-config cmake \
  libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libxcb1-dev \
  libvulkan1 mesa-vulkan-drivers libssl-dev libzstd-dev libglib2.0-dev libasound2-dev
```
(Fedora: `fontconfig-devel wayland-devel libxkbcommon-x11-devel libxcb-devel vulkan-loader mesa-vulkan-drivers openssl-devel`.)
A Vulkan-capable driver is needed at runtime, so VMs may need `mesa-vulkan-drivers` (lavapipe).
Verified on Linux (Ubuntu 26.04, x86_64, AMD iGPU): the spike builds with zig 0.17.0 (cold build ~3m40s) and runs natively on Wayland and on X11 (XWayland) using the apt list above.

## 2. libghostty from Rust

Ghostty now publishes **libghostty-vt** as its own versioned release (git tags `vt-1.0.0`, `vt-1.0.1`, `vt-1.0.2`;
artifacts at `https://release.files.ghostty.org/libghostty-vt/<ver>/`: source tarball, a deps tarball for offline
Zig builds, a macOS/iOS XCFramework with static libs, and Windows GNU zips). The C API (`ghostty/vt.h`) covers:
terminal state + VT stream, render-state snapshots with dirty tracking, key/mouse encoders (legacy, xterm and
Kitty protocols), selection, search, Kitty graphics, OSC/SGR parsers and paste-safety helpers.

| Crate | Upstream | Build | Notes |
| --- | --- | --- | --- |
| **`ghostty-vt` / `ghostty-vt-sys` 0.9.0+ghostty-vt.1.0.1** (prabirshrestha, from gpui-cn) | official **vt-1.0.1** release, sha256-pinned in `GHOSTTY.lock` | **macOS/iOS/Windows-GNU: downloads the prebuilt static lib, no Zig.** Linux: Zig **0.17** builds the release tarball, with deps from the deps tarball (`zig build --system`, no fetching by Zig). Bindings are pre-generated (no bindgen/clang). | **Chosen.** A fork of libghostty-vt 0.2.2 with the same API shape, plus queued `Event`s instead of closures, dirty rows/RowIds, `terminfo::dir()` (`xterm-ghostty`), `shell_integration`, search and snapshot. MSRV 1.96. |
| `libghostty-vt` / `-sys` 0.2.2 (Uzaaft & pluiedev, ~220k downloads) | a **pre-1.0 ghostty commit** `a887df4` (2026-07) | Always builds from source: `git clone`s ghostty at build time and needs **Zig 0.15.2** exactly (Homebrew `zig@0.15`). Its `main` branch moved to Zig 0.17 but isn't published. | The most popular option. Fallback if `ghostty-vt` stalls. |
| `gpui-libghostty` 0.4.1 (behzade) | full libghostty (Ghostty's renderer, OpenGL/Metal surfaces) | Zig 0.17, **Wayland-only** on Linux, needs libc++ 22 | Embeds Ghostty's renderer as a GPUI child. It doesn't fit our needs: no X11, a foreign renderer, and alpha quality. |
| `gpui-cn` (prabirshrestha) `terminal` module | uses `ghostty-vt` | — | A full GPUI terminal component (selection, links, IME, images, pty I/O, about 9k LOC). Its 2 GitHub stars mean little real-world use. **Good reference code** for our renderer. |
| others (`ghostty-vt-rs-sys`, `mnml-*`, `monako-*`, `vtmux-*`, `tui-lipan-*`) | various | — | Forks and one-offs; ignore. |

**Fallback if `ghostty-vt` goes away**: our own `-sys` crate against vt-1.0.x. That is the same approach as
`ghostty-vt-sys` (download the XCFramework, or `zig build` the release tarball, then link `libghostty-vt.a`). The
C ABI is now versioned (1.0), so that is a small, stable amount of work. **Last resort**: `alacritty_terminal` (the crate Zed
uses), which needs no Zig and has no FFI. We don't need it: libghostty-vt built and ran on the first try.

### Verified builds
- **macOS (aarch64)**: default build downloads `ghostty-vt-1.0.1.xcframework.zip`, checks its sha256 and links it statically. No Zig needed.
- **Source path (what Linux uses)**: on this Mac, `GHOSTTY_VT_FROM_SOURCE=1 cargo build` with Homebrew
  **Zig 0.17.1** built libghostty-vt 1.0.1 from the release tarball in about 1m47s. The whole spike then linked against it (2m11s cold),
  and the binary ran end to end: an autotyped `echo $TERM $COLUMNS > file` wrote `xterm-ghostty 110`.
- **Offline/CI**: `GHOSTTY_RELEASE_DIR` (pre-downloaded release files), `GHOSTTY_VT_LIB_DIR` (a prebuilt `.a`),
  `GHOSTTY_SOURCE_DIR`, `GHOSTTY_ZIG_SYSTEM_DIR`, and `ZIG=/path/to/zig`. Cache the Cargo `target/` dir in CI,
  because the Zig build is the slow step.

Linux prerequisites for the VT lib: **Zig 0.17.x** on `PATH`. The pinned `vt-1.0.1` sets
`minimum_zig_version = "0.17.0"`, so the Linux box's 0.17.0 and the Mac's Homebrew 0.17.1 both work. Zig 0.18 is untested. Use the ziglang.org tarball, `snap install zig --classic --beta`,
or `mise use zig@0.17`, because distro packages are usually too old. Network access is needed on the first build.

## 3. The spike (`spikes/gpui-terminal/`)

Standalone cargo project (`[workspace]` stub, own `Cargo.lock`). Run it with `cargo run`.
- `SPIKE_AUTOTYPE='ls\n'` types text through the real keystroke path, using `window.dispatch_keystroke`.
- `SPIKE_EXIT_AFTER=N` quits after N seconds.

```
src/main.rs           window (gpui-kit), sidebar placeholder with gpui-component Label + theme, header showing OSC title
src/pty.rs            portable-pty: spawn $SHELL -l, TERM=xterm-ghostty + TERMINFO from ghostty_vt::terminfo::dir();
                      a blocking reader thread sends bytes into an async_channel
src/terminal_view.rs  Entity owning ghostty_vt::Terminal + RenderState + key::Encoder + Pty; Grid snapshot; painter
src/keys.rs           GPUI Keystroke → ghostty key::Event (physical key, mods, utf8, unshifted codepoint)
```

Data flow:
```
pty-reader thread ──Vec<u8>──▶ async_channel ──▶ cx.spawn(async move |this, cx| …)   [GPUI foreground]
                                                   ├ term.vt_write(bytes)
                                                   ├ term.events(): PtyWrite → pty, TitleChanged → header
                                                   ├ RenderState::update → rows/cells → Grid (Rc)
                                                   └ cx.notify()
render(): div.track_focus.on_key_down.on_scroll ─ canvas(prepaint: cols/rows from bounds → term.resize + pty.resize,
                                                          paint: bg quads, shape_line per segment, cursor quad)
KeyDown → keys::to_ghostty_event → Encoder::set_options_from_terminal(&term) → encode_to_vec → pty.write
```

Verified by screenshot (`screencapture`):
- zsh prompt and output (`ls --color`)
- SGR bold, underline and inverse; palette colors (ls, vim) resolved through `fg_color()`/`bg_color()`. Truecolor uses the same path but wasn't tested separately.
- OSC 0/2 title shown in the header
- `TERM=xterm-ghostty`
- `$COLUMNS` follows the pane size
- vim in the alt screen with syntax colors and line numbers
- CJK and emoji wide glyphs aligned to the grid
- Keyboard input reaching the shell through the libghostty key encoder

Also implemented but not covered by the screenshots: scrollback (scroll wheel → `scroll_viewport`), Cmd-V paste (bracketed when the program enables mode 2004), and a `[process exited]` message when the shell exits.

Not in the spike (needed for the real client): IME/composition (implement `EntityInputHandler` and route
committed text through the encoder with `set_composing`), mouse reporting (`ghostty_vt::mouse` encoder), selection
and copy (`ghostty_vt::selection`), cursor styles and blink, focus reporting (mode 1004), hyperlinks (OSC 8), Kitty images,
a writer thread for large pastes, and dirty-row caching.

### Gotchas found
1. **Wide cells**: a wide glyph is a `Wide` cell followed by a `SpacerTail` cell. Count 2 columns for the
   `Wide` cell and skip the tail, otherwise every wide glyph shifts the rest of the row (this was the spike's
   first bug). `SpacerHead` is an end-of-line placeholder for a wide glyph that wrapped.
2. **Monospace alignment**: `window.text_system().shape_line(text, size, runs, Some(cell_width))`. The
   `force_width` argument pins every glyph advance to the cell width, so bold, italic and fallback glyphs stay on the grid. A
   wide glyph would then get only one cell of advance, so the spike starts a new shaped segment after each
   wide glyph, positioned by column.
3. **Box-drawing characters** come from the font, so with `line_height = 1.25 × font_size` the vertical lines
   don't join. Ghostty draws U+2500–U+259F (and Powerline glyphs) itself. Do the same with quads/paths,
   or set line height to the font's ascent+descent.
4. **Default colors**: `Colors::background`/`foreground` from the render state default to black and white. Set them
   with `set_default_bg_color`/`set_default_fg_color`/`set_default_color_palette` from our theme.
5. **`Terminal` is `!Send`.** That's fine, because GPUI entities are main-thread only. Do only the PTY I/O off-thread.
   `vt_write` is fast (SIMD parser), but for floods (`cat bigfile`) batch the channel drain. The spike
   coalesces everything queued into one `vt_write` loop + one grid rebuild + one `notify`. Under
   sustained floods you can also cap the bytes processed per frame and yield.
6. **Resizing** happens in the canvas *prepaint* closure, which is the first point where layout bounds are known. It
   updates the entity there with `entity.update(cx, …)`, then reads the fresh grid for paint. Don't
   `cx.notify()` from prepaint. The shell's SIGWINCH redraw arrives as output and triggers the next frame.
7. **Key input**: GPUI's `Keystroke.key` is an ASCII-ish key *name* (`"a"`, `"enter"`, `"pageup"`), not a
   scancode. Map it to the `ghostty_vt::key::Key` physical code (US-layout table in `keys.rs`) and pass `key_char` as
   utf8. Never pass C0 control characters or macOS PUA function-key characters as utf8. Call
   `encoder.set_options_from_terminal(&term)` before each encode, so DECCKM, Kitty flags and modifyOtherKeys
   follow what the running program has enabled. Cmd-chords stay with the app (copy/paste/keybindings).
8. **Synthetic keystrokes** (`window.dispatch_keystroke`) skip IME, so non-ASCII text typed that way is
   dropped by the physical-key mapping. Real text input must go through an `InputHandler`.
9. **TERM**: `ghostty_vt::terminfo::dir()` writes the compiled `xterm-ghostty` terminfo into a cache dir. Set
   `TERMINFO` to it, and fall back to `xterm-256color`. For ssh sessions to hosts without the entry, users will
   want an option for `xterm-256color`.
10. **gpui-kit on Linux** only forwards the `x11` platform feature. Enable `wayland` through `gpui-pre-platform` directly
    (see the TL;DR). Feature unification turns it on for the whole graph.
11. `gpui-component` uses `core-text =21.0.0` and objc2 0.6 on macOS. If we add our own objc/cocoa deps,
    match those versions.

## 4. Recommended layout for the real client

```
crates/
  kiln-protocol/      # wire types for the t3 server (serde), no runtime deps
  kiln-client/        # tokio-based server connection (WebSocket/JSON-RPC), exposes channels + handles
  t3-runtime/       # tokio↔GPUI bridge (see below)
  kiln-terminal/      # PTY + ghostty-vt session, Grid snapshot model, key mapping; NO gpui dependency → headless tests
  kiln-terminal-view/ # GPUI view/element: painter, input handler, selection, scrollbar (depends on gpui-kit)
  t3-ui/            # app shell: sidebar, thread view, composer, diff view (gpui-kit + gpui-component)
  t3-desktop/       # bin: Application setup, menus, keymaps, window state
```

Pin `gpui-kit` and `ghostty-vt` in `[workspace.dependencies]` with `=` versions. All GPUI-facing crates
use `gpui-kit` (never `gpui-pre` directly), so there is exactly one GPUI in the graph.

### Async bridging (tokio ↔ GPUI)
GPUI runs its own executors: the main-thread *foreground* executor, plus a *background* thread pool (GCD
on macOS, its own pool on Linux). Neither of them is a tokio runtime. A future that needs a tokio reactor
(reqwest, tokio-tungstenite, `tokio::process`, `tokio::time`) will panic if it is polled on GPUI's executors.
Pattern (the same as Zed's `gpui_tokio` crate):

1. Start a `tokio::runtime::Runtime` (multi-thread, 2–4 workers) at startup, and store it as a GPUI
   `Global` (`cx.set_global(TokioRuntime { rt })`).
2. Spawn tokio work with `handle.spawn(fut)`, then await the `JoinHandle` *from GPUI*
   (`cx.spawn(async move |this, cx| { let r = join.await?; this.update(cx, …) })`). `JoinHandle`,
   `tokio::sync::{mpsc, oneshot, watch, broadcast}` and `async_channel` work with any executor, so
   GPUI tasks can await them.
3. Long-lived streams (server events, PTY output) go through a channel. A single foreground task per stream
   drains it, applies updates with `WeakEntity::update`, and calls `cx.notify()`. Exit the loop when the update
   returns `Err` (the entity was dropped). Store the `Task` in the entity so it is cancelled when the entity drops.
4. Don't block the foreground thread. Do CPU-heavy work (diffing, syntax highlighting, markdown) on
   `cx.background_executor().spawn(..)`, and do I/O on tokio.
5. Blocking PTY reads use a plain `std::thread` per terminal, as in the spike. A writer thread per terminal
   (bounded channel) prevents a stalled program from blocking the UI when large pastes are written.

## 5. `crates/kiln-terminal` (TERM1)

The spike's model, promoted, with no gpui dependency and tested headlessly.
- `Terminal::new(size, theme)` gives a headless terminal; `feed(bytes) -> Vec<TerminalEvent>` (Title/Cwd/Bell).
- `Terminal::spawn(SpawnOptions) -> (Terminal, OutputReceiver)`. The receiver is an `async_channel` of
  `Output::{Data, Exited}`, and `Exited` always comes last. The UI drains it from any executor and calls `handle(out)` for each message.
  I/O runs on a `std` reader thread (which reaps the child at EOF) and a writer thread. Query replies (`PtyWrite`) are written back by the crate itself.
- `snapshot() -> Snapshot` holds cells with theme-resolved colors (inverse already applied), `CellWidth::{Narrow, Wide, SpacerTail, SpacerHead}`,
  the cursor, scroll `{total, offset, visible}` and `alt_screen`. Rows are `Arc<Row>` with a `generation`, and only rows that libghostty
  marked dirty get rebuilt. Take one snapshot per frame after draining the output, so floods coalesce.
- Input: `KeyEvent { key: Key, mods, text, repeat }` goes through `encode_key`/`send_key` (the libghostty encoder, using the program's modes).
  Use `send_text` for IME commits and `encode_paste`/`paste` for pastes (bracketed with mode 2004). Option/Alt always sends ESC-prefixed keys.
- Selection: `selection_start`/`selection_extend`/`selection_clear` take viewport `Point`s. The anchor is a `TrackedGridRef`.
  `selection_text()` unwraps soft wraps and trims, matching Ghostty's copy behaviour.
- Verified `GHOSTTY_VT_FROM_SOURCE=1` (Zig 0.17.1) build + tests on macOS, which is the same path Linux uses.
