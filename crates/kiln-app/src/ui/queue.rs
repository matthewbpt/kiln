//! Messages waiting behind a running agent, above the composer (T3's `QueuedRunsControl`), the
//! banner while one is being edited, and the *Follow-up behavior* setting. The rules and state
//! are `model::queue` and `model::composer_state`.

use gpui_kit::assets::IconName as FileIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::{Command, FollowUp, QueuedMessage};
use crate::theme::{ActiveTokens as _, Tokens};

/// A longer queue shows its first messages and a button that shows the rest (T3 shows three).
const VISIBLE_ROWS: usize = 3;

impl Workspace {
    /// The queued messages of the open thread, or nothing when there are none.
    pub(super) fn render_queue(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let queue = self.state.queue().clone();
        if queue.is_empty() || self.state.is_drafting() {
            return None;
        }
        let tokens = *cx.tokens();
        let editing = self.state.editing_queued().map(|e| e.run_id.clone());
        let hidden = queue.messages.len().saturating_sub(VISIBLE_ROWS);
        let shown = if self.queue_expanded {
            queue.messages.len()
        } else {
            VISIBLE_ROWS.min(queue.messages.len())
        };
        let rows: Vec<AnyElement> = queue
            .messages
            .iter()
            .take(shown)
            .map(|message| {
                self.queue_row(
                    message,
                    editing.as_deref() == Some(message.run_id.as_str()),
                    queue.can_promote,
                    queue.can_send_now,
                    &tokens,
                    cx,
                )
            })
            .collect();
        Some(
            div()
                .id("queued-messages")
                .test_support()
                .flex()
                .flex_col()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .rounded_xl()
                .border_1()
                .border_color(tokens.border)
                .bg(tokens.card)
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(Icon::new(FileIcon::ListEnd).xsmall())
                        .child(format!(
                            "{} queued{}",
                            queue.messages.len(),
                            if queue.held {
                                " · waiting for you to send one"
                            } else {
                                ""
                            }
                        )),
                )
                .children(rows)
                .when(hidden > 0, |d| {
                    d.child(
                        Button::new("queue-show-more")
                            .ghost()
                            .small()
                            .label(if self.queue_expanded {
                                "Show fewer".to_owned()
                            } else {
                                format!("Show {hidden} more")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.queue_expanded = !this.queue_expanded;
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn queue_row(
        &mut self,
        message: &QueuedMessage,
        editing: bool,
        can_promote: bool,
        can_send_now: bool,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let run_id = message.run_id.clone();
        let key = |what: &str| SharedString::from(format!("queued-{what}-{run_id}"));
        // Mentions read as file names, as in the conversation.
        let (shown, _) = crate::model::composer_menu::mentions_as_names(&message.text);
        let first_line = shown
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .to_owned();
        let extra = message.attachments.len();
        let action_button = |what: &'static str, icon: FileIcon, tip: &'static str| {
            Button::new(key(what))
                .ghost()
                .xsmall()
                .icon(Icon::new(icon))
                .tooltip(tip)
        };
        div()
            .id(key("row"))
            .test_support()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .border_t_1()
            .border_color(tokens.border)
            .when(editing, |d| d.bg(tokens.accent))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .child(first_line)
                    .when(extra > 0, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child(format!(
                                    "  +{extra} file{}",
                                    if extra == 1 { "" } else { "s" }
                                )),
                        )
                    }),
            )
            .child(action_button("edit", FileIcon::Pencil, "Edit").on_click({
                let run_id = run_id.clone();
                cx.listener(move |this, _, window, cx| this.edit_queued(&run_id, window, cx))
            }))
            .when(can_promote, |d| {
                d.child(
                    action_button(
                        "steer",
                        FileIcon::CornerDownRight,
                        "Steer into the running turn",
                    )
                    .on_click({
                        let run_id = run_id.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.run_queue_command(
                                |thread_id, run_id| Command::SteerQueuedRun { thread_id, run_id },
                                &run_id,
                                cx,
                            )
                        })
                    }),
                )
            })
            .when(can_send_now, |d| {
                d.child(
                    action_button("send-now", FileIcon::Play, "Send now").on_click({
                        let run_id = run_id.clone();
                        cx.listener(move |this, _, _, cx| {
                            this.run_queue_command(
                                |thread_id, run_id| Command::StartQueuedRun { thread_id, run_id },
                                &run_id,
                                cx,
                            )
                        })
                    }),
                )
            })
            .child(action_button("remove", FileIcon::X, "Remove").on_click({
                let run_id = run_id.clone();
                cx.listener(move |this, _, window, cx| {
                    // Removing the message being edited ends the edit.
                    if this
                        .state
                        .editing_queued()
                        .is_some_and(|e| e.run_id == run_id)
                    {
                        this.cancel_queued_edit(window, cx);
                    }
                    this.run_queue_command(
                        |thread_id, run_id| Command::CancelQueuedRun { thread_id, run_id },
                        &run_id,
                        cx,
                    )
                })
            }))
            .into_any_element()
    }

    fn run_queue_command(
        &mut self,
        command: impl FnOnce(crate::model::ThreadId, String) -> Command,
        run_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_id) = self.state.selected().cloned() {
            self.backend.execute(command(thread_id, run_id.to_owned()));
        }
        cx.notify();
    }

    /// Puts a queued message in the composer to be edited; Enter then saves it.
    pub(super) fn edit_queued(
        &mut self,
        run_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(text) = self.state.begin_edit_queued(run_id) {
            self.set_composer_text(&text, window, cx);
            self.composer.focus_handle(cx).focus(window, cx);
            // The caret goes to the end of the text.
            let end = text.len();
            self.composer
                .update(cx, |composer, cx| composer.set_selected_range(end..end, cx));
        }
        cx.notify();
    }

    /// Stops editing a queued message: the composer gets its own draft back.
    pub(super) fn cancel_queued_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.state.cancel_edit_queued() {
            self.set_composer_text(&draft, window, cx);
        }
        cx.notify();
    }

    /// The strip above the card while a queued message is being edited.
    pub(super) fn render_queue_editing(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.state.editing_queued()?;
        let tokens = *cx.tokens();
        Some(
            div()
                .id("queued-editing")
                .test_support()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(Icon::new(IconName::Info).xsmall())
                .child(div().flex_1().child("Editing a queued message"))
                .child(
                    Button::new("queued-edit-cancel")
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.cancel_queued_edit(window, cx)),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The *Follow-up behavior* section of Settings (T3's `followUpBehavior`).
    pub(super) fn render_follow_up_setting(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let current = self.state.follow_up();
        div()
            .id("settings-follow-up")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted_foreground)
                    .child("MESSAGES"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().child("Follow-up behavior"))
                            .child(div().text_xs().text_color(tokens.muted_foreground).child(
                                "What Enter does while the agent is working. \
                                         ⌘/Ctrl-Enter does the other.",
                            )),
                    )
                    .children(FollowUp::ALL.into_iter().map(|option| {
                        let button =
                            Button::new(SharedString::from(format!("follow-up-{}", option.wire())))
                                .small()
                                .label(option.label())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.set_follow_up(option);
                                    this.save_preferences(cx);
                                    cx.notify();
                                }));
                        if option == current {
                            button.primary().into_any_element()
                        } else {
                            button.outline().into_any_element()
                        }
                    })),
            )
    }

    /// Puts `text` in the composer with the caret at its end and focus there (the screenshot
    /// example: `--compose`).
    pub fn compose_for_screenshot(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.set_draft(text);
        self.set_composer_text(text, window, cx);
        self.composer.focus_handle(cx).focus(window, cx);
        let end = text.len();
        self.composer
            .update(cx, |composer, cx| composer.set_selected_range(end..end, cx));
        cx.notify();
    }

    /// Shows the open thread working with two messages queued behind it (the screenshot
    /// example: `--queue`).
    pub fn queue_for_screenshot(&mut self, cx: &mut Context<Self>) {
        use crate::model::{SessionStatus, ThreadQueue, Update};
        let Some(thread_id) = self.state.selected().cloned() else {
            return;
        };
        if let Some(mut shell) = self.state.thread(&thread_id).cloned() {
            shell.session = Some(SessionStatus::Running);
            self.apply_update(Update::ThreadUpserted(shell), cx);
        }
        let message = |run: &str, text: &str| QueuedMessage {
            run_id: run.to_owned(),
            message_id: crate::model::ItemId::new(format!("m-{run}")),
            text: text.to_owned(),
            attachments: Vec::new(),
            context: None,
        };
        self.apply_update(
            Update::QueueLoaded {
                thread_id,
                queue: ThreadQueue {
                    messages: vec![
                        message(
                            "r1",
                            "Then run the whole workspace test suite and report failures",
                        ),
                        message("r2", "Update docs/PLAN.md with what changed"),
                    ],
                    can_promote: true,
                    ..ThreadQueue::default()
                },
            },
            cx,
        );
    }
}
