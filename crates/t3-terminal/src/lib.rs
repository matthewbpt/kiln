//! UI-agnostic terminal model: a PTY plus libghostty-vt screen state.
//!
//! [`Terminal`] owns the VT state and, when spawned, the child process. The UI
//! drains the [`OutputReceiver`] returned by [`Terminal::spawn`] (from any
//! executor, or blocking) and hands each [`Output`] to [`Terminal::handle`],
//! then paints [`Terminal::snapshot`]. No GPUI types appear here.
//!
//! `Terminal` is `!Send` (libghostty's handles are single-threaded): create it
//! on the UI thread. PTY I/O runs on two plain `std` threads per terminal (a
//! blocking reader and a writer), so a stalled program never blocks the UI.

mod input;
mod snapshot;
mod terminal;
mod theme;

pub use input::{Key, KeyEvent, Modifiers};
pub use snapshot::{Attrs, Cell, CellWidth, Cursor, CursorShape, Row, Scroll, Snapshot, Underline};
pub use terminal::{Point, Size, Terminal, TerminalEvent};
pub use theme::{Rgb, Theme};

/// Errors from the terminal model.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// libghostty-vt reported an error.
    #[error("libghostty-vt: {0}")]
    Vt(#[from] ghostty_vt::Error),
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;
