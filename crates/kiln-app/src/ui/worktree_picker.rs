use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::{WorktreeChoice, WorktreeSelection};
use crate::theme::ActiveTokens as _;

const ROW_HEIGHT: f32 = 48.;

pub(super) struct WorktreePickerState {
    input: Entity<InputState>,
    selected: usize,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl Workspace {
    pub(super) fn open_worktree_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.draft_worktrees_open() {
            return;
        }
        let Some(command) = self.state.open_draft_worktrees() else {
            return;
        };
        self.backend.execute(command);
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search by branch or folder…"));
        let subscription =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => {
                        if let Some(open) = &mut this.worktree_picker {
                            open.selected = 0;
                            open.scroll.scroll_to_item(0);
                        }
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        if let Some(open) = &this.worktree_picker
                            && let Some(picker) = this
                                .state
                                .draft_worktree_picker(&open.input.read(cx).value())
                            && let Some(index) = active_row(&picker.choices, open.selected)
                        {
                            this.confirm_worktree(&picker.choices[index].checkout, cx);
                        }
                    }
                    _ => {}
                },
            );
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.worktree_picker = Some(WorktreePickerState {
            input,
            selected: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn close_worktree_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let command = self.state.close_draft_worktrees();
        self.execute(command);
        if self.worktree_picker.take().is_some() && self.state.is_drafting() {
            self.composer.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn confirm_worktree(&mut self, checkout: &WorktreeSelection, cx: &mut Context<Self>) {
        let command = self.state.pick_draft_worktree(checkout);
        self.execute(command);
        cx.notify();
    }

    pub(super) fn move_worktree_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(open) = &mut self.worktree_picker else {
            return;
        };
        let Some(picker) = self
            .state
            .draft_worktree_picker(&open.input.read(cx).value())
        else {
            return;
        };
        let Some(active) = active_row(&picker.choices, open.selected) else {
            return;
        };
        let next = if delta < 0 {
            (0..active)
                .rev()
                .find(|&index| !picker.choices[index].preparing)
        } else {
            (active + 1..picker.choices.len()).find(|&index| !picker.choices[index].preparing)
        };
        if let Some(next) = next {
            open.selected = next;
            open.scroll.scroll_to_item(next);
            cx.notify();
        }
    }

    pub(super) fn render_worktree_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.worktree_picker.as_ref()?;
        let query = open.input.read(cx).value();
        let picker = self.state.draft_worktree_picker(&query)?;
        let tokens = *cx.tokens();
        let active = active_row(&picker.choices, open.selected);
        let rows = picker.choices.iter().enumerate().map(|(index, row)| {
            let checkout = row.checkout.clone();
            let usage = usage(row);
            div()
                .id(("draft-worktree-row", index))
                .test_support()
                .role(gpui::Role::Button)
                .aria_label(format!(
                    "Worktree {} at {}, {usage}",
                    checkout.branch, checkout.path
                ))
                .flex()
                .flex_col()
                .justify_center()
                .flex_none()
                .h(px(ROW_HEIGHT))
                .px_3()
                .rounded_md()
                .text_sm()
                .when(row.preparing, |d| d.text_color(tokens.muted_foreground))
                .when(!row.preparing, |d| {
                    d.cursor_pointer()
                        .when(Some(index) == active, |d| d.bg(tokens.accent))
                        .hover(|s| s.bg(tokens.accent))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.confirm_worktree(&checkout, cx)),
                        )
                })
                .child(div().truncate().child(row.checkout.branch.clone()))
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .truncate()
                        .child(format!("{} · {usage}", row.checkout.path)),
                )
        });
        let status = if let Some(error) = picker.error {
            Some(error)
        } else if picker.loading {
            Some("Loading worktrees…".to_owned())
        } else if picker.confirming {
            Some("Confirming worktree…".to_owned())
        } else if picker.choices.is_empty() {
            Some(
                if query.trim().is_empty() {
                    "No other worktrees"
                } else {
                    "No matching worktrees"
                }
                .into(),
            )
        } else {
            None
        };
        let card = div()
            .id("draft-worktree-picker")
            .test_support()
            .key_context("Palette")
            .flex()
            .flex_col()
            .w(px(480.))
            .max_w_full()
            .p_2()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Input::new(&open.input)
                    .id("draft-worktree-search")
                    .aria_label("Search worktrees by branch or folder")
                    .appearance(false)
                    .bordered(false),
            )
            .child(div().h(px(1.)).my_1().bg(tokens.border))
            .child(
                div()
                    .id("draft-worktree-list")
                    .flex()
                    .flex_col()
                    .max_h(px(8. * ROW_HEIGHT))
                    .overflow_y_scroll()
                    .track_scroll(&open.scroll)
                    .children(rows),
            )
            .when_some(status, |d, status| {
                d.child(
                    div()
                        .id("draft-worktree-status")
                        .test_support()
                        .px_3()
                        .py_2()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child(status),
                )
            });
        Some(
            backdrop(
                "draft-worktree-backdrop",
                px(96.),
                card,
                cx.listener(|this, _, window, cx| this.close_worktree_picker(window, cx)),
            )
            .into_any_element(),
        )
    }
}

fn active_row(choices: &[WorktreeChoice], selected: usize) -> Option<usize> {
    if choices.get(selected).is_some_and(|row| !row.preparing) {
        Some(selected)
    } else {
        choices.iter().position(|row| !row.preparing)
    }
}

fn usage(row: &WorktreeChoice) -> String {
    let count = row.threads;
    let noun = if count == 1 { "thread" } else { "threads" };
    let status = if row.preparing {
        ", still being set up"
    } else if row.running {
        ", running"
    } else {
        ""
    };
    format!("{count} {noun}{status}")
}
