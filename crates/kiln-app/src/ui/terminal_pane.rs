//! One terminal: a GPUI view over a [`kiln_terminal::Terminal`].
//!
//! Output flows `pty reader thread → async channel → this view's task → Terminal::handle →
//! snapshot → RenderCache (only dirty rows are rebuilt) → canvas paint`. Keys are classified by
//! [`crate::terminal::keys`]; printable text arrives through the IME handler
//! ([`EntityInputHandler`]) so composition works.

use std::cell::Cell as StdCell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::*;
use kiln_terminal::{
    CellWidth, CursorShape, InputReceiver, Output, OutputReceiver, Point as GridPoint, Rgb, Size,
    SpawnOptions, Terminal, TerminalEvent, Underline as CellUnderline,
};

use crate::model::ProgramStatus;
use crate::terminal::boxdraw;
use crate::terminal::keys::{KeyAction, classify};
use crate::terminal::paint::{RenderCache, RowPaint};
use crate::terminal::remote::{RemoteCommand, RemoteEvent, RemoteLink, apply as apply_remote};
use crate::terminal::select::word_range;
use crate::terminal::theme::{paint_style, terminal_theme};
use crate::theme::Appearance;
use crate::ui::thread_view::mono_font;

const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 17.;
const DEFAULT_SIZE: Size = Size { cols: 80, rows: 24 };

/// What a pane tells its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneEvent {
    TitleChanged,
    /// The child exited; `success` is a zero exit code.
    Exited {
        success: bool,
    },
    /// [`TerminalPane::status`] may have changed.
    StatusChanged,
    /// "Add to chat" was chosen from the selection menu. `text` is the selection the menu was
    /// opened on: the owner re-reads the selection and goes on only if it still says this (output
    /// may have moved it while the menu was open).
    AddToChat {
        text: String,
    },
}

#[derive(Clone, Copy)]
struct Metrics {
    cell_width: Pixels,
    line_height: Pixels,
    font_size: Pixels,
}

pub struct TerminalPane {
    term: Terminal,
    cache: RenderCache,
    appearance: Appearance,
    snapshot: kiln_terminal::Snapshot,
    focus: FocusHandle,
    metrics: Metrics,
    font: Font,
    title: SharedString,
    exited: Option<bool>,
    /// IME composition in progress.
    marked: Option<String>,
    selecting: bool,
    moved_while_selecting: bool,
    /// Where the canvas was last painted, for mapping the mouse to cells.
    bounds: Rc<StdCell<Bounds<Pixels>>>,
    scroll_remainder: f32,
    /// Set for a terminal whose process runs on a server.
    remote: Option<RemoteSide>,
    status: ProgramStatus,
    add_to_chat: bool,
    _reader: Task<()>,
    _input: Option<Task<()>>,
}

/// The connection behind a server-side terminal.
struct RemoteSide {
    commands: async_channel::Sender<RemoteCommand>,
    /// The size last asked of the server, so a repaint at the same size asks nothing.
    requested: Option<Size>,
}

impl EventEmitter<PaneEvent> for TerminalPane {}

impl TerminalPane {
    /// Spawns `options` in a new PTY; hand the result to [`Self::new`]. Colors come from the
    /// app appearance.
    pub fn start(
        mut options: SpawnOptions,
        appearance: Appearance,
    ) -> anyhow::Result<(Terminal, OutputReceiver)> {
        options.theme = terminal_theme(appearance);
        options.size = DEFAULT_SIZE;
        Terminal::spawn(options).map_err(|e| anyhow::anyhow!("{e}"))
    }

    pub fn new(
        (term, rx): (Terminal, OutputReceiver),
        appearance: Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let font = font(mono_font());
        let font_size = px(FONT_SIZE);
        let ts = window.text_system();
        let font_id = ts.resolve_font(&font);
        let cell_width = ts
            .advance(font_id, font_size, 'M')
            .map(|s| s.width)
            .unwrap_or(px(FONT_SIZE * 0.6));

        let reader = cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let alive = this.update(cx, |pane, cx| {
                    pane.handle_output(batch, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let mut pane = Self {
            term,
            cache: RenderCache::new(paint_style(appearance)),
            appearance,
            snapshot: Default::default(),
            focus: cx.focus_handle(),
            metrics: Metrics {
                cell_width,
                line_height: px(LINE_HEIGHT),
                font_size,
            },
            font,
            title: SharedString::default(),
            exited: None,
            marked: None,
            selecting: false,
            moved_while_selecting: false,
            bounds: Rc::default(),
            scroll_remainder: 0.,
            remote: None,
            status: ProgramStatus::default(),
            add_to_chat: true,
            _reader: reader,
            _input: None,
        };
        pane.refresh();
        pane
    }

    /// The VT for a terminal that runs on a server; hand the result to [`Self::new_remote`].
    pub fn start_remote(appearance: Appearance) -> anyhow::Result<(Terminal, InputReceiver)> {
        Terminal::remote(DEFAULT_SIZE, terminal_theme(appearance))
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// A pane for a terminal that runs on a server. The server's grid is the one drawn; this
    /// side reports how many cells fit and forwards input.
    pub fn new_remote(
        (term, input): (Terminal, InputReceiver),
        link: RemoteLink,
        appearance: Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The local reader has nothing to read: events arrive on the link instead.
        let (_unused, idle) = async_channel::unbounded::<Output>();
        let mut pane = Self::new((term, idle), appearance, window, cx);
        let RemoteLink { events, commands } = link;
        pane._reader = cx.spawn(async move |this, cx| {
            while let Ok(first) = events.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = events.try_recv() {
                    batch.push(more);
                }
                if this
                    .update(cx, |pane, cx| pane.handle_remote(batch, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let forward = commands.clone();
        pane._input = Some(cx.spawn(async move |_, _| {
            while let Ok(input) = input.recv().await {
                let command = match input {
                    kiln_terminal::Input::Typed(bytes) => RemoteCommand::Write(bytes),
                    kiln_terminal::Input::Reply(bytes) => RemoteCommand::Reply(bytes),
                };
                if forward.send(command).await.is_err() {
                    break;
                }
            }
        }));
        pane.remote = Some(RemoteSide {
            commands,
            requested: None,
        });
        pane
    }

    /// Stops a server-side terminal's shell (closing its tab). Local panes end with the pane.
    pub fn close_remote(&self) {
        if let Some(remote) = &self.remote {
            let _ = remote.commands.try_send(RemoteCommand::Close);
        }
    }

    fn handle_remote(&mut self, batch: Vec<RemoteEvent>, cx: &mut Context<Self>) {
        for event in &batch {
            let events = match event {
                RemoteEvent::Missing => Vec::new(),
                RemoteEvent::Stream(event) => apply_remote(&mut self.term, event),
            };
            if let Some(status) = status_after(event) {
                if status == ProgramStatus::Running {
                    self.exited = None;
                }
                self.status = status;
                cx.emit(PaneEvent::StatusChanged);
            }
            self.process(events, cx);
        }
    }

    /// How the program of a server-side terminal is doing.
    pub fn status(&self) -> ProgramStatus {
        self.status
    }

    /// Leaves "Add to chat" out of the menu: this terminal's thread has no message to add to.
    pub fn without_add_to_chat(mut self) -> Self {
        self.add_to_chat = false;
        self
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// The visible screen as text, one line per row (trailing blanks trimmed).
    pub fn screen_text(&mut self) -> String {
        self.refresh();
        self.snapshot
            .rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|c| {
                        if c.text.is_empty() {
                            " "
                        } else {
                            c.text.as_str()
                        }
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn grid_size(&self) -> (u16, u16) {
        let s = self.term.size();
        (s.cols, s.rows)
    }

    pub fn set_appearance(&mut self, appearance: Appearance, cx: &mut Context<Self>) {
        if self.appearance != appearance {
            self.appearance = appearance;
            self.cache.set_style(paint_style(appearance));
            cx.notify();
        }
    }

    /// Sends text as if pasted.
    pub fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.exited.is_none() {
            self.term.paste(text);
            self.refresh();
            cx.notify();
        }
    }

    /// The selected text, if any.
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_text()
    }

    /// The selected text and the buffer rows holding it, as "Add to chat" quotes them.
    pub fn selection_snapshot(&self) -> Option<kiln_terminal::SelectionSnapshot> {
        self.term.selection_snapshot()
    }

    /// The selection menu: Add to chat and Copy while something is selected, and Paste.
    fn build_menu(
        pane: &Entity<Self>,
        menu: gpui_kit::component::menu::PopupMenu,
        cx: &App,
    ) -> gpui_kit::component::menu::PopupMenu {
        let selection = pane.read(cx).term.selection_snapshot();
        let add_to_chat = pane.read(cx).add_to_chat;
        let mut menu = menu;
        if let Some(selection) = selection {
            let (add, copy) = (pane.clone(), pane.clone());
            let quoted = selection.text;
            if add_to_chat {
                menu = menu.item(PopupMenuItem::new("Add to chat").on_click(move |_, _, cx| {
                    let text = quoted.clone();
                    add.update(cx, |_, cx| cx.emit(PaneEvent::AddToChat { text }));
                }));
            }
            menu = menu.item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
                if let Some(text) = copy.read(cx).term.selection_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }));
        }
        let paste = pane.clone();
        menu.item(PopupMenuItem::new("Paste").on_click(move |_, _, cx| {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                paste.update(cx, |pane, cx| pane.paste_text(&text, cx));
            }
        }))
    }

    fn refresh(&mut self) {
        self.snapshot = self.term.snapshot();
        self.cache.update(&self.snapshot);
    }

    fn handle_output(&mut self, batch: Vec<Output>, cx: &mut Context<Self>) {
        let mut events = Vec::new();
        for output in batch {
            events.extend(self.term.handle(output));
        }
        self.process(events, cx);
    }

    fn process(&mut self, events: Vec<TerminalEvent>, cx: &mut Context<Self>) {
        for event in events {
            match event {
                TerminalEvent::TitleChanged(title) => {
                    self.title = title.into();
                    cx.emit(PaneEvent::TitleChanged);
                }
                TerminalEvent::Exited(status) => {
                    let success = status.code == 0;
                    self.exited = Some(success);
                    if !success {
                        let line = format!(
                            "\r\n\x1b[2m[process exited with code {}]\x1b[0m",
                            status.code
                        );
                        self.term.feed(line.as_bytes());
                    }
                    cx.emit(PaneEvent::Exited { success });
                }
                _ => {}
            }
        }
        self.refresh();
        cx.notify();
    }

    fn resize(&mut self, size: Size) {
        if let Some(remote) = &mut self.remote {
            // The server's grid is drawn; it answers with the size it settled on.
            if remote.requested != Some(size) && size.cols > 0 && size.rows > 0 {
                remote.requested = Some(size);
                let _ = remote.commands.try_send(RemoteCommand::Resize {
                    cols: size.cols,
                    rows: size.rows,
                });
            }
            return;
        }
        if size == self.term.size() || size.cols == 0 || size.rows == 0 {
            return;
        }
        let cell = (
            f32::from(self.metrics.cell_width) as u32,
            f32::from(self.metrics.line_height) as u32,
        );
        self.term.resize(size, Some(cell));
        self.refresh();
    }

    fn cell_at(&self, position: Point<Pixels>) -> GridPoint {
        let bounds = self.bounds.get();
        let size = self.term.size();
        let x = f32::from(position.x - bounds.origin.x) / f32::from(self.metrics.cell_width);
        let y = f32::from(position.y - bounds.origin.y) / f32::from(self.metrics.line_height);
        GridPoint {
            col: (x.floor().max(0.) as u16).min(size.cols.saturating_sub(1)),
            row: (y.floor().max(0.) as u16).min(size.rows.saturating_sub(1)),
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mac = cfg!(target_os = "macos");
        match classify(&ev.keystroke, ev.is_held, mac) {
            KeyAction::Send(event) => {
                if self.exited.is_none() {
                    self.term.send_key(&event);
                    self.refresh();
                    cx.notify();
                }
                cx.stop_propagation();
            }
            KeyAction::Copy => {
                if let Some(text) = self.term.selection_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                cx.stop_propagation();
            }
            KeyAction::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.paste_text(&text, cx);
                }
                cx.stop_propagation();
            }
            KeyAction::Text | KeyAction::Ignore => {}
        }
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let at = self.cell_at(ev.position);
        match ev.click_count {
            2 => {
                let (start, end) = self
                    .snapshot
                    .rows
                    .get(at.row as usize)
                    .map_or((at.col, at.col), |row| word_range(row, at.col));
                self.term.selection_start(GridPoint {
                    col: start,
                    row: at.row,
                });
                self.term.selection_extend(GridPoint {
                    col: end,
                    row: at.row,
                });
                self.selecting = false;
            }
            3 => {
                let last = self.term.size().cols.saturating_sub(1);
                self.term.selection_start(GridPoint {
                    col: 0,
                    row: at.row,
                });
                self.term.selection_extend(GridPoint {
                    col: last,
                    row: at.row,
                });
                self.selecting = false;
            }
            _ => {
                self.term.selection_start(at);
                self.selecting = true;
                self.moved_while_selecting = false;
            }
        }
        self.refresh();
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || ev.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let bounds = self.bounds.get();
        // Dragging past the top/bottom edge scrolls the history.
        if ev.position.y < bounds.origin.y {
            self.term.scroll_lines(-1);
        } else if ev.position.y > bounds.origin.y + bounds.size.height {
            self.term.scroll_lines(1);
        }
        self.moved_while_selecting = true;
        self.term.selection_extend(self.cell_at(ev.position));
        self.refresh();
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selecting && !self.moved_while_selecting {
            // A plain click: nothing was selected.
            self.term.selection_clear();
            self.refresh();
            cx.notify();
        }
        self.selecting = false;
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let line = f32::from(self.metrics.line_height);
        let dy = f32::from(ev.delta.pixel_delta(self.metrics.line_height).y);
        self.scroll_remainder += dy / line;
        let lines = self.scroll_remainder.trunc();
        if lines != 0. {
            self.scroll_remainder -= lines;
            // Wheel up (positive delta) moves into history.
            self.term.scroll_lines(-lines as isize);
            self.refresh();
            cx.notify();
        }
        cx.stop_propagation();
    }
}

impl Focusable for TerminalPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// What an event says of the program, if anything.
fn status_after(event: &RemoteEvent) -> Option<ProgramStatus> {
    use kiln_protocol::terminal::{
        TerminalAttachStreamEvent as Event, TerminalSessionStatus as Status,
    };
    let ended = |code: Option<i32>, signal: Option<i32>| ProgramStatus::Exited {
        failed: code.unwrap_or(0) != 0 || signal.unwrap_or(0) != 0,
    };
    let RemoteEvent::Stream(event) = event else {
        return Some(ProgramStatus::Missing);
    };
    match &**event {
        Event::Snapshot { snapshot } | Event::Restarted { snapshot } => {
            Some(match snapshot.status {
                Status::Starting | Status::Running => ProgramStatus::Running,
                Status::Exited => ended(snapshot.exit_code, snapshot.exit_signal),
                Status::Error => ProgramStatus::Failed,
            })
        }
        Event::Exited {
            exit_code,
            exit_signal,
            ..
        } => Some(ended(*exit_code, *exit_signal)),
        Event::Closed { .. } => Some(ProgramStatus::Exited { failed: false }),
        Event::Error { .. } => Some(ProgramStatus::Failed),
        Event::Output { .. } | Event::Cleared { .. } | Event::Activity { .. } => None,
    }
}

fn hsla(c: Rgb) -> Hsla {
    Rgba {
        r: f32::from(c.r) / 255.,
        g: f32::from(c.g) / 255.,
        b: f32::from(c.b) / 255.,
        a: 1.,
    }
    .into()
}

impl Render for TerminalPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let metrics = self.metrics;
        let bg = hsla(self.snapshot.background);
        let bounds_cell = self.bounds.clone();
        let paint_entity = entity.clone();

        let menu_pane = entity.clone();
        div()
            .id("terminal-pane")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .size_full()
            .bg(bg)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .context_menu(move |menu, _, cx| Self::build_menu(&menu_pane, menu, cx))
            .child(
                canvas(
                    move |bounds, _window, cx| {
                        bounds_cell.set(bounds);
                        let cols = (f32::from(bounds.size.width) / f32::from(metrics.cell_width))
                            .floor()
                            .clamp(1., 1000.) as u16;
                        let rows = (f32::from(bounds.size.height) / f32::from(metrics.line_height))
                            .floor()
                            .clamp(1., 500.) as u16;
                        entity.update(cx, |pane, _| pane.resize(Size { cols, rows }));
                    },
                    move |bounds, (), window, cx| {
                        let focus = paint_entity.read(cx).focus.clone();
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, paint_entity.clone()),
                            cx,
                        );
                        paint_entity.update(cx, |pane, cx| paint(pane, bounds, window, cx));
                    },
                )
                .size_full(),
            )
    }
}

fn paint(pane: &TerminalPane, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let m = pane.metrics;
    let snapshot = &pane.snapshot;
    window.paint_quad(fill(bounds, hsla(snapshot.background)));
    let origin = bounds.origin;
    let cell = |x: u16, y: usize| {
        point(
            origin.x + m.cell_width * f32::from(x),
            origin.y + m.line_height * y as f32,
        )
    };
    let light = 1.0_f32;

    for (y, row) in pane.cache.rows().iter().enumerate() {
        paint_row(row, y, &cell, pane, light, window, cx);
    }

    let focused = pane.focus.is_focused(window);
    let cursor = snapshot.cursor;
    if cursor.visible
        && let Some((col, row)) = cursor.pos
    {
        let col = if cursor.at_wide_tail {
            col.saturating_sub(1)
        } else {
            col
        };
        let origin = cell(col, row as usize);
        let color = hsla(cursor.color);
        let (w, h) = (m.cell_width, m.line_height);
        let hollow = !focused || cursor.shape == CursorShape::BlockHollow;
        if let Some(marked) = &pane.marked {
            paint_marked(marked, origin, pane, window, cx);
        } else if hollow {
            let t = px(1.);
            for rect in [
                Bounds::new(origin, size(w, t)),
                Bounds::new(point(origin.x, origin.y + h - t), size(w, t)),
                Bounds::new(origin, size(t, h)),
                Bounds::new(point(origin.x + w - t, origin.y), size(t, h)),
            ] {
                window.paint_quad(fill(rect, color));
            }
        } else {
            match cursor.shape {
                CursorShape::Bar => {
                    window.paint_quad(fill(Bounds::new(origin, size(px(2.), h)), color));
                }
                CursorShape::Underline => {
                    window.paint_quad(fill(
                        Bounds::new(point(origin.x, origin.y + h - px(2.)), size(w, px(2.))),
                        color,
                    ));
                }
                _ => {
                    window.paint_quad(fill(Bounds::new(origin, size(w, h)), color));
                    // Repaint the glyph under the block in the background color.
                    if let Some(cell_under) = snapshot
                        .rows
                        .get(row as usize)
                        .and_then(|r| r.cells.get(col as usize))
                        .filter(|c| !c.text.is_empty() && c.width != CellWidth::SpacerTail)
                    {
                        let run = TextRun {
                            len: cell_under.text.len(),
                            font: pane.font.clone(),
                            color: hsla(snapshot.background),
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let shaped = window.text_system().shape_line(
                            SharedString::from(cell_under.text.clone()),
                            m.font_size,
                            &[run],
                            Some(m.cell_width),
                        );
                        let _ =
                            shaped.paint(origin, m.line_height, TextAlign::Left, None, window, cx);
                    }
                }
            }
        }
    }
}

fn paint_marked(
    text: &str,
    origin: Point<Pixels>,
    pane: &TerminalPane,
    window: &mut Window,
    cx: &mut App,
) {
    let m = pane.metrics;
    let width = m.cell_width * text.chars().count() as f32 * 1.0;
    window.paint_quad(fill(
        Bounds::new(origin, size(width, m.line_height)),
        hsla(pane.snapshot.background),
    ));
    let fg = hsla(pane.snapshot.foreground);
    let run = TextRun {
        len: text.len(),
        font: pane.font.clone(),
        color: fg,
        background_color: None,
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            color: Some(fg),
            wavy: false,
        }),
        strikethrough: None,
    };
    let shaped = window.text_system().shape_line(
        SharedString::from(text.to_owned()),
        m.font_size,
        &[run],
        None,
    );
    let _ = shaped.paint(origin, m.line_height, TextAlign::Left, None, window, cx);
}

fn paint_row(
    row: &RowPaint,
    y: usize,
    cell: &impl Fn(u16, usize) -> Point<Pixels>,
    pane: &TerminalPane,
    light: f32,
    window: &mut Window,
    cx: &mut App,
) {
    let m = pane.metrics;
    for bg in &row.bgs {
        window.paint_quad(fill(
            Bounds::new(
                cell(bg.col, y),
                size(m.cell_width * f32::from(bg.len), m.line_height),
            ),
            hsla(bg.color),
        ));
    }
    for seg in &row.segments {
        let runs: Vec<TextRun> = seg
            .runs
            .iter()
            .map(|r| {
                let mut color = hsla(r.fg);
                if r.faint {
                    color.a = 0.6;
                }
                TextRun {
                    len: r.len,
                    font: Font {
                        weight: if r.bold {
                            FontWeight::BOLD
                        } else {
                            FontWeight::NORMAL
                        },
                        style: if r.italic {
                            FontStyle::Italic
                        } else {
                            FontStyle::Normal
                        },
                        ..pane.font.clone()
                    },
                    color,
                    background_color: None,
                    underline: r.underline.map(|u| UnderlineStyle {
                        thickness: px(1.),
                        color: Some(color),
                        wavy: u == CellUnderline::Curly,
                    }),
                    strikethrough: r.strikethrough.then(|| StrikethroughStyle {
                        thickness: px(1.),
                        color: Some(color),
                    }),
                }
            })
            .collect();
        // force_width pins every glyph to the cell advance: bold, italic and fallback glyphs
        // stay on the grid.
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
    let (w, h) = (f32::from(m.cell_width), f32::from(m.line_height));
    for glyph in &row.glyphs {
        let Some(quads) = boxdraw::rects(glyph.ch, w, h, light) else {
            continue;
        };
        let origin = cell(glyph.col, y);
        for q in quads {
            window.paint_quad(fill(
                Bounds::new(
                    point(origin.x + px(q.x0), origin.y + px(q.y0)),
                    size(px(q.x1 - q.x0), px(q.y1 - q.y0)),
                ),
                hsla(glyph.color).opacity(q.alpha),
            ));
        }
    }
}

impl EntityInputHandler for TerminalPane {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|m| 0..m.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        if self.exited.is_none() {
            self.term.send_text(text);
            self.refresh();
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = (!new_text.is_empty()).then(|| new_text.to_owned());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (col, row) = self.snapshot.cursor.pos.unwrap_or((0, 0));
        Some(Bounds::new(
            point(
                element_bounds.origin.x + self.metrics.cell_width * f32::from(col),
                element_bounds.origin.y + self.metrics.line_height * f32::from(row),
            ),
            size(self.metrics.cell_width, self.metrics.line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
