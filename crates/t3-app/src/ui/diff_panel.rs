//! The diff panel: a unified view of the selected thread's changes, one collapsible section per
//! file, rows virtualized (every row has the same height).

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Icon, IconName, Sizable as _, spinner::Spinner};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::sidebar::TITLEBAR_HEIGHT;
use super::thread_view::mono_font;
use super::{ToggleDiff, Workspace};
use crate::model::diff::{
    DiffRow, DiffScope, DiffState, FileDiff, FileStatus, LineKind, ParsedDiff, flatten,
};
use crate::theme::{ActiveTokens as _, Tokens};

pub(crate) const MIN_DIFF_WIDTH: f32 = 320.;
const DEFAULT_DIFF_WIDTH: f32 = 560.;
const ROW_HEIGHT: f32 = 22.;

/// What the panel scrolls over: the parsed files and their flattened rows.
#[derive(Default, Clone)]
pub(crate) struct DiffRows {
    pub diff: std::sync::Arc<ParsedDiff>,
    pub rows: Rc<Vec<DiffRow>>,
}

pub(crate) fn default_width() -> Pixels {
    px(DEFAULT_DIFF_WIDTH)
}

impl Workspace {
    pub fn diff_open(&self) -> bool {
        self.diff_open
    }

    /// (Re)loads the selected thread's diff for the current scope.
    pub(super) fn load_diff(&mut self) {
        if let Some(thread) = self.state.selected().cloned() {
            let command = self.state.diffs_mut().load(&thread);
            self.execute(command);
        }
    }

    /// Opens the panel on the selected thread (scripted setups, screenshots).
    pub fn show_diff(&mut self, cx: &mut Context<Self>) {
        if !self.diff_open || self.right_view != super::tasks_panel::RightView::Changes {
            self.diff_open = true;
            self.right_view = super::tasks_panel::RightView::Changes;
            self.load_diff();
            cx.notify();
        }
    }

    pub(super) fn toggle_diff(&mut self, _: &ToggleDiff, _: &mut Window, cx: &mut Context<Self>) {
        self.diff_open = !self.diff_open;
        if self.diff_open {
            // The shortcut and the Changes button open Changes, whatever the panel showed last.
            self.right_view = super::tasks_panel::RightView::Changes;
            self.load_diff();
        }
        cx.notify();
    }

    fn set_diff_scope(&mut self, scope: DiffScope, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected().cloned() {
            let command = self.state.diffs_mut().set_scope(&thread, scope);
            self.execute(command);
            cx.notify();
        }
    }

    pub(super) fn render_diff_panel(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.diff_open {
            return None;
        }
        if self.right_view == super::tasks_panel::RightView::Tasks {
            return self.render_tasks_panel(cx);
        }
        let tokens = *cx.tokens();
        let thread = self.state.selected()?.clone();
        let diffs = self.state.diffs();
        let scope = diffs.scope(&thread);
        let turns = diffs.turn_count(&thread);
        let state = diffs.state(&thread).cloned();

        let (summary, body): (String, AnyElement) = match &state {
            None | Some(DiffState::Loading) => (
                String::new(),
                centered(Spinner::new().color(tokens.muted_foreground), &tokens),
            ),
            Some(DiffState::Failed(message)) => (
                String::new(),
                centered(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .max_w(px(360.))
                        .child(
                            div()
                                .text_sm()
                                .text_color(tokens.muted_foreground)
                                .child(message.clone()),
                        )
                        .child(
                            Button::new("diff-retry")
                                .outline()
                                .small()
                                .label("Retry")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.load_diff();
                                    cx.notify();
                                })),
                        ),
                    &tokens,
                ),
            ),
            Some(DiffState::Loaded(parsed)) if parsed.files.is_empty() => (
                String::new(),
                centered(
                    div()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child("No changes"),
                    &tokens,
                ),
            ),
            Some(DiffState::Loaded(parsed)) => {
                let additions: u32 = parsed.files.iter().map(|f| f.additions).sum();
                let deletions: u32 = parsed.files.iter().map(|f| f.deletions).sum();
                let summary = format!(
                    "{} file{}  +{additions} −{deletions}{}",
                    parsed.files.len(),
                    if parsed.files.len() == 1 { "" } else { "s" },
                    if parsed.truncated {
                        "  (truncated)"
                    } else {
                        ""
                    }
                );
                let collapsed = |path: &str| self.state.diffs().is_collapsed(&thread, path);
                let rows = flatten(&parsed.files, &collapsed);
                let count = rows.len();
                self.diff_rows = DiffRows {
                    diff: parsed.clone(),
                    rows: Rc::new(rows),
                };
                let list = uniform_list(
                    "diff-rows",
                    count,
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        let tokens = *cx.tokens();
                        let data = this.diff_rows.clone();
                        range
                            .filter_map(|ix| {
                                let row = data.rows.get(ix)?;
                                Some(render_row(ix, row, &data.diff.files, &tokens, cx))
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.diff_scroll)
                .size_full();
                (
                    summary,
                    div().flex_1().min_h_0().child(list).into_any_element(),
                )
            }
        };

        let scope_label = match scope {
            DiffScope::FullThread => "All turns".to_owned(),
            DiffScope::Turn(n) => format!("Turn {n}"),
        };
        let entity = cx.entity().downgrade();
        let scope_picker = Button::new("diff-scope")
            .ghost()
            .small()
            .label(scope_label)
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                let mut scopes = vec![(DiffScope::FullThread, "All turns".to_owned())];
                scopes.extend(
                    (1..=turns)
                        .rev()
                        .map(|n| (DiffScope::Turn(n), format!("Turn {n}"))),
                );
                for (option, label) in scopes {
                    let entity = entity.clone();
                    menu = menu.item(PopupMenuItem::new(label).checked(option == scope).on_click(
                        move |_, _, cx| {
                            let _ = entity.update(cx, |this, cx| this.set_diff_scope(option, cx));
                        },
                    ));
                }
                menu
            });
        let icon_button = |id: &'static str, icon: IconName| {
            div()
                .id(id)
                .test_support()
                .cursor_pointer()
                .p_1()
                .rounded_md()
                .text_color(tokens.muted_foreground)
                .hover(|s| s.bg(tokens.accent))
                .child(Icon::new(icon).small())
        };
        let toggle_thread = thread.clone();
        let working = self.state.active_task_count(&thread);
        let header = right_panel_header(
            self.right_tabs(working, &tokens, cx),
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(scope_picker)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(summary),
                )
                .child(
                    icon_button("diff-collapse-all", IconName::ChevronsUpDown).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.state.diffs_mut().toggle_all(&toggle_thread);
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button("diff-refresh", IconName::RefreshCw).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.load_diff();
                            cx.notify();
                        },
                    )),
                ),
            cx,
        );
        Some(right_panel_shell(self.diff_width, header, body, cx))
    }
}

/// The right panel's title bar: its view switch, what the view puts beside it, and the close
/// button.
pub(super) fn right_panel_header(
    tabs: impl IntoElement,
    middle: impl IntoElement,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let tokens = *cx.tokens();
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .h(px(TITLEBAR_HEIGHT))
        .px_3()
        .border_b_1()
        .border_color(tokens.border)
        .window_control_area(WindowControlArea::Drag)
        .child(tabs)
        .child(middle)
        .child(
            div()
                .id("diff-close")
                .test_support()
                .cursor_pointer()
                .p_1()
                .rounded_md()
                .text_color(tokens.muted_foreground)
                .hover(|s| s.bg(tokens.accent))
                .child(Icon::new(IconName::Close).small())
                .on_click(
                    cx.listener(|this, _, window, cx| this.toggle_diff(&ToggleDiff, window, cx)),
                ),
        )
        .into_any_element()
}

/// The right panel's frame: the drag handle on its left border, the header and the view.
pub(super) fn right_panel_shell(
    width: Pixels,
    header: impl IntoElement,
    body: impl IntoElement,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let tokens = *cx.tokens();
    div()
        .id("diff-panel")
        .test_support()
        .flex()
        .flex_row()
        .flex_none()
        .w(width)
        .h_full()
        .border_l_1()
        .border_color(tokens.border)
        .bg(tokens.background)
        .child(
            // Drag handle straddling the left border.
            div()
                .id("diff-resize")
                .flex_none()
                .w(px(5.))
                .ml(px(-3.))
                .h_full()
                .cursor_col_resize()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.resizing_diff = true;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(header)
                .child(body),
        )
        .into_any_element()
}

fn centered(child: impl IntoElement, _: &Tokens) -> AnyElement {
    div()
        .flex()
        .flex_1()
        .items_center()
        .justify_center()
        .p_4()
        .child(child)
        .into_any_element()
}

fn status_badge(status: FileStatus, tokens: &Tokens) -> (&'static str, Hsla) {
    match status {
        FileStatus::Added => ("A", tokens.success_foreground),
        FileStatus::Deleted => ("D", tokens.error_foreground),
        FileStatus::Renamed => ("R", tokens.info),
        FileStatus::Binary => ("B", tokens.muted_foreground),
        FileStatus::Modified => ("M", tokens.warning_foreground),
    }
}

fn render_row(
    ix: usize,
    row: &DiffRow,
    files: &[FileDiff],
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let base = div()
        .id(ElementId::named_usize("diff-row", ix))
        .flex()
        .flex_row()
        .items_center()
        .h(px(ROW_HEIGHT))
        .w_full();
    let mono = |d: Div| d.font_family(mono_font()).text_size(px(12.));
    match row {
        DiffRow::File { index, collapsed } => {
            let file = &files[*index];
            let (badge, color) = status_badge(file.status, tokens);
            let path = file.path.clone();
            let open_path = file.path.clone();
            let deleted = file.status == FileStatus::Deleted;
            let title = match &file.old_path {
                Some(old) => format!("{old} → {}", file.path),
                None => file.path.clone(),
            };
            base.h(px(ROW_HEIGHT + 8.))
                .gap_2()
                .px_3()
                .mt(px(if *index == 0 { 0. } else { 6. }))
                .bg(tokens.muted)
                .border_y_1()
                .border_color(tokens.border)
                .cursor_pointer()
                .hover(|s| s.bg(tokens.accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(thread) = this.state.selected().cloned() {
                        this.state.diffs_mut().toggle_collapsed(&thread, &path);
                        cx.notify();
                    }
                }))
                .child(
                    Icon::new(if *collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .xsmall()
                    .text_color(tokens.muted_foreground),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(color)
                        .child(badge),
                )
                .child(mono(div()).flex_1().min_w_0().truncate().child(title))
                // Open the file in a tab (a deleted file has nothing to open).
                .when(!deleted, |d| {
                    d.child(
                        div()
                            .id(ElementId::named_usize("diff-open-file", ix))
                            .test_support()
                            .flex_none()
                            .p_0p5()
                            .rounded_sm()
                            .text_color(tokens.muted_foreground)
                            .hover(|s| s.bg(tokens.border).text_color(tokens.foreground))
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new("Open file")
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_file(&open_path, cx);
                            }))
                            .child(Icon::new(IconName::ExternalLink).xsmall()),
                    )
                })
                .when(file.additions > 0, |d| {
                    d.child(
                        mono(div())
                            .text_color(tokens.success_foreground)
                            .child(format!("+{}", file.additions)),
                    )
                })
                .when(file.deletions > 0, |d| {
                    d.child(
                        mono(div())
                            .text_color(tokens.error_foreground)
                            .child(format!("−{}", file.deletions)),
                    )
                })
                .into_any_element()
        }
        DiffRow::Note { file } => {
            let note = match files[*file].status {
                FileStatus::Binary => "Binary file changed",
                FileStatus::Renamed => "Renamed without changes",
                _ => "No textual changes",
            };
            base.px_4()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(note)
                .into_any_element()
        }
        DiffRow::Hunk { file, hunk } => base
            .font_family(mono_font())
            .text_size(px(12.))
            .px_3()
            .bg(tokens.info.opacity(0.08))
            .text_color(tokens.muted_foreground)
            .overflow_hidden()
            .whitespace_nowrap()
            .child(files[*file].hunks[*hunk].header.clone())
            .into_any_element(),
        DiffRow::Line { file, hunk, line } => {
            let l = &files[*file].hunks[*hunk].lines[*line];
            let (bg, sign, fg) = match l.kind {
                LineKind::Added => (
                    Some(tokens.success.opacity(0.13)),
                    "+",
                    tokens.success_foreground,
                ),
                LineKind::Removed => (
                    Some(tokens.error.opacity(0.13)),
                    "−",
                    tokens.error_foreground,
                ),
                LineKind::Context => (None, " ", tokens.foreground),
                LineKind::Marker => (None, " ", tokens.muted_foreground),
            };
            let number = |n: Option<u32>| {
                mono(div())
                    .flex_none()
                    .w(px(40.))
                    .pr_2()
                    .text_right()
                    .text_color(tokens.muted_foreground.opacity(0.7))
                    .child(n.map(|n| n.to_string()).unwrap_or_default())
            };
            base.font_family(mono_font())
                .text_size(px(12.))
                .when_some(bg, |d, bg| d.bg(bg))
                .child(number(l.old_no))
                .child(number(l.new_no))
                .child(div().flex_none().w(px(14.)).text_color(fg).child(sign))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .when(l.kind == LineKind::Marker, |d| d.italic())
                        .child(l.text.replace('\t', "    ")),
                )
                .into_any_element()
        }
    }
}
