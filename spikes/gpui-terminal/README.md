# gpui-terminal spike

A GPUI window with a sidebar placeholder and a terminal pane. The pane runs `$SHELL` in a PTY
(`portable-pty`), parses its output with **libghostty-vt** (`ghostty-vt` crate), and paints the cell grid
with GPUI text and quads. Keyboard input goes through libghostty's key encoder.

```sh
cargo run                                   # macOS: no Zig needed (prebuilt libghostty-vt)
SPIKE_AUTOTYPE='ls --color\n' cargo run     # type through the real keystroke path after 1.5s
SPIKE_EXIT_AFTER=5 cargo run                # quit after N seconds
GHOSTTY_VT_FROM_SOURCE=1 cargo build        # force the Zig 0.17 source build (what Linux does)
```

Write-up, versions, Linux prerequisites and gotchas:
[`docs/reference/gpui-libghostty.md`](../../docs/reference/gpui-libghostty.md).
