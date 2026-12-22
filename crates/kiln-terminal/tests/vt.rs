//! Headless VT seam: literal byte sequences in, snapshot out.

use kiln_terminal::{CellWidth, Point, Rgb, Size, Terminal, TerminalEvent, Theme};

fn theme() -> Theme {
    let mut palette = [Rgb::new(0, 0, 0); 16];
    for (i, c) in palette.iter_mut().enumerate() {
        *c = Rgb::new(i as u8 * 10, i as u8 * 10 + 1, i as u8 * 10 + 2);
    }
    Theme {
        foreground: Rgb::new(200, 200, 200),
        background: Rgb::new(20, 20, 20),
        cursor: None,
        palette,
    }
}

fn term(cols: u16, rows: u16) -> Terminal {
    Terminal::new(Size { cols, rows }, theme()).unwrap()
}

fn row_text(t: &mut Terminal, y: usize) -> String {
    t.snapshot().rows[y]
        .cells
        .iter()
        .map(|c| if c.text.is_empty() { " " } else { &c.text })
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[test]
fn sgr_colors_resolve_against_theme() {
    let mut t = term(20, 4);
    t.feed(b"a\x1b[31mb\x1b[1;42mc\x1b[0m\x1b[38;2;1;2;3md\x1b[7me");
    let s = t.snapshot();
    let cells = &s.rows[0].cells;
    let th = theme();
    assert_eq!(cells[0].text, "a");
    assert_eq!(cells[0].fg, th.foreground);
    assert_eq!(cells[0].bg, None);
    assert_eq!(cells[1].fg, th.palette[1]);
    assert_eq!(cells[2].fg, th.palette[1]);
    assert_eq!(cells[2].bg, Some(th.palette[2]));
    assert!(cells[2].attrs.bold);
    assert!(!cells[1].attrs.bold);
    assert_eq!(cells[3].fg, Rgb::new(1, 2, 3));
    // Inverse swaps resolved colors.
    assert_eq!(cells[4].fg, th.background);
    assert_eq!(cells[4].bg, Some(Rgb::new(1, 2, 3)));
    assert_eq!(s.background, th.background);
    assert_eq!(s.foreground, th.foreground);
}

#[test]
fn cursor_moves_and_shape() {
    let mut t = term(20, 5);
    t.feed(b"\x1b[3;5HX\x1b[5 q");
    let s = t.snapshot();
    assert_eq!(s.rows[2].cells[4].text, "X");
    assert_eq!(s.cursor.pos, Some((5, 2)));
    assert!(s.cursor.visible);
    assert_eq!(s.cursor.shape, kiln_terminal::CursorShape::Bar);
    t.feed(b"\x1b[?25l");
    assert!(!t.snapshot().cursor.visible);
}

#[test]
fn wide_glyphs_occupy_two_cells() {
    let mut t = term(10, 3);
    t.feed("a中b".as_bytes());
    let s = t.snapshot();
    let c = &s.rows[0].cells;
    assert_eq!(c.len(), 10);
    assert_eq!((c[0].text.as_str(), c[0].width), ("a", CellWidth::Narrow));
    assert_eq!((c[1].text.as_str(), c[1].width), ("中", CellWidth::Wide));
    assert_eq!(
        (c[2].text.as_str(), c[2].width),
        ("", CellWidth::SpacerTail)
    );
    assert_eq!(c[3].text, "b");
    assert_eq!(s.cursor.pos, Some((4, 0)));
    assert_eq!(row_text(&mut t, 0), "a中 b");
}

#[test]
fn alt_screen_switches_and_restores() {
    let mut t = term(10, 3);
    t.feed(b"main");
    assert!(!t.snapshot().alt_screen);
    t.feed(b"\x1b[?1049h\x1b[Halt");
    let s = t.snapshot();
    assert!(s.alt_screen);
    assert_eq!(row_text(&mut t, 0), "alt");
    t.feed(b"\x1b[?1049l");
    assert!(!t.snapshot().alt_screen);
    assert_eq!(row_text(&mut t, 0), "main");
}

#[test]
fn osc_title_cwd_and_bell_become_events() {
    let mut t = term(10, 3);
    let events = t.feed(b"\x1b]2;hello title\x07\x1b]7;file://host/tmp/a%20b\x1b\\\x07");
    assert_eq!(
        events,
        vec![
            TerminalEvent::TitleChanged("hello title".into()),
            TerminalEvent::CwdChanged("/tmp/a b".into()),
            TerminalEvent::Bell,
        ]
    );
    assert_eq!(t.title(), "hello title");
    assert_eq!(t.cwd(), Some("/tmp/a b"));
}

#[test]
fn only_changed_rows_get_new_generations() {
    let mut t = term(10, 3);
    t.feed(b"one");
    let a = t.snapshot();
    t.feed(b"\x1b[3;1Hthree");
    let b = t.snapshot();
    assert_eq!(a.rows[1].generation, b.rows[1].generation);
    assert_ne!(a.rows[2].generation, b.rows[2].generation);
    let c = t.snapshot();
    assert_eq!(b.rows[2].generation, c.rows[2].generation);
}

#[test]
fn scrollback_viewport_scrolls() {
    let mut t = term(10, 3);
    for i in 0..10 {
        t.feed(format!("line{i}\r\n").as_bytes());
    }
    let s = t.snapshot();
    assert_eq!(s.scroll.total, 11);
    assert_eq!(s.scroll.visible, 3);
    assert_eq!(s.scroll.offset, 8);
    assert_eq!(row_text(&mut t, 0), "line8");

    t.scroll_lines(-3);
    let s = t.snapshot();
    assert_eq!(s.scroll.offset, 5);
    assert_eq!(s.cursor.pos, None);
    assert_eq!(row_text(&mut t, 0), "line5");

    t.scroll_to_top();
    assert_eq!(row_text(&mut t, 0), "line0");
    t.scroll_to_bottom();
    assert_eq!(t.snapshot().scroll.offset, 8);
}

#[test]
fn resize_reflows_soft_wrapped_lines() {
    let mut t = term(10, 4);
    t.feed(b"abcdefghij\r\nxy");
    assert_eq!(row_text(&mut t, 0), "abcdefghij");

    t.resize(Size { cols: 5, rows: 4 }, None);
    assert_eq!(t.size(), Size { cols: 5, rows: 4 });
    let s = t.snapshot();
    assert_eq!(s.cols, 5);
    assert_eq!(s.rows.len(), 4);
    assert!(s.rows.iter().all(|r| r.cells.len() == 5));
    assert_eq!(row_text(&mut t, 0), "abcde");
    assert_eq!(row_text(&mut t, 1), "fghij");
    assert_eq!(row_text(&mut t, 2), "xy");

    t.resize(Size { cols: 12, rows: 2 }, None);
    let s = t.snapshot();
    assert_eq!((s.cols, s.rows.len()), (12, 2));
    assert_eq!(row_text(&mut t, 0), "abcdefghij");
    assert_eq!(row_text(&mut t, 1), "xy");
}

#[test]
fn selection_extracts_text_across_wide_chars_and_wraps() {
    let mut t = term(6, 4);
    // Row 0-1: "ab中cd" + "efg" soft-wrapped; row 2: "xyz".
    t.feed("ab中cdefg\r\nxyz".as_bytes());
    assert_eq!(t.selection_text(), None);

    // Forward selection from 'b' to 'e' (across the wrap): no newline.
    t.selection_start(Point { col: 1, row: 0 });
    t.selection_extend(Point { col: 0, row: 1 });
    assert_eq!(t.selection_text().as_deref(), Some("b中cde"));
    let s = t.snapshot();
    assert!(s.rows[0].cells[1].selected);
    assert!(!s.rows[0].cells[0].selected);

    // Backwards drag into a hard line break: newline kept.
    t.selection_start(Point { col: 1, row: 2 });
    t.selection_extend(Point { col: 4, row: 0 });
    assert_eq!(t.selection_text().as_deref(), Some("cdefg\nxy"));

    // Ending on a wide glyph's spacer tail still includes the glyph.
    t.selection_start(Point { col: 0, row: 0 });
    t.selection_extend(Point { col: 3, row: 0 });
    assert_eq!(t.selection_text().as_deref(), Some("ab中"));

    t.selection_clear();
    assert_eq!(t.selection_text(), None);
    assert!(!t.snapshot().rows[0].cells[1].selected);
}

#[test]
fn selection_survives_scrolling_the_viewport() {
    let mut t = term(10, 2);
    t.feed(b"first\r\nsecond\r\nthird");
    t.scroll_lines(-1);
    assert_eq!(row_text(&mut t, 0), "first");
    t.selection_start(Point { col: 0, row: 0 });
    t.selection_extend(Point { col: 4, row: 0 });
    t.scroll_to_bottom();
    assert_eq!(t.selection_text().as_deref(), Some("first"));
}

#[test]
fn selection_snapshot_rows_follow_scrollback_and_ignore_blank_rows() {
    let mut t = term(10, 3);
    // Six rows of output in a three-row grid: "a".."c" scroll into history.
    t.feed(b"a\r\nb\r\nc\r\nd\r\ne\r\nf");
    assert!(t.selection_snapshot().is_none());

    // Viewport row 0 is now buffer row 3 (zero-based) -> line 4.
    t.selection_start(Point { col: 0, row: 0 });
    t.selection_extend(Point { col: 0, row: 1 });
    let s = t.selection_snapshot().unwrap();
    assert_eq!(s.text, "d\ne");
    assert_eq!((s.line_start, s.line_end), (4, 5));

    // Scrolling the viewport does not move the buffer rows.
    t.scroll_lines(-2);
    let s = t.selection_snapshot().unwrap();
    assert_eq!((s.line_start, s.line_end), (4, 5));

    // A backwards drag reports the same rows.
    t.scroll_to_bottom();
    t.selection_start(Point { col: 0, row: 1 });
    t.selection_extend(Point { col: 0, row: 0 });
    let s = t.selection_snapshot().unwrap();
    assert_eq!((s.line_start, s.line_end), (4, 5));
}

#[test]
fn selection_snapshot_counts_wrapped_rows_and_trims_blank_edges() {
    let mut t = term(6, 6);
    // "abcdefgh" wraps over rows 0-1; row 2 blank; row 3 "xyz".
    t.feed(b"abcdefgh\r\n\r\nxyz");
    t.selection_start(Point { col: 0, row: 0 });
    t.selection_extend(Point { col: 5, row: 3 });
    let s = t.selection_snapshot().unwrap();
    // Copy keeps soft wraps joined; rows are buffer rows.
    assert_eq!(s.text, "abcdefgh\n\nxyz");
    assert_eq!((s.line_start, s.line_end), (1, 4));

    // Blank rows dragged over at either end add no lines.
    t.selection_start(Point { col: 0, row: 2 });
    t.selection_extend(Point { col: 5, row: 3 });
    let s = t.selection_snapshot().unwrap();
    assert_eq!(s.text, "xyz");
    assert_eq!((s.line_start, s.line_end), (4, 4));
}
