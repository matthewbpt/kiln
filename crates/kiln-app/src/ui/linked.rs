//! A task running on another machine, read over the link (T3's `LinkedThreadPane`).
//!
//! The thread is drawn by the same transcript list every thread uses. Nothing else of a thread
//! is here: there is no composer (a bar saying the thread is read-only stands where it would
//! be), no git, files or terminal, because this client never connects to the machine. A failed
//! read says why and offers to try again; what was read stays up through it.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, spinner::Spinner};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::model_picker::provider_mark;
use super::sidebar::TITLEBAR_HEIGHT;
use super::thread_view::{CONTENT_MAX_WIDTH, chip, status_pill};
use super::window_frame::claim_press;
use crate::model::subagent_bar::SubagentBar;
use crate::model::{LinkedHistory, ThreadId, ThreadShell, ThreadStatus};
use crate::theme::{ActiveTokens as _, Tokens};

impl Workspace {
    /// The main view of a stand-in thread: header, transcript, and the read-only bar.
    pub(super) fn render_linked_main(
        &mut self,
        thread: &ThreadShell,
        cx: &mut Context<Self>,
    ) -> Div {
        let tokens = *cx.tokens();
        let id = thread.id.clone();
        let Some(linked) = self.state.linked(&id).cloned() else {
            return div();
        };
        let status = if linked.read.working {
            ThreadStatus::Running
        } else {
            ThreadStatus::Idle
        };
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .h(px(TITLEBAR_HEIGHT))
            .px_4()
            .border_b_1()
            .border_color(tokens.border)
            .children(
                self.back_to_parent(&id, &tokens, cx)
                    .map(|back| claim_press(div().flex().flex_none().child(back))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w(px(200.))
                    .child(
                        div()
                            .id("thread-title")
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(thread.title.clone()),
                    )
                    .child(div().flex_none().child(status_pill(status, &tokens))),
            )
            .child(div().flex_1())
            .child(chip(
                IconName::Network,
                format!("Thread on {}", linked.label),
                &tokens,
            ));
        let header = self.main_title_strip(header, cx);

        let failure = self.state.linked_failure(&id);
        let unread = self.state.linked_unread(&id);
        let body: AnyElement = if unread {
            // Nothing read yet: the failure, or the wait.
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .p_6()
                .child(match &failure {
                    Some(failure) => div()
                        .w_full()
                        .max_w(px(CONTENT_MAX_WIDTH))
                        .child(self.failure_alert(&id, failure, true, &tokens, cx))
                        .into_any_element(),
                    None => div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child(Spinner::new().small())
                        .child(format!("Reading from {}…", linked.label))
                        .into_any_element(),
                })
                .into_any_element()
        } else {
            let list = list(
                self.transcript.clone(),
                cx.processor(|this, ix: usize, window, cx| this.render_item(ix, window, cx)),
            )
            .size_full();
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .children(self.load_earlier_strip(&id, &tokens, cx))
                .child(
                    div()
                        .id("transcript")
                        .relative()
                        .text_size(px(14.))
                        .line_height(px(22.))
                        .flex_1()
                        .min_h_0()
                        .child(list),
                )
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(tokens.background)
            .child(header)
            .children(self.render_thread_find(&id, &tokens, cx))
            .children(self.render_citation_notice(&tokens, cx))
            .child(body)
            .when(!unread, |d| {
                d.children(failure.as_ref().map(|failure| {
                    div()
                        .flex()
                        .flex_none()
                        .justify_center()
                        .px_6()
                        .pb_2()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(CONTENT_MAX_WIDTH))
                                .child(self.failure_alert(&id, failure, false, &tokens, cx)),
                        )
                }))
            })
            .child(self.read_only_bar(&id, &tokens))
    }

    /// "Load earlier turns": a real T3 server sends a window of the newest turns first.
    fn load_earlier_strip(
        &self,
        id: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let linked = self.state.linked(id)?;
        if !linked.read.more_history && linked.read.history != LinkedHistory::Failed {
            return None;
        }
        let (label, message) = match linked.read.history {
            LinkedHistory::Loading => ("Loading earlier turns…", None),
            LinkedHistory::Failed => ("Try again", Some("Could not load earlier turns.")),
            LinkedHistory::Idle => ("Load earlier turns", None),
        };
        let loading = linked.read.history == LinkedHistory::Loading;
        let id = id.clone();
        Some(
            div()
                .id("load-earlier-linked")
                .test_support()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .gap_2()
                .py_1()
                .border_b_1()
                .border_color(tokens.border)
                .text_xs()
                .text_color(tokens.muted_foreground)
                .children(message)
                .child(
                    Button::new("load-earlier-linked-button")
                        .ghost()
                        .small()
                        .label(label)
                        .disabled(loading)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(command) = this.state.load_earlier_linked(&id) {
                                this.backend.execute(command);
                            }
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// The failure in the user's words, with a way to ask again when asking can help.
    fn failure_alert(
        &self,
        id: &ThreadId,
        failure: &kiln_client::linked::Failure,
        unread: bool,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = id.clone();
        let (accent, surface) = if failure.retryable {
            (tokens.warning_foreground, tokens.warning_surface)
        } else {
            (tokens.error_foreground, tokens.error_surface)
        };
        div()
            .id("linked-failure")
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .w_full()
            .p_3()
            .rounded_xl()
            .border_1()
            .border_color(accent.opacity(0.4))
            .bg(surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(accent)
                    .child(Icon::new(IconName::TriangleAlert).small())
                    .child(failure.title.clone()),
            )
            .child(
                div()
                    .text_sm()
                    .child(if unread || failure.detail.is_empty() {
                        failure.detail.clone()
                    } else {
                        format!("{} Showing what was read before.", failure.detail)
                    }),
            )
            .when(failure.retryable, |d| {
                d.child(
                    div().flex().child(
                        Button::new("linked-retry")
                            .small()
                            .label("Try again")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(command) = this.state.retry_linked(&id) {
                                    this.backend.execute(command);
                                }
                                cx.notify();
                            })),
                    ),
                )
            })
            .into_any_element()
    }

    /// Stands where the composer would: the thread takes no messages from here.
    fn read_only_bar(&self, id: &ThreadId, tokens: &Tokens) -> Div {
        let line = self.state.linked_status_line(id).unwrap_or_default();
        read_only_composer_bar(
            "linked-read-only",
            tokens,
            [
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(Icon::new(IconName::Eye).small())
                    .child("Read-only")
                    .into_any_element(),
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(line)
                    .into_any_element(),
            ],
        )
    }

    /// Stands where the composer would on a subagent its provider runs (T3's
    /// `ProviderSubagentBar`): what runs it, how it is going, and the way back to the parent.
    pub(super) fn subagent_bar(
        &self,
        bar: &SubagentBar,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let lead = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .text_sm()
            .child(provider_mark(
                Some(bar.provider),
                px(16.),
                tokens.foreground,
            ))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(bar.model.clone()),
            )
            .children(bar.effort.clone().map(|effort| {
                div()
                    .flex_none()
                    .text_color(tokens.muted_foreground)
                    .child(effort)
            }))
            .child(
                // Seen, not read: the status line below says it without the ticking clock.
                div()
                    .flex_none()
                    .text_color(tokens.muted_foreground)
                    .child(bar.status(chrono::Utc::now())),
            );
        let parent = bar.parent.clone();
        let parts = [
            lead.into_any_element(),
            div()
                .id("subagent-bar-status")
                .test_support()
                .role(gpui::Role::Status)
                .aria_label(bar.announcement())
                .size_0()
                .overflow_hidden()
                .into_any_element(),
            div()
                .flex_none()
                .text_sm()
                .text_color(tokens.muted_foreground)
                .child("Runs on its own")
                .into_any_element(),
        ];
        let open_parent = parent.map(|parent| {
            Button::new("subagent-open-parent")
                .ghost()
                .small()
                .icon(IconName::ArrowLeft)
                .label("Open parent")
                .tab_stop(true)
                .accessibility_label("Open parent")
                .on_click(
                    cx.listener(move |this, _, window, cx| this.select_thread(&parent, window, cx)),
                )
                .into_any_element()
        });
        read_only_composer_bar("subagent-bar", tokens, parts.into_iter().chain(open_parent))
    }
}

/// A bar standing where the composer would (T3's `ReadOnlyComposerBar`): a bordered strip, as
/// wide as the composer, holding `parts` in a row.
pub(super) fn read_only_composer_bar(
    id: &'static str,
    tokens: &Tokens,
    parts: impl IntoIterator<Item = AnyElement>,
) -> Div {
    div()
        .flex()
        .flex_none()
        .justify_center()
        .px_6()
        .pt_1()
        .pb_5()
        .child(
            div()
                .id(id)
                .test_support()
                .flex()
                .items_center()
                .gap_3()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .px_4()
                .py_3()
                .rounded_xl()
                .border_1()
                .border_color(tokens.input)
                .children(parts),
        )
}
