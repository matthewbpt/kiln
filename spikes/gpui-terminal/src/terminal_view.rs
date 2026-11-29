//! A GPUI view that owns a libghostty-vt `Terminal` + PTY and paints the
//! cell grid itself.
//!
//! Data flow:
//!
//! ```text
//!  pty-reader thread ──bytes──▶ async_channel ──▶ cx.spawn task (main thread)
//!                                                   │ term.vt_write(bytes)
//!                                                   │ drain term.events() (PtyWrite → pty)
//!                                                   │ rebuild Grid from RenderState
//!                                                   ▼ cx.notify()
//!  Render: div(track_focus, on_key_down) ─ canvas(prepaint: resize, paint: quads + shaped lines)
//!  KeyDown ─▶ keys::to_ghostty_event ─▶ key::Encoder (modes from terminal) ─▶ pty.write
//! ```
//!
//! `ghostty_vt::Terminal` is `!Send`, which fits GPUI: entities live on the
//! main thread, so the terminal is owned directly by the entity.

use std::rc::Rc;

use ghostty_vt::{
    Event as VtEvent, RenderState, Terminal, TerminalOptions,
    key,
    render::{CellIterator, RowIterator},
    screen::CellWide,
    style::{RgbColor, Underline},
    terminal::{Mode, ScrollViewport},
};
use gpui_kit::*;

use crate::keys;
use crate::pty::{Pty, PtyOutput};

const FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT_FACTOR: f32 = 1.25;

#[cfg(target_os = "macos")]
const FONT_FAMILY: &str = "Menlo";
#[cfg(not(target_os = "macos"))]
const FONT_FAMILY: &str = "DejaVu Sans Mono";

/// One style run inside a [`Segment`] (byte length into `Segment::text`).
#[derive(Clone, Debug)]
struct Run {
    len: usize,
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: Option<bool>, // Some(wavy)
    strike: bool,
}

/// A horizontal stretch of a row that can be shaped as one line. We split
/// after wide (2-cell) glyphs so every segment can use a forced monospace
/// advance and still land on the grid.
#[derive(Clone, Debug, Default)]
struct Segment {
    col: u16,
    text: String,
    runs: Vec<Run>,
}

#[derive(Clone, Debug, Default)]
struct RowLine {
    segments: Vec<Segment>,
    /// (start col, len cols, color) background spans.
    bgs: Vec<(u16, u16, Hsla)>,
}

/// A paint-ready copy of the visible screen, rebuilt after each output batch.
#[derive(Clone, Debug, Default)]
struct Grid {
    rows: Vec<RowLine>,
    bg: Hsla,
    cursor: Option<(u16, u16, bool)>, // (x, y, wide)
    cursor_color: Hsla,
}

#[derive(Clone, Copy)]
struct Metrics {
    cell_width: Pixels,
    line_height: Pixels,
    font_size: Pixels,
}

pub struct TerminalView {
    term: Terminal,
    render_state: RenderState,
    row_iter: RowIterator,
    cell_iter: CellIterator,
    encoder: key::Encoder,
    pty: Pty,
    focus: FocusHandle,
    grid: Rc<Grid>,
    metrics: Metrics,
    font: Font,
    cols: u16,
    rows: u16,
    pub title: SharedString,
    exited: bool,
    _reader: Task<()>,
}

fn hsla(c: RgbColor) -> Hsla {
    Rgba {
        r: c.r as f32 / 255.0,
        g: c.g as f32 / 255.0,
        b: c.b as f32 / 255.0,
        a: 1.0,
    }
    .into()
}

impl TerminalView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> anyhow::Result<Self> {
        let (cols, rows) = (80u16, 24u16);
        let term = Terminal::new(TerminalOptions {
            cols,
            rows,
            ..Default::default()
        })?;
        let (pty, rx) = Pty::spawn(cols, rows)?;

        let font = font(FONT_FAMILY);
        let font_size = px(FONT_SIZE);
        let ts = window.text_system();
        let font_id = ts.resolve_font(&font);
        let cell_width = ts
            .advance(font_id, font_size, 'M')
            .map(|s| s.width)
            .unwrap_or(px(FONT_SIZE * 0.6));
        let line_height = px((FONT_SIZE * LINE_HEIGHT_FACTOR).round());

        // Foreground task: await PTY output and feed libghostty. Coalesce
        // whatever is already queued into one grid rebuild + one notify.
        let reader = cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let alive = this.update(cx, |view, cx| {
                    for msg in batch {
                        view.handle_output(msg);
                    }
                    view.rebuild_grid();
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let mut view = Self {
            term,
            render_state: RenderState::new()?,
            row_iter: RowIterator::new()?,
            cell_iter: CellIterator::new()?,
            encoder: key::Encoder::new()?,
            pty,
            focus: cx.focus_handle(),
            grid: Rc::default(),
            metrics: Metrics {
                cell_width,
                line_height,
                font_size,
            },
            font,
            cols,
            rows,
            title: "terminal".into(),
            exited: false,
            _reader: reader,
        };
        view.rebuild_grid();
        view.focus.focus(window, cx);
        Ok(view)
    }

    fn handle_output(&mut self, msg: PtyOutput) {
        match msg {
            PtyOutput::Data(bytes) => {
                self.term.vt_write(&bytes);
                let events: Vec<VtEvent> = self.term.events().collect();
                for ev in events {
                    match ev {
                        VtEvent::PtyWrite(reply) => self.pty.write(&reply),
                        VtEvent::TitleChanged(t) => self.title = t.into(),
                        _ => {}
                    }
                }
            }
            PtyOutput::Exited => {
                self.exited = true;
                self.term.vt_write(b"\r\n\x1b[2m[process exited]\x1b[0m");
            }
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if cols == self.cols && rows == self.rows || cols == 0 || rows == 0 {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let cw = f32::from(self.metrics.cell_width) as u32;
        let ch = f32::from(self.metrics.line_height) as u32;
        let _ = self.term.resize(cols, rows, cw, ch);
        self.pty
            .resize(cols, rows, (cols as u32 * cw) as u16, (rows as u32 * ch) as u16);
        self.rebuild_grid();
    }

    /// Snapshot libghostty's render state into our paint-ready `Grid`.
    ///
    /// The spike rebuilds every row each time. libghostty tracks dirty rows
    /// (`RowIteration::dirty`, `next_dirty`) and stable `RowId`s, so the real
    /// client can cache per-row segments and only rebuild what changed.
    fn rebuild_grid(&mut self) {
        if let Ok(grid) = self.build_grid() {
            self.grid = Rc::new(grid);
        }
    }

    fn build_grid(&mut self) -> ghostty_vt::error::Result<Grid> {
        let snapshot = self.render_state.update(&self.term)?;
        let colors = snapshot.colors()?;
        let cursor = snapshot.cursor()?;
        let default_fg = colors.foreground;
        let default_bg = colors.background;

        let mut grid = Grid {
            rows: Vec::with_capacity(self.rows as usize),
            bg: hsla(default_bg),
            cursor: None,
            cursor_color: hsla(colors.cursor.unwrap_or(default_fg)),
        };
        if cursor.visible
            && let Some(vp) = cursor.viewport
        {
            grid.cursor = Some((vp.x, vp.y, vp.at_wide_tail));
        }

        let mut rows = self.row_iter.update(&snapshot)?;
        while let Some(row) = rows.next() {
            let mut line = RowLine::default();
            let mut seg = Segment::default();
            let mut cells = self.cell_iter.update(row)?;
            let mut col: u16 = 0;
            let mut ws_tail = 0usize; // bytes of trailing default-styled spaces
            while let Some(cell) = cells.next() {
                let wide = cell.raw_cell()?.wide()?;
                match wide {
                    // Second half of a wide glyph: already covered by `span`.
                    CellWide::SpacerTail => continue,
                    // End-of-line placeholder for a wide glyph that wrapped.
                    CellWide::SpacerHead => {
                        col += 1;
                        continue;
                    }
                    _ => {}
                }
                let style = cell.style()?;
                let mut fg = cell.fg_color()?.unwrap_or(default_fg);
                let mut bg = cell.bg_color()?;
                if style.inverse {
                    let old_fg = fg;
                    fg = bg.unwrap_or(default_bg);
                    bg = Some(old_fg);
                }
                let span = if wide == CellWide::Wide { 2 } else { 1 };
                if let Some(bg) = bg {
                    line.bgs.push((col, span, hsla(bg)));
                }

                let mut text = String::new();
                if !style.invisible {
                    cell.graphemes_utf8(&mut text)?;
                }
                if text.is_empty() {
                    text.push(' ');
                }
                let mut fg_h = hsla(fg);
                if style.faint {
                    fg_h.a = 0.5;
                }
                let run = Run {
                    len: text.len(),
                    fg: fg_h,
                    bold: style.bold,
                    italic: style.italic,
                    underline: match style.underline {
                        Underline::None => None,
                        Underline::Curly => Some(true),
                        _ => Some(false),
                    },
                    strike: style.strikethrough,
                };
                let plain_space = text == " " && run.underline.is_none() && !run.strike;
                ws_tail = if plain_space { ws_tail + 1 } else { 0 };

                if seg.text.is_empty() {
                    seg.col = col;
                }
                seg.text.push_str(&text);
                push_run(&mut seg.runs, run);
                col += span;
                if span == 2 {
                    // End the segment so the next glyph restarts on-grid.
                    line.segments.push(std::mem::take(&mut seg));
                    ws_tail = 0;
                }
            }
            // Drop trailing blank cells: less shaping work per frame.
            if ws_tail > 0 {
                trim_tail(&mut seg, ws_tail);
            }
            if !seg.text.is_empty() {
                line.segments.push(seg);
            }
            grid.rows.push(line);
        }
        drop(rows);
        snapshot.clean()?;
        Ok(grid)
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.platform {
            // Cmd-V: paste (bracketed if the app asked for it). Other Cmd
            // chords are left for app keybindings.
            if ks.key == "v"
                && let Some(text) = cx.read_from_clipboard().and_then(|c| c.text())
            {
                let bracketed = self.term.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
                let mut out = Vec::new();
                if bracketed {
                    out.extend_from_slice(b"\x1b[200~");
                }
                out.extend_from_slice(text.replace('\n', "\r").as_bytes());
                if bracketed {
                    out.extend_from_slice(b"\x1b[201~");
                }
                self.pty.write(&out);
                cx.stop_propagation();
            }
            return;
        }
        if self.exited {
            return;
        }
        let Some(event) = keys::to_ghostty_event(ks, ev.is_held) else {
            return;
        };
        self.encoder.set_options_from_terminal(&self.term);
        let mut out = Vec::with_capacity(16);
        if self.encoder.encode_to_vec(&event, &mut out).is_ok() && !out.is_empty() {
            // Typing snaps the viewport back to the live screen.
            self.term.scroll_viewport(ScrollViewport::Bottom);
            self.pty.write(&out);
        }
        cx.stop_propagation();
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let dy = ev.delta.pixel_delta(self.metrics.line_height).y;
        let lines = -(f32::from(dy) / f32::from(self.metrics.line_height)).round() as isize;
        if lines != 0 {
            self.term.scroll_viewport(ScrollViewport::Delta(lines));
            self.rebuild_grid();
            cx.notify();
        }
    }
}

fn push_run(runs: &mut Vec<Run>, run: Run) {
    if let Some(last) = runs.last_mut()
        && last.fg == run.fg
        && last.bold == run.bold
        && last.italic == run.italic
        && last.underline == run.underline
        && last.strike == run.strike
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
        let Some(last) = seg.runs.last_mut() else { break };
        let take = last.len.min(bytes);
        last.len -= take;
        bytes -= take;
        if last.len == 0 {
            seg.runs.pop();
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let metrics = self.metrics;
        let base_font = self.font.clone();
        let bg = self.grid.bg;

        div()
            .id("terminal")
            .track_focus(&self.focus)
            .key_context("Terminal")
            .size_full()
            .bg(bg)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus.focus(window, cx)),
            )
            .child(
                canvas(
                    // Prepaint: we now know our bounds, so derive the grid
                    // size and resize terminal + PTY when it changes.
                    move |bounds, _window, cx| {
                        let cols = (f32::from(bounds.size.width) / f32::from(metrics.cell_width))
                            .floor()
                            .max(1.0) as u16;
                        let rows = (f32::from(bounds.size.height)
                            / f32::from(metrics.line_height))
                        .floor()
                        .max(1.0) as u16;
                        entity.update(cx, |view, _| view.resize(cols, rows));
                        entity.read(cx).grid.clone()
                    },
                    move |bounds, grid, window, cx| {
                        paint_grid(bounds, &grid, metrics, &base_font, window, cx)
                    },
                )
                .size_full(),
            )
    }
}

fn paint_grid(
    bounds: Bounds<Pixels>,
    grid: &Grid,
    m: Metrics,
    base_font: &Font,
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(fill(bounds, grid.bg));
    let origin = bounds.origin;
    let cell = |x: u16, y: usize| {
        point(
            origin.x + m.cell_width * x as f32,
            origin.y + m.line_height * y as f32,
        )
    };

    for (y, row) in grid.rows.iter().enumerate() {
        for &(x, len, color) in &row.bgs {
            window.paint_quad(fill(
                Bounds::new(cell(x, y), size(m.cell_width * len as f32, m.line_height)),
                color,
            ));
        }
        for seg in &row.segments {
            let runs: Vec<TextRun> = seg
                .runs
                .iter()
                .map(|r| TextRun {
                    len: r.len,
                    font: Font {
                        weight: if r.bold { FontWeight::BOLD } else { FontWeight::NORMAL },
                        style: if r.italic { FontStyle::Italic } else { FontStyle::Normal },
                        ..base_font.clone()
                    },
                    color: r.fg,
                    background_color: None,
                    underline: r.underline.map(|wavy| UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(r.fg),
                        wavy,
                    }),
                    strikethrough: r.strike.then(|| StrikethroughStyle {
                        thickness: px(1.0),
                        color: Some(r.fg),
                    }),
                })
                .collect();
            // force_width pins every glyph to the cell advance, which keeps
            // bold/italic/fallback glyphs on the grid.
            let shaped = window.text_system().shape_line(
                SharedString::from(seg.text.clone()),
                m.font_size,
                &runs,
                Some(m.cell_width),
            );
            let _ = shaped.paint(
                cell(seg.col, y),
                m.line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }

    if let Some((x, y, at_wide_tail)) = grid.cursor {
        let x = if at_wide_tail { x.saturating_sub(1) } else { x };
        let mut color = grid.cursor_color;
        color.a = 0.55;
        window.paint_quad(fill(
            Bounds::new(cell(x, y as usize), size(m.cell_width, m.line_height)),
            color,
        ));
    }
}
