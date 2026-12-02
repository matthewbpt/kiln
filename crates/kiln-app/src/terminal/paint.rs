//! Snapshot rows → paint-ready rows, rebuilt only when a row's generation changed.

use std::sync::Arc;

use kiln_terminal::{Cell, CellWidth, Rgb, Row, Snapshot, Underline};

use super::boxdraw;

/// A style run inside a [`Segment`]; `len` is bytes of `Segment::text`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub len: usize,
    pub fg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub underline: Option<Underline>,
    pub strikethrough: bool,
}

/// A stretch of a row shaped as one line. Segments end after each wide glyph so a forced
/// monospace advance keeps everything on the grid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub col: u16,
    pub text: String,
    pub runs: Vec<Run>,
}

/// A background fill over whole cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BgSpan {
    pub col: u16,
    pub len: u16,
    pub color: Rgb,
}

/// A box-drawing or block character painted as quads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawnGlyph {
    pub col: u16,
    pub ch: char,
    pub color: Rgb,
}

/// One row, ready to paint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowPaint {
    /// The snapshot row's generation this was built from.
    pub generation: u64,
    pub bgs: Vec<BgSpan>,
    pub segments: Vec<Segment>,
    pub glyphs: Vec<DrawnGlyph>,
}

/// Colors the paint model applies on top of the snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaintStyle {
    /// Background of selected cells.
    pub selection_bg: Rgb,
    /// Foreground of selected cells; `None` keeps the cell's own.
    pub selection_fg: Option<Rgb>,
}

/// Builds one row. Trailing blank, default-styled cells are dropped from shaping.
pub fn build_row(row: &Row, style: &PaintStyle) -> RowPaint {
    let mut out = RowPaint {
        generation: row.generation,
        ..RowPaint::default()
    };
    let mut seg = Segment::default();
    let mut blank_tail = 0usize;
    for (col, cell) in row.cells.iter().enumerate() {
        let col = col as u16;
        let span = match cell.width {
            CellWidth::SpacerTail | CellWidth::SpacerHead => continue,
            CellWidth::Wide => 2,
            CellWidth::Narrow => 1,
        };
        let (fg, bg) = resolve_colors(cell, style);
        if let Some(color) = bg {
            match out.bgs.last_mut() {
                Some(last) if last.color == color && last.col + last.len == col => {
                    last.len += span;
                }
                _ => out.bgs.push(BgSpan {
                    col,
                    len: span,
                    color,
                }),
            }
        }

        let single = {
            let mut chars = cell.text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        };
        let drawn = single.filter(|c| boxdraw::is_drawn(*c));
        if let Some(ch) = drawn {
            out.glyphs.push(DrawnGlyph { col, ch, color: fg });
        }
        let text = match (&drawn, cell.text.is_empty()) {
            (Some(_), _) | (None, true) => " ",
            _ => cell.text.as_str(),
        };
        let underline = match cell.attrs.underline {
            Underline::None => None,
            other => Some(other),
        };
        let run = Run {
            len: text.len(),
            fg,
            bold: cell.attrs.bold,
            italic: cell.attrs.italic,
            faint: cell.attrs.faint,
            underline,
            strikethrough: cell.attrs.strikethrough,
        };
        let plain_blank =
            text == " " && underline.is_none() && !run.strikethrough && drawn.is_none();
        blank_tail = if plain_blank { blank_tail + 1 } else { 0 };

        if seg.text.is_empty() {
            seg.col = col;
        }
        seg.text.push_str(text);
        push_run(&mut seg.runs, run);
        if span == 2 {
            out.segments.push(std::mem::take(&mut seg));
            blank_tail = 0;
        }
    }
    if blank_tail > 0 {
        trim_tail(&mut seg, blank_tail);
    }
    if !seg.text.is_empty() {
        out.segments.push(seg);
    }
    out
}

fn resolve_colors(cell: &Cell, style: &PaintStyle) -> (Rgb, Option<Rgb>) {
    if cell.selected {
        (
            style.selection_fg.unwrap_or(cell.fg),
            Some(style.selection_bg),
        )
    } else {
        (cell.fg, cell.bg)
    }
}

fn push_run(runs: &mut Vec<Run>, run: Run) {
    let same = |a: &Run, b: &Run| {
        Run {
            len: 0,
            ..a.clone()
        } == Run {
            len: 0,
            ..b.clone()
        }
    };
    if let Some(last) = runs.last_mut()
        && same(last, &run)
    {
        last.len += run.len;
        return;
    }
    runs.push(run);
}

fn trim_tail(seg: &mut Segment, mut bytes: usize) {
    bytes = bytes.min(seg.text.len());
    seg.text.truncate(seg.text.len() - bytes);
    while bytes > 0 {
        let Some(last) = seg.runs.last_mut() else {
            break;
        };
        let take = last.len.min(bytes);
        last.len -= take;
        bytes -= take;
        if last.len == 0 {
            seg.runs.pop();
        }
    }
}

/// Holds the built rows of the last snapshot and rebuilds only rows whose generation changed.
#[derive(Debug)]
pub struct RenderCache {
    style: PaintStyle,
    rows: Vec<Arc<RowPaint>>,
}

impl RenderCache {
    pub fn new(style: PaintStyle) -> Self {
        Self {
            style,
            rows: Vec::new(),
        }
    }

    /// Changing the style rebuilds every row on the next update.
    pub fn set_style(&mut self, style: PaintStyle) {
        if self.style != style {
            self.style = style;
            self.rows.clear();
        }
    }

    /// Brings the cache to `snapshot`; returns how many rows were rebuilt.
    pub fn update(&mut self, snapshot: &Snapshot) -> usize {
        self.rows.truncate(snapshot.rows.len());
        let mut rebuilt = 0;
        for (ix, row) in snapshot.rows.iter().enumerate() {
            let fresh = self
                .rows
                .get(ix)
                .is_some_and(|built| built.generation == row.generation);
            if fresh {
                continue;
            }
            rebuilt += 1;
            let built = Arc::new(build_row(row, &self.style));
            match self.rows.get_mut(ix) {
                Some(slot) => *slot = built,
                None => self.rows.push(built),
            }
        }
        rebuilt
    }

    pub fn rows(&self) -> &[Arc<RowPaint>] {
        &self.rows
    }
}

#[cfg(test)]
mod tests {
    use kiln_terminal::{Size, Terminal, Theme};

    use super::*;

    const STYLE: PaintStyle = PaintStyle {
        selection_bg: Rgb::new(9, 9, 9),
        selection_fg: None,
    };

    fn term(cols: u16, rows: u16) -> Terminal {
        Terminal::new(Size { cols, rows }, Theme::default()).unwrap()
    }

    fn row_of(text: &str) -> Row {
        Row {
            generation: 1,
            cells: text
                .chars()
                .map(|c| Cell {
                    text: if c == ' ' {
                        String::new()
                    } else {
                        c.to_string()
                    },
                    fg: Rgb::new(1, 2, 3),
                    ..Cell::default()
                })
                .collect(),
        }
    }

    #[test]
    fn plain_text_is_one_segment_with_trailing_blanks_dropped() {
        let built = build_row(&row_of("ab  "), &STYLE);
        assert_eq!(built.segments.len(), 1);
        assert_eq!(built.segments[0].text, "ab");
        assert_eq!(built.segments[0].col, 0);
        assert_eq!(built.segments[0].runs.len(), 1);
        assert_eq!(built.segments[0].runs[0].len, 2);
    }

    #[test]
    fn style_changes_split_runs_and_backgrounds_merge() {
        let mut row = row_of("abcd");
        row.cells[1].attrs.bold = true;
        row.cells[2].attrs.bold = true;
        for c in &mut row.cells[..3] {
            c.bg = Some(Rgb::new(5, 5, 5));
        }
        let built = build_row(&row, &STYLE);
        let lens: Vec<_> = built.segments[0]
            .runs
            .iter()
            .map(|r| (r.len, r.bold))
            .collect();
        assert_eq!(lens, vec![(1, false), (2, true), (1, false)]);
        assert_eq!(
            built.bgs,
            vec![BgSpan {
                col: 0,
                len: 3,
                color: Rgb::new(5, 5, 5)
            }]
        );
    }

    #[test]
    fn wide_glyphs_end_a_segment_and_cover_two_columns() {
        let mut row = row_of("a世Xb");
        // cells: a, 世 (wide), tail, X? -> rebuild explicitly
        row.cells = vec![
            Cell {
                text: "a".into(),
                ..Cell::default()
            },
            Cell {
                text: "世".into(),
                width: CellWidth::Wide,
                bg: Some(Rgb::new(7, 7, 7)),
                ..Cell::default()
            },
            Cell {
                width: CellWidth::SpacerTail,
                ..Cell::default()
            },
            Cell {
                text: "b".into(),
                ..Cell::default()
            },
        ];
        let built = build_row(&row, &STYLE);
        let segs: Vec<_> = built
            .segments
            .iter()
            .map(|s| (s.col, s.text.as_str()))
            .collect();
        assert_eq!(segs, vec![(0, "a世"), (3, "b")]);
        assert_eq!(
            built.bgs,
            vec![BgSpan {
                col: 1,
                len: 2,
                color: Rgb::new(7, 7, 7)
            }]
        );
    }

    #[test]
    fn box_drawing_cells_become_drawn_glyphs_with_a_blank_in_the_text() {
        let built = build_row(&row_of("a─b"), &STYLE);
        assert_eq!(
            built.glyphs,
            vec![DrawnGlyph {
                col: 1,
                ch: '─',
                color: Rgb::new(1, 2, 3)
            }]
        );
        assert_eq!(built.segments[0].text, "a b");
    }

    #[test]
    fn selected_cells_use_the_selection_colors() {
        let mut row = row_of("ab");
        row.cells[0].selected = true;
        let built = build_row(&row, &STYLE);
        assert_eq!(
            built.bgs,
            vec![BgSpan {
                col: 0,
                len: 1,
                color: STYLE.selection_bg
            }]
        );
    }

    #[test]
    fn only_dirty_rows_are_rebuilt_across_snapshots() {
        let mut t = term(10, 4);
        let mut cache = RenderCache::new(STYLE);
        t.feed(b"one\r\ntwo");
        assert_eq!(
            cache.update(&t.snapshot()),
            4,
            "first paint builds everything"
        );
        assert_eq!(cache.update(&t.snapshot()), 0, "nothing changed");
        t.feed(b"!");
        assert_eq!(cache.update(&t.snapshot()), 1, "only the edited row");
        let text: Vec<_> = cache
            .rows()
            .iter()
            .map(|r| r.segments.first().map(|s| s.text.clone()))
            .collect();
        assert_eq!(text[0].as_deref(), Some("one"));
        assert_eq!(text[1].as_deref(), Some("two!"));
        assert_eq!(text[2], None);
    }

    #[test]
    fn a_style_change_rebuilds_everything() {
        let mut t = term(10, 3);
        let mut cache = RenderCache::new(STYLE);
        cache.update(&t.snapshot());
        cache.set_style(PaintStyle {
            selection_bg: Rgb::new(1, 1, 1),
            ..STYLE
        });
        assert_eq!(cache.update(&t.snapshot()), 3);
    }

    #[test]
    fn selection_shows_in_the_rows_that_contain_it() {
        use kiln_terminal::Point;
        let mut t = term(10, 3);
        t.feed(b"hello\r\nworld");
        let mut cache = RenderCache::new(STYLE);
        cache.update(&t.snapshot());
        t.selection_start(Point { col: 1, row: 0 });
        t.selection_extend(Point { col: 3, row: 0 });
        assert_eq!(
            cache.update(&t.snapshot()),
            3,
            "selection invalidates the viewport"
        );
        assert_eq!(
            cache.rows()[0].bgs,
            vec![BgSpan {
                col: 1,
                len: 3,
                color: STYLE.selection_bg
            }]
        );
        assert!(cache.rows()[1].bgs.is_empty());
    }
}
