//! Paint-ready copy of the visible screen.
//!
//! Rows are `Arc`s carrying a `generation`: a row is rebuilt (and gets a new
//! generation) only when libghostty marks it dirty, so the UI can compare
//! generations against what it last painted and skip unchanged rows.

use std::sync::Arc;

use ghostty_vt::{
    render::{CellIterator, CursorVisualStyle, Dirty, RenderState, RowIterator},
    screen::{CellWide, Screen},
    style::Underline as VtUnderline,
};

use crate::Rgb;

/// The visible screen at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Width in cells.
    pub cols: u16,
    /// Height in cells; `rows.len() == rows`.
    pub rows: Vec<Arc<Row>>,
    /// Effective default foreground (theme or OSC 10 override).
    pub foreground: Rgb,
    /// Effective default background (theme or OSC 11 override).
    pub background: Rgb,
    /// The cursor.
    pub cursor: Cursor,
    /// Scrollback position of the viewport.
    pub scroll: Scroll,
    /// Whether the alternate screen (vim, less, ...) is active.
    pub alt_screen: bool,
}

/// One viewport row. `cells.len() == cols`, indexed by column.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    /// Changes whenever the row's content is rebuilt; unique per terminal.
    pub generation: u64,
    /// Cells, one per column (the tail of a wide glyph is its own cell).
    pub cells: Vec<Cell>,
}

/// One grid cell, colors fully resolved (inverse already applied).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    /// The grapheme cluster; empty for blank, invisible and spacer cells.
    pub text: String,
    /// How many columns the glyph covers.
    pub width: CellWidth,
    /// Resolved foreground.
    pub fg: Rgb,
    /// Resolved background; `None` means the default background.
    pub bg: Option<Rgb>,
    /// Text attributes.
    pub attrs: Attrs,
    /// Whether the cell is inside the current selection.
    pub selected: bool,
}

/// Column footprint of a cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CellWidth {
    /// A normal one-column cell.
    #[default]
    Narrow,
    /// The first column of a two-column glyph.
    Wide,
    /// The second column of a wide glyph; paint nothing.
    SpacerTail,
    /// End-of-line placeholder for a wide glyph that wrapped; paint nothing.
    SpacerHead,
}

/// Text attributes (SGR).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    /// Bold.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
    /// Faint / dim.
    pub faint: bool,
    /// Blink.
    pub blink: bool,
    /// Strikethrough.
    pub strikethrough: bool,
    /// Overline.
    pub overline: bool,
    /// Underline style.
    pub underline: Underline,
}

/// Underline style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Underline {
    /// None.
    #[default]
    None,
    /// Single line.
    Single,
    /// Double line.
    Double,
    /// Curly (undercurl).
    Curly,
    /// Dotted.
    Dotted,
    /// Dashed.
    Dashed,
}

/// The cursor, as the running program has configured it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// `(col, row)` in the viewport; `None` when scrolled out of view.
    pub pos: Option<(u16, u16)>,
    /// Whether the cursor is on the tail of a wide glyph (paint it at `col - 1`).
    pub at_wide_tail: bool,
    /// Visible per DECTCEM.
    pub visible: bool,
    /// Blinking per DECSCUSR / mode 12.
    pub blinking: bool,
    /// Shape per DECSCUSR.
    pub shape: CursorShape,
    /// Resolved cursor color.
    pub color: Rgb,
}

/// Cursor shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    /// Filled block.
    #[default]
    Block,
    /// Hollow block.
    BlockHollow,
    /// Vertical bar.
    Bar,
    /// Underline.
    Underline,
}

/// Viewport position within scrollback, in rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scroll {
    /// Total rows (scrollback + screen).
    pub total: u64,
    /// Index of the first visible row; `total - visible` when at the bottom.
    pub offset: u64,
    /// Visible rows.
    pub visible: u64,
}

/// Owns the libghostty render-state handles and a cached [`Snapshot`] whose
/// rows are rebuilt incrementally.
#[derive(Debug)]
pub(crate) struct SnapshotBuilder {
    render: RenderState,
    rows: RowIterator,
    cells: CellIterator,
    next_generation: u64,
    snapshot: Snapshot,
    force_full: bool,
}

impl SnapshotBuilder {
    pub(crate) fn new() -> crate::Result<Self> {
        Ok(Self {
            render: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            next_generation: 1,
            snapshot: Snapshot::default(),
            force_full: true,
        })
    }

    /// Rebuild every row on the next update (e.g. selection changed).
    pub(crate) fn invalidate(&mut self) {
        self.force_full = true;
    }

    /// Bring the cached snapshot up to date and return a copy. On an FFI
    /// error the last good snapshot is returned and the next call rebuilds
    /// everything.
    pub(crate) fn snapshot(&mut self, term: &ghostty_vt::Terminal) -> Snapshot {
        if self.rebuild(term).is_err() {
            self.force_full = true;
        }
        self.snapshot.clone()
    }

    fn rebuild(&mut self, term: &ghostty_vt::Terminal) -> crate::Result<()> {
        self.snapshot.alt_screen = term.active_screen()? == Screen::Alternate;
        let bar = term.scrollbar()?;
        self.snapshot.scroll = Scroll {
            total: bar.total,
            offset: bar.offset,
            visible: bar.len,
        };
        let snap = self.render.update(term)?;
        let colors = snap.colors()?;
        let cursor = snap.cursor()?;
        let cols = snap.cols()?;
        let rows = snap.rows()? as usize;
        let full = self.force_full
            || snap.dirty()? == Dirty::Full
            || self.snapshot.cols != cols
            || self.snapshot.rows.len() != rows;
        self.force_full = false;

        let out = &mut self.snapshot;
        out.cols = cols;
        out.foreground = colors.foreground.into();
        out.background = colors.background.into();
        out.cursor = Cursor {
            pos: cursor.viewport.map(|v| (v.x, v.y)),
            at_wide_tail: cursor.viewport.is_some_and(|v| v.at_wide_tail),
            visible: cursor.visible,
            blinking: cursor.blinking,
            shape: match cursor.visual_style {
                CursorVisualStyle::Bar => CursorShape::Bar,
                CursorVisualStyle::Underline => CursorShape::Underline,
                CursorVisualStyle::BlockHollow => CursorShape::BlockHollow,
                _ => CursorShape::Block,
            },
            color: colors.cursor.unwrap_or(colors.foreground).into(),
        };
        out.rows.resize_with(rows, Default::default);

        let default_fg = colors.foreground;
        let default_bg = colors.background;
        let mut iter = self.rows.update(&snap)?;
        let mut y = 0usize;
        while let Some(row) = iter.next() {
            if y >= rows {
                break;
            }
            if full || row.dirty()? {
                let mut cells = Vec::with_capacity(cols as usize);
                let mut it = self.cells.update(row)?;
                while let Some(cell) = it.next() {
                    let width = match cell.raw_cell()?.wide()? {
                        CellWide::Wide => CellWidth::Wide,
                        CellWide::SpacerTail => CellWidth::SpacerTail,
                        CellWide::SpacerHead => CellWidth::SpacerHead,
                        _ => CellWidth::Narrow,
                    };
                    let style = cell.style()?;
                    let mut fg = cell.fg_color()?.unwrap_or(default_fg);
                    let mut bg = cell.bg_color()?;
                    if style.inverse {
                        let old_fg = fg;
                        fg = bg.unwrap_or(default_bg);
                        bg = Some(old_fg);
                    }
                    let mut text = String::new();
                    if !style.invisible && matches!(width, CellWidth::Narrow | CellWidth::Wide) {
                        cell.graphemes_utf8(&mut text)?;
                    }
                    cells.push(Cell {
                        text,
                        width,
                        fg: fg.into(),
                        bg: bg.map(Into::into),
                        attrs: Attrs {
                            bold: style.bold,
                            italic: style.italic,
                            faint: style.faint,
                            blink: style.blink,
                            strikethrough: style.strikethrough,
                            overline: style.overline,
                            underline: match style.underline {
                                VtUnderline::None => Underline::None,
                                VtUnderline::Double => Underline::Double,
                                VtUnderline::Curly => Underline::Curly,
                                VtUnderline::Dotted => Underline::Dotted,
                                VtUnderline::Dashed => Underline::Dashed,
                                _ => Underline::Single,
                            },
                        },
                        selected: cell.is_selected()?,
                    });
                }
                cells.resize_with(cols as usize, || Cell {
                    fg: default_fg.into(),
                    ..Cell::default()
                });
                out.rows[y] = Arc::new(Row {
                    generation: self.next_generation,
                    cells,
                });
                self.next_generation += 1;
                row.set_dirty(false)?;
            }
            y += 1;
        }
        snap.clean()?;
        Ok(())
    }
}
