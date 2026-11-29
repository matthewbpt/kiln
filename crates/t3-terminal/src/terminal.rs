//! The [`Terminal`]: libghostty-vt state, optionally attached to a PTY.

use ghostty_vt::{
    Event as VtEvent, TerminalOptions,
    key::{Encoder, OptionAsAlt},
    paste,
    screen::Screen,
    terminal::{Mode, ScrollViewport},
};

use crate::{KeyEvent, Result, Scroll, Snapshot, Theme, input, snapshot::SnapshotBuilder};

/// Something the UI may want to react to, produced by [`Terminal::feed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// OSC 0/2 set the title.
    TitleChanged(String),
    /// OSC 7 (or OSC 9;9 / 1337) reported the working directory, as a path.
    CwdChanged(String),
    /// BEL.
    Bell,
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
    title: String,
    cwd: Option<String>,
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
            title: String::new(),
            cwd: None,
        })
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
        let _ = self.vt.resize(size.cols, size.rows, cw, ch);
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
        let alt_screen = self.vt.active_screen().ok() == Some(Screen::Alternate);
        let scroll = self
            .vt
            .scrollbar()
            .map(|b| Scroll {
                total: b.total,
                offset: b.offset,
                visible: b.len,
            })
            .unwrap_or_default();
        match self.builder.update(&self.vt, |s| {
            s.alt_screen = alt_screen;
            s.scroll = scroll;
        }) {
            Ok(s) => s.clone(),
            Err(_) => Snapshot::default(),
        }
    }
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
