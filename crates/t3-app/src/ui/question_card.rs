//! The card above the composer for an agent's pending questions (`user_input_request`).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::question::{Question, is_option_selected};
use crate::model::{ItemKind, QuestionState, RequestId};
use crate::theme::ActiveTokens as _;

impl Workspace {
    fn question_input(
        &mut self,
        request: &RequestId,
        question: &Question,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let key = (request.clone(), question.id.clone());
        if let Some((input, _)) = self.question_inputs.get(&key) {
            return input.clone();
        }
        let placeholder = if question.options.is_empty() {
            "Your answer"
        } else {
            "Or type your own answer"
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let (request_id, question_id) = key.clone();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value().to_string();
                    this.state
                        .set_question_custom(&request_id, &question_id, &text);
                    cx.notify();
                }
            },
        );
        self.question_inputs
            .insert(key, (input.clone(), subscription));
        input
    }

    pub(super) fn render_question_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let tokens = *cx.tokens();
        let item = self.state.pending_question()?.clone();
        let ItemKind::Question {
            request_id,
            questions,
            state: QuestionState::Pending,
            ..
        } = &item.kind
        else {
            return None;
        };
        let ready = self.state.question_ready(request_id);
        // Inputs of answered or dismissed questions are not needed any more.
        self.question_inputs
            .retain(|(request, _), _| request == request_id);

        let mut body = div()
            .id("question-body")
            .flex()
            .flex_col()
            .gap_3()
            .min_h_0()
            .overflow_y_scroll();
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .child(
                Icon::new(IconName::CircleAlert)
                    .small()
                    .text_color(tokens.primary),
            )
            .child(if questions.len() == 1 {
                "The agent has a question"
            } else {
                "The agent has some questions"
            });

        for question in questions {
            let input = self.question_input(request_id, question, window, cx);
            let draft = self.state.question_draft(request_id, &question.id).cloned();
            let mut block = div()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(tokens.muted_foreground)
                        .child(question.header.to_uppercase()),
                )
                .child(div().text_sm().child(question.question.clone()));
            for (ix, option) in question.options.iter().enumerate() {
                let value = option.answer_value().to_owned();
                let selected = is_option_selected(question, draft.as_ref(), &value);
                let (rid, qid) = (request_id.clone(), question.id.clone());
                let input = input.clone();
                block = block.child(
                    div()
                        .id(SharedString::from(format!("q-{}-opt-{ix}", question.id)))
                        .test_support()
                        .flex()
                        .items_start()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .border_1()
                        .cursor_pointer()
                        .border_color(if selected {
                            tokens.primary
                        } else {
                            tokens.border
                        })
                        .bg(if selected {
                            tokens.primary.opacity(0.08)
                        } else {
                            tokens.card
                        })
                        .hover(|s| s.bg(tokens.accent))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.state.toggle_question_option(&rid, &qid, &value);
                            // Picking an option replaces any typed answer.
                            input.update(cx, |i, cx| i.set_value("", window, cx));
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex_none()
                                .mt(px(2.))
                                .size(px(14.))
                                .rounded(if question.multi_select {
                                    px(3.)
                                } else {
                                    px(7.)
                                })
                                .border_1()
                                .border_color(if selected {
                                    tokens.primary
                                } else {
                                    tokens.input
                                })
                                .when(selected, |d| d.bg(tokens.primary))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(selected, |d| {
                                    d.child(
                                        Icon::new(IconName::Check)
                                            .size_2()
                                            .text_color(tokens.primary_foreground),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(div().text_sm().child(option.label.clone()))
                                .when(!option.description.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .text_xs()
                                            .text_color(tokens.muted_foreground)
                                            .child(option.description.clone()),
                                    )
                                }),
                        ),
                );
            }
            if question.allows_custom() {
                block = block.child(Input::new(&input));
            }
            body = body.child(block);
        }

        let (submit_id, dismiss_id) = (request_id.clone(), request_id.clone());
        let card = div()
            .id("question-card")
            .test_support()
            .flex()
            .flex_col()
            .gap_3()
            .w_full()
            .max_w(px(CONTENT_MAX_WIDTH))
            .max_h(px(440.))
            .p_3()
            .rounded_xl()
            .border_1()
            .border_color(tokens.primary.opacity(0.35))
            .bg(tokens.card)
            .child(header)
            .child(body);
        Some(
            card.child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("question-dismiss")
                            .outline()
                            .small()
                            .label("Dismiss")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let command = this.state.dismiss_question(&dismiss_id);
                                this.after_local_transcript_edit();
                                this.execute(command);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("question-submit")
                            .primary()
                            .small()
                            .label("Submit")
                            .disabled(!ready)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let command = this.state.submit_question(&submit_id);
                                this.after_local_transcript_edit();
                                this.execute(command);
                                cx.notify();
                            })),
                    ),
            ),
        )
    }
}
