//! The [`Terminal`]: libghostty-vt state, optionally attached to a PTY.

use ghostty_vt::{
    Event as VtEvent, TerminalOptions,
    key::{Encoder, OptionAsAlt},
    paste,
    screen::TrackedGridRef,
    selection::{FormatOptions, Order, Selection},
    terminal::{Mode, Point as VtPoint, PointCoordinate, PointSpace, ScrollViewport},
};

use crate::{
    ExitStatus, KeyEvent, Output, OutputReceiver, Result, Snapshot, SpawnOptions, Theme, input,
    pty::Pty, snapshot::SnapshotBuilder,
};

/// Something the UI may want to react to, produced by [`Terminal::feed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// OSC 0/2 set the title.
    TitleChanged(String),
    /// OSC 7 (or OSC 9;9 / 1337) reported the working directory, as a path.
    CwdChanged(String),
    /// BEL.
    Bell,
    /// The child process exited.
    Exited(ExitStatus),
}

/// Bytes a [remote](Terminal::remote) terminal wants delivered to its process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// What the user typed, pasted or dropped.
    Typed(Vec<u8>),
    /// The terminal's own answer to a query the program sent (device status, attributes).
    /// Every renderer of a shared process answers, so the receiver decides whose to pass on.
    Reply(Vec<u8>),
}

/// Receives the [`Input`] of a remote terminal.
pub type InputReceiver = async_channel::Receiver<Input>;

/// A cell position in the viewport (what the user sees), 0-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    /// Column.
    pub col: u16,
    /// Viewport row.
    pub row: u16,
}

/// Grid size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
}

/// A terminal: VT state, render snapshot, input encoding and selection.
///
/// Created headless with [`Terminal::new`] (feed it bytes yourself) or
/// attached to a child process with [`Terminal::spawn`].
#[derive(Debug)]
pub struct Terminal {
    vt: ghostty_vt::Terminal,
    builder: SnapshotBuilder,
    encoder: Encoder,
    /// Selection anchor, tracked by libghostty so it stays on the same cell
    /// while the viewport scrolls or scrollback is pruned during a drag.
    anchor: Option<TrackedGridRef>,
    title: String,
    cwd: Option<String>,
    pty: Option<Pty>,
    /// Where input goes when the process is not ours (see [`Terminal::remote`]).
    sink: Option<async_channel::Sender<Input>>,
    exit: Option<ExitStatus>,
}

impl Terminal {
    /// A headless terminal with no process attached.
    pub fn new(size: Size, theme: Theme) -> Result<Self> {
        let mut vt = ghostty_vt::Terminal::new(TerminalOptions {
            cols: size.cols.max(1),
            rows: size.rows.max(1),
            ..Default::default()
        })?;
        vt.set_default_fg_color(Some(theme.foreground.into()))?
            .set_default_bg_color(Some(theme.background.into()))?
            .set_default_cursor_color(theme.cursor.map(Into::into))?
            .set_default_color_palette(Some(theme.full_palette()))?;
        Ok(Self {
            vt,
            builder: SnapshotBuilder::new()?,
            encoder: Encoder::new()?,
            anchor: None,
            title: String::new(),
            cwd: None,
            pty: None,
            sink: None,
            exit: None,
        })
    }

    /// A terminal for a process that runs elsewhere (a server-side PTY): feed it the process's
    /// output with [`Self::feed`], and forward what arrives on the receiver. Mark its end with
    /// [`Self::handle`] and an [`Output::Exited`].
    pub fn remote(size: Size, theme: Theme) -> Result<(Self, InputReceiver)> {
        let mut term = Self::new(size, theme)?;
        let (sink, input) = async_channel::unbounded();
        term.sink = Some(sink);
        Ok((term, input))
    }

    /// Spawn a program in a new PTY. Drain the receiver (from any thread or
    /// executor) and pass each message to [`Self::handle`] on the thread that
    /// owns this terminal. Dropping the terminal kills the child.
    pub fn spawn(opts: SpawnOptions) -> Result<(Self, OutputReceiver)> {
        let mut term = Self::new(opts.size, opts.theme)?;
        let (pty, rx) = Pty::spawn(&opts)?;
        term.pty = Some(pty);
        Ok((term, rx))
    }

    /// Apply one message from the PTY threads. Cheap: it only feeds the
    /// parser. Drain everything queued, then take one [`Self::snapshot`] per
    /// frame, so output floods coalesce into a single rebuild.
    pub fn handle(&mut self, output: Output) -> Vec<TerminalEvent> {
        match output {
            Output::Data(bytes) => self.feed(&bytes),
            Output::Exited(status) => {
                self.exit = Some(status.clone());
                vec![TerminalEvent::Exited(status)]
            }
        }
    }

    /// How the child exited, once [`Self::handle`] has seen it.
    pub fn exit_status(&self) -> Option<&ExitStatus> {
        self.exit.as_ref()
    }

    /// The program runs again after [`Self::exit_status`] said it had ended (a remote terminal
    /// whose server started it anew).
    pub fn restarted(&mut self) {
        self.exit = None;
    }

    /// Write raw bytes to the child (no-op when headless or exited).
    pub fn write(&self, bytes: &[u8]) {
        if self.exit.is_some() || bytes.is_empty() {
            return;
        }
        if let Some(pty) = &self.pty {
            pty.write(bytes);
        } else if let Some(sink) = &self.sink {
            let _ = sink.try_send(Input::Typed(bytes.to_vec()));
        }
    }

    /// Answer a query the program sent.
    fn reply(&self, bytes: &[u8]) {
        if self.exit.is_some() || bytes.is_empty() {
            return;
        }
        if let Some(sink) = &self.sink {
            let _ = sink.try_send(Input::Reply(bytes.to_vec()));
        } else {
            self.write(bytes);
        }
    }

    /// Encode and send a key press; snaps the viewport back to the live screen.
    pub fn send_key(&mut self, event: &KeyEvent) {
        let bytes = self.encode_key(event);
        if !bytes.is_empty() {
            self.scroll_to_bottom();
            self.write(&bytes);
        }
    }

    /// Send typed text as-is (IME commits, text the UI could not map to a
    /// [`KeyEvent`]); snaps the viewport back to the live screen.
    pub fn send_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.scroll_to_bottom();
            self.write(text.as_bytes());
        }
    }

    /// Encode and send pasted text (see [`Self::encode_paste`]).
    pub fn paste(&mut self, text: &str) {
        let bytes = self.encode_paste(text);
        self.scroll_to_bottom();
        self.write(&bytes);
    }

    /// Feed program output (VT bytes) into the terminal.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<TerminalEvent> {
        self.vt.vt_write(bytes);
        let raw: Vec<VtEvent> = self.vt.events().collect();
        let mut out = Vec::new();
        for ev in raw {
            match ev {
                VtEvent::TitleChanged(t) => {
                    self.title.clone_from(&t);
                    out.push(TerminalEvent::TitleChanged(t));
                }
                VtEvent::PwdChanged(raw) => {
                    let path = cwd_from_report(&raw);
                    self.cwd = Some(path.clone());
                    out.push(TerminalEvent::CwdChanged(path));
                }
                VtEvent::Bell => out.push(TerminalEvent::Bell),
                // Query replies (DA, DSR, ...) go straight back to the program.
                VtEvent::PtyWrite(reply) => self.reply(&reply),
                _ => {}
            }
        }
        out
    }

    /// Bytes for a key press, honoring the modes the program enabled
    /// (DECCKM, Kitty keyboard flags, modifyOtherKeys). Empty when the key
    /// produces nothing.
    pub fn encode_key(&mut self, event: &KeyEvent) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(ev) = input::to_vt_event(event) {
            self.encoder
                .set_options_from_terminal(&self.vt)
                // Option/Alt sends ESC-prefixed keys on every platform.
                .set_macos_option_as_alt(OptionAsAlt::True);
            if self.encoder.encode_to_vec(&ev, &mut out).is_err() {
                out.clear();
            }
        }
        out
    }

    /// Bytes for pasted text: bracketed (mode 2004) when the program asked
    /// for it, otherwise with newlines turned into CR. Unsafe control bytes
    /// are replaced so a paste can't break out of the brackets.
    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        let bracketed = self.vt.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
        let mut data = text.as_bytes().to_vec();
        let mut buf = vec![0u8; data.len() + 16];
        match paste::encode(&mut data, bracketed, &mut buf) {
            Ok(n) => buf.truncate(n),
            Err(_) => buf.clear(),
        }
        buf
    }

    /// Begin a selection at a viewport cell (e.g. mouse down). Clears any
    /// existing selection; nothing is selected until [`Self::selection_extend`].
    pub fn selection_start(&mut self, at: Point) {
        self.selection_clear();
        self.anchor = self.vt.track_grid_ref(viewport(at)).ok();
    }

    /// Extend the selection from the anchor to a viewport cell (e.g. drag).
    /// Linear (stream) selection; both ends inclusive, either direction.
    pub fn selection_extend(&mut self, to: Point) {
        let Some(anchor) = &self.anchor else { return };
        if let (Ok(Some(a)), Ok(b)) = (anchor.snapshot(&self.vt), self.vt.grid_ref(viewport(to))) {
            let _ = self.vt.set_selection(Some(&Selection::new(a, b, false)));
            self.builder.invalidate();
        }
    }

    /// Drop the selection.
    pub fn selection_clear(&mut self) {
        self.anchor = None;
        let _ = self.vt.set_selection(None);
        self.builder.invalidate();
    }

    /// The selected text for copying: soft wraps joined, trailing blanks
    /// trimmed, wide glyphs once. `None` without a selection.
    pub fn selection_text(&self) -> Option<String> {
        let opts = FormatOptions::new().with_unwrap(true).with_trim(true);
        let bytes = self.vt.format_selection_alloc(opts).ok()??;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The selection as T3's "Add to chat" captures it: the text, and the one-based buffer
    /// rows (scrollback included, each soft-wrapped row counted) that hold it. Blank rows
    /// dragged over at either end are not counted. `None` without a selection, or one with
    /// no text.
    pub fn selection_snapshot(&self) -> Option<SelectionSnapshot> {
        let selection = self.vt.selection().ok()??;
        let start = selection.to_ordered(&self.vt, Order::Forward).ok()?.start();
        let first_row = self
            .vt
            .point_from_grid_ref(&start, PointSpace::Screen)
            .ok()??
            .y;
        let text = normalize_selection_text(&self.selection_text()?);
        if text.is_empty() {
            return None;
        }
        let rows = self
            .vt
            .format_selection_alloc(FormatOptions::new().with_trim(true))
            .ok()??;
        let (line_start, line_end) = line_range(first_row, &String::from_utf8_lossy(&rows))?;
        Some(SelectionSnapshot {
            text,
            line_start,
            line_end,
        })
    }

    /// The grid size in cells.
    pub fn size(&self) -> Size {
        Size {
            cols: self.vt.cols().unwrap_or(1),
            rows: self.vt.rows().unwrap_or(1),
        }
    }

    /// Resize the grid (the primary screen reflows soft-wrapped lines).
    /// `cell_px` is the cell size in pixels, used for size reports and image
    /// protocols. Zero-sized grids are ignored.
    pub fn resize(&mut self, size: Size, cell_px: Option<(u32, u32)>) {
        if size.cols == 0 || size.rows == 0 {
            return;
        }
        let (cw, ch) = cell_px.unwrap_or((0, 0));
        if self.vt.resize(size.cols, size.rows, cw, ch).is_err() {
            return;
        }
        if let Some(pty) = &self.pty {
            pty.resize(size, cell_px);
        }
    }

    /// Scroll the viewport by `delta` rows (negative = up, into history).
    pub fn scroll_lines(&mut self, delta: isize) {
        self.vt.scroll_viewport(ScrollViewport::Delta(delta));
    }

    /// Scroll to the oldest scrollback row.
    pub fn scroll_to_top(&mut self) {
        self.vt.scroll_viewport(ScrollViewport::Top);
    }

    /// Return to the live screen.
    pub fn scroll_to_bottom(&mut self) {
        self.vt.scroll_viewport(ScrollViewport::Bottom);
    }

    /// The last title set by the program (empty if none).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The last working directory the shell reported, if any.
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// The current visible screen. Only rows libghostty marked dirty since the
    /// last call are rebuilt (and get a new [`crate::Row::generation`]).
    pub fn snapshot(&mut self) -> Snapshot {
        self.builder.snapshot(&self.vt)
    }
}

/// What a selection holds, for quoting it elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionSnapshot {
    /// The selected text with soft wraps joined, CRLF as LF and no leading or trailing newlines.
    pub text: String,
    /// The first buffer row holding text, one-based.
    pub line_start: u32,
    /// The last buffer row holding text, one-based.
    pub line_end: u32,
}

/// CRLF as LF, without leading or trailing newlines.
fn normalize_selection_text(text: &str) -> String {
    text.replace("\r\n", "\n").trim_matches('\n').to_owned()
}

/// The one-based first and last rows with text, given the zero-based row the selection starts
/// on and its text with one line per row. `None` when every row is blank.
fn line_range(first_row: u32, rows_text: &str) -> Option<(u32, u32)> {
    let rows = rows_text.replace("\r\n", "\n");
    let lines: Vec<&str> = rows.split('\n').collect();
    let first = lines.iter().position(|l| !l.is_empty())?;
    let last = lines.iter().rposition(|l| !l.is_empty())?;
    Some((first_row + 1 + first as u32, first_row + 1 + last as u32))
}

fn viewport(p: Point) -> VtPoint {
    VtPoint::Viewport(PointCoordinate {
        x: p.col,
        y: p.row.into(),
    })
}

/// `file://host/a%20b` → `/a b`; anything else is already a path.
fn cwd_from_report(raw: &str) -> String {
    let Some(rest) = raw.strip_prefix("file://") else {
        return raw.to_owned();
    };
    let path = rest.find('/').map_or("/", |i| &rest[i..]);
    percent_decode(path)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
