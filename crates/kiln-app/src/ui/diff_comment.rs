//! Commenting on lines of the changes view (spec: `docs/reference/selection-quotes.md`): the
//! line numbers are pressed, dragged or Shift-clicked to choose lines, or the arrow keys do;
//! the field under the diff takes the comment, and **Add to chat** puts both in the message as a
//! chip. The rules are `model::diff_comment`'s.
//!
//! The lines are captured when the field opens. What the agent or a refresh does to the diff
//! after that changes neither the comment being written nor one in a message.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::*;

use super::context_chips::{QUESTION_PENDING, diff_block};
use super::{
    CommentOnDiffLines, DiffLineNext, DiffLinePrevious, DiffLinesExtendDown, DiffLinesExtendUp,
    Workspace,
};
use crate::model::diff::{DiffLine, DiffScope, FileDiff, LineKind, ParsedDiff};
use crate::model::diff_comment::{LineSelection, line_index, step};
use crate::model::files::TabId;
use crate::model::{Excerpt, ReviewComment, ThreadId};
use crate::theme::Tokens;

/// The view's side of diff comments, by the thread whose changes they are about.
pub(super) struct DiffComments {
    threads: HashMap<ThreadId, Commenting>,
    drag: Rc<Cell<Drag>>,
    lines_focus: FocusHandle,
}

#[derive(Default)]
struct Commenting {
    selection: Option<Selected>,
    editor: Option<Editor>,
}

/// Lines selected in one diff. Another diff in its place has other lines.
struct Selected {
    scope: DiffScope,
    diff: Arc<ParsedDiff>,
    lines: LineSelection,
}

struct Editor {
    /// The lines as captured; what is said about them is in the field.
    captured: ReviewComment,
    field: Entity<TextareaState>,
    _changes: Subscription,
}

/// The left button, pressed on a line's numbers.
#[derive(Clone, Copy, Default, PartialEq)]
enum Drag {
    #[default]
    No,
    Pressed,
    /// It has reached another line since, so letting go is not a click.
    Moved,
}

impl DiffComments {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            threads: HashMap::new(),
            drag: Default::default(),
            lines_focus: cx.focus_handle().tab_stop(true),
        }
    }

    pub(super) fn forget(&mut self, thread: &ThreadId) {
        self.threads.remove(thread);
    }

    fn editor(&self, thread: &ThreadId) -> Option<&Editor> {
        self.threads.get(thread)?.editor.as_ref()
    }
}

/// A line of the diff as its number button needs it.
#[derive(Clone, Copy)]
pub(super) struct CommentLine {
    file: usize,
    line: usize,
    pub(super) selected: bool,
}

/// "Comment on added line 12 of sidebar.rs".
pub(super) fn line_name(file: &FileDiff, line: &DiffLine) -> String {
    let name = file.path.rsplit('/').next().unwrap_or(&file.path);
    let (kind, number) = match line.kind {
        LineKind::Added => ("added line", line.new_no),
        LineKind::Removed => ("removed line", line.old_no),
        _ => ("line", line.new_no),
    };
    format!("Comment on {kind} {} of {name}", number.unwrap_or_default())
}

impl Workspace {
    /// Keeps the thread's selection while the diff on show has the same lines.
    pub(super) fn sync_diff_selection(&mut self, thread: &ThreadId, diff: &Arc<ParsedDiff>) {
        let scope = self.state.diffs().scope(thread);
        let Some(commenting) = self.diff_comments.threads.get_mut(thread) else {
            return;
        };
        if let Some(selected) = &mut commenting.selection
            && !Arc::ptr_eq(&selected.diff, diff)
        {
            if selected.scope == scope && selected.diff == *diff {
                selected.diff = diff.clone();
            } else {
                commenting.selection = None;
                self.diff_comments.drag.set(Drag::No);
            }
        }
    }

    /// The lines selected in the open thread's diff.
    fn diff_selection(&self) -> Option<LineSelection> {
        let thread = self.state.selected()?;
        let selected = self.diff_comments.threads.get(thread)?.selection.as_ref()?;
        Some(selected.lines)
    }

    fn select_diff_lines(&mut self, lines: LineSelection, cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        let scope = self.state.diffs().scope(&thread);
        let diff = self.diff_rows.diff.clone();
        let commenting = self
            .diff_comments
            .threads
            .entry(thread.clone())
            .or_default();
        commenting.selection = Some(Selected { scope, diff, lines });
        // A comment being written is always about the lines shown as selected.
        if let Some(captured) = self.captured_selection(&thread)
            && let Some(commenting) = self.diff_comments.threads.get_mut(&thread)
            && let Some(editor) = &mut commenting.editor
        {
            editor.captured = captured;
        }
        cx.notify();
    }

    /// The line at a row of the diff, when it can be commented on.
    pub(super) fn comment_line(
        &self,
        file: usize,
        hunk: usize,
        line: usize,
    ) -> Option<CommentLine> {
        if !self.state.has_message_field() {
            return None;
        }
        let line = line_index(self.diff_rows.diff.files.get(file)?, hunk, line)?;
        let selected = self
            .diff_selection()
            .is_some_and(|lines| lines.contains(file, line));
        Some(CommentLine {
            file,
            line,
            selected,
        })
    }

    /// Makes the numbers of a line the button that comments on it.
    pub(super) fn line_numbers_button(
        &self,
        ix: usize,
        at: CommentLine,
        name: String,
        numbers: Div,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        numbers
            .id(ElementId::named_usize("diff-line", ix))
            .test_support()
            .role(Role::Button)
            .aria_label(name)
            .aria_selected(at.selected)
            .on_click(cx.listener(|this, _, window, cx| this.comment_on_selection(window, cx)))
            .cursor_pointer()
            .hover(|s| s.bg(tokens.primary.opacity(0.3)))
            .tooltip(|window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(
                    "Comment on this line. Drag or Shift-click for more lines.",
                )
                .build(window, cx)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let from = this.diff_selection().filter(|_| event.modifiers.shift);
                    let lines = from.map_or(LineSelection::at(at.file, at.line), |lines| {
                        lines.extended_to(at.file, at.line)
                    });
                    this.diff_comments.drag.set(Drag::Pressed);
                    this.select_diff_lines(lines, cx);
                }),
            )
    }

    /// The pointer is over a line: a drag that began on another of the file's reaches to it.
    pub(super) fn diff_line_hovered(
        &mut self,
        at: CommentLine,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        if self.diff_comments.drag.get() == Drag::No
            || event.pressed_button != Some(MouseButton::Left)
        {
            return;
        }
        let Some(lines) = self
            .diff_selection()
            .filter(|lines| lines.file == at.file && lines.head != at.line)
        else {
            return;
        };
        self.diff_comments.drag.set(Drag::Moved);
        self.select_diff_lines(lines.extended_to(at.file, at.line), cx);
    }

    /// Notices the end of a drag wherever the button is let go.
    fn diff_drag_end(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let drag = self.diff_comments.drag.clone();
        let this = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                        return;
                    }
                    if drag.take() == Drag::Moved {
                        let _ = this.update(cx, |this, cx| this.comment_on_selection(window, cx));
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    /// The diff's rows, taking the keys that choose lines.
    pub(super) fn commentable_lines(
        &self,
        thread: &ThreadId,
        rows: impl IntoElement,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let list = div().relative().flex_1().min_h_0().child(rows);
        if !self.state.has_message_field() {
            return list.into_any_element();
        }
        let selected = self
            .captured_selection(thread)
            .map_or("none selected".to_owned(), |c| {
                format!("{} selected", c.label)
            });
        list.id("diff-lines")
            .test_support()
            .key_context("DiffLines")
            .track_focus(&self.diff_comments.lines_focus)
            .tab_index(0)
            .role(Role::Group)
            .aria_label(format!("Changed lines, {selected}"))
            .aria_description(
                "Up and Down choose a line, with Shift more lines, and Enter comments on them.",
            )
            .border_1()
            .border_color(transparent_black())
            .focus_visible(|s| s.border_color(tokens.primary))
            .on_action(cx.listener(|this, _: &DiffLineNext, _, cx| this.step_diff(1, false, cx)))
            .on_action(
                cx.listener(|this, _: &DiffLinePrevious, _, cx| this.step_diff(-1, false, cx)),
            )
            .on_action(
                cx.listener(|this, _: &DiffLinesExtendDown, _, cx| this.step_diff(1, true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &DiffLinesExtendUp, _, cx| this.step_diff(-1, true, cx)),
            )
            .on_action(cx.listener(|this, _: &CommentOnDiffLines, window, cx| {
                this.comment_on_selection(window, cx)
            }))
            .child(self.diff_drag_end(cx))
            .into_any_element()
    }

    fn step_diff(&mut self, delta: isize, extend: bool, cx: &mut Context<Self>) {
        let from = self.diff_selection();
        let data = &self.diff_rows;
        let Some((lines, row)) = step(&data.rows, &data.diff, from, delta, extend) else {
            return;
        };
        self.diff_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        self.select_diff_lines(lines, cx);
    }

    /// The selected lines as they are now.
    fn captured_selection(&self, thread: &ThreadId) -> Option<ReviewComment> {
        let selected = self.diff_comments.threads.get(thread)?.selection.as_ref()?;
        let id = uuid::Uuid::new_v4().to_string();
        selected.lines.comment(&id, selected.scope, &selected.diff)
    }

    /// Opens the comment field for the selected lines. One already open moves to them with what
    /// was written.
    fn comment_on_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        let Some(captured) = self.captured_selection(&thread) else {
            return;
        };
        let commenting = self.diff_comments.threads.entry(thread).or_default();
        let field = match &mut commenting.editor {
            Some(editor) => {
                editor.captured = captured;
                editor.field.clone()
            }
            None => {
                let field = cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .auto_grow(2, 8)
                        .placeholder("Add a comment…")
                });
                let changes =
                    cx.subscribe_in(&field, window, |this, _, event, window, cx| match event {
                        InputEvent::Change => cx.notify(),
                        InputEvent::PressEnter {
                            secondary: true, ..
                        } => this.add_diff_comment(window, cx),
                        _ => {}
                    });
                commenting.editor = Some(Editor {
                    captured,
                    field: field.clone(),
                    _changes: changes,
                });
                field
            }
        };
        field.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Puts the lines and the comment on them in the message, as a chip at its caret.
    fn add_diff_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        let Some(editor) = self.diff_comments.editor(&thread) else {
            return;
        };
        let text = editor.field.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        if self.state.pending_question().is_some() {
            self.info = Some(QUESTION_PENDING.to_owned());
            cx.notify();
            return;
        }
        let comment = editor.captured.clone().with_text(&text);
        if !self.add_excerpt_to_chat(&thread, Excerpt::Review(comment), window, cx) {
            return;
        }
        self.diff_comments.forget(&thread);
        // The message may be behind an open file.
        self.activate_file_tab(&TabId::Chat, cx);
    }

    fn cancel_diff_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected().cloned() {
            self.diff_comments.forget(&thread);
        }
        self.diff_comments.lines_focus.focus(window, cx);
        cx.notify();
    }

    /// Escape in the comment field cancels it, and on the lines lets go of the selection.
    /// Whether it did either.
    pub(super) fn escape_diff_comment(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(thread) = self.state.selected().cloned() else {
            return false;
        };
        let in_field = self
            .diff_comments
            .editor(&thread)
            .is_some_and(|editor| editor.field.focus_handle(cx).is_focused(window));
        if in_field {
            self.cancel_diff_comment(window, cx);
            return true;
        }
        if !self.diff_comments.lines_focus.is_focused(window) {
            return false;
        }
        let commenting = self.diff_comments.threads.get_mut(&thread);
        let let_go = commenting.is_some_and(|c| c.selection.take().is_some());
        if let_go {
            cx.notify();
        }
        let_go
    }

    /// Under the diff: the comment being written, or what the selected lines can be used for.
    pub(super) fn render_diff_comment(
        &self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.state.has_message_field() {
            return None;
        }
        let panel = div()
            .flex()
            .flex_none()
            .p_2()
            .border_t_1()
            .border_color(tokens.border);
        let Some(editor) = self.diff_comments.editor(thread) else {
            let label = self.captured_selection(thread)?.label;
            return Some(
                panel
                    .id("diff-selection")
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .child(label.clone()),
                    )
                    .child(
                        Button::new("diff-comment-open")
                            .xsmall()
                            .outline()
                            .label("Comment")
                            .accessibility_label(format!("Comment on {label}"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.comment_on_selection(window, cx)
                            })),
                    )
                    .into_any_element(),
            );
        };
        let label = &editor.captured.label;
        let empty = editor.field.read(cx).value().trim().is_empty();
        let shortcut = if cfg!(target_os = "macos") {
            "⌘Enter to add"
        } else {
            "Ctrl+Enter to add"
        };
        Some(
            panel
                .id("diff-comment")
                .test_support()
                .role(Role::Group)
                .aria_label(format!("Diff comment, {label}"))
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(format!("{} · {}", label, editor.captured.section_title)),
                )
                .child(diff_block("diff-comment-excerpt", &editor.captured, tokens).max_h(px(120.)))
                .child(
                    Textarea::new(&editor.field)
                        .small()
                        .aria_label(format!("Comment on {label}")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child(shortcut),
                        )
                        .child(
                            Button::new("diff-comment-cancel")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .accessibility_label(format!("Cancel the comment on {label}"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_diff_comment(window, cx)
                                })),
                        )
                        .child(
                            Button::new("diff-comment-add")
                                .primary()
                                .xsmall()
                                .label("Add to chat")
                                .accessibility_label(format!("Add the comment on {label} to chat"))
                                .disabled(empty)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_diff_comment(window, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}
