//! "Edit from here": rewinding a thread to before one of its messages (T3's `RevertConfirmHost`),
//! and opening a turn's diff from the transcript.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::diff::DiffScope;
use crate::model::{ItemId, PanelView};
use crate::theme::ActiveTokens as _;

impl Workspace {
    /// The pencil on a user message: asks whether to take the files back too.
    pub(super) fn begin_revert(&mut self, message: &ItemId, cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        self.state.begin_revert(&thread, message);
        cx.notify();
    }

    /// Scripted setups and screenshots: the question for the Nth user message of the thread.
    pub fn begin_revert_for_screenshot(&mut self, nth_message: usize, cx: &mut Context<Self>) {
        let message = self.state.selected().and_then(|thread| {
            self.state
                .transcript(thread)
                .items()
                .iter()
                .filter(|item| matches!(item.kind, crate::model::ItemKind::UserMessage { .. }))
                .nth(nth_message)
                .map(|item| item.id.clone())
        });
        if let Some(message) = message {
            self.begin_revert(&message, cx);
        }
    }

    /// Scripted setups and screenshots: "View diff" of a turn.
    pub fn open_turn_diff_for_screenshot(&mut self, turn: u64, cx: &mut Context<Self>) {
        self.open_turn_diff(turn, cx);
    }

    pub(super) fn close_revert(&mut self, cx: &mut Context<Self>) {
        self.state.cancel_revert();
        cx.notify();
    }

    /// Rewinds the thread and puts the message back in the composer.
    pub(super) fn accept_revert(
        &mut self,
        restore_files: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let command = self.state.confirm_revert(restore_files);
        if command.is_none() {
            self.close_revert(cx);
            return;
        }
        self.execute(command);
        let draft = self.state.draft().to_string();
        // The message comes back with its file mentions as chips.
        self.set_composer_text(&draft, window, cx);
        self.composer.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// "View diff" under a turn: the changes view on that turn.
    pub(super) fn open_turn_diff(&mut self, turn: u64, cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        let command = self
            .state
            .diffs_mut()
            .set_scope(&thread, DiffScope::Turn(turn));
        self.execute(command);
        self.show_right_panel(PanelView::Changes, cx);
    }

    pub(super) fn render_revert(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let pending = self.state.pending_revert().expect("dialog is open").clone();
        let files_enabled = pending.files_enabled();
        let why_not = if pending.can_restore_files {
            "This turn has no snapshot to restore files from."
        } else {
            "Restoring files needs a worktree of this thread's own."
        };
        let card = div()
            .id("revert-dialog")
            .flex()
            .flex_col()
            .gap_2()
            .w(px(460.))
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(pending.title()),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(pending.description()),
            )
            .when(!files_enabled, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(why_not),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("revert-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.close_revert(cx))),
                    )
                    .child(
                        Button::new("revert-files")
                            .outline()
                            .danger()
                            .small()
                            .label("Revert files too")
                            .disabled(!files_enabled)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.accept_revert(true, window, cx)
                            })),
                    )
                    .child(
                        Button::new("revert-keep")
                            .primary()
                            .small()
                            .label("Revert and keep changes")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.accept_revert(false, window, cx)
                            })),
                    ),
            );
        backdrop(
            "revert-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, _, cx| this.close_revert(cx)),
        )
    }
}
