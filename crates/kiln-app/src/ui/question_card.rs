//! The card above the composer for an agent's pending questions (`user_input_request`).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::question::{Question, answered_by_one_pick, is_option_selected};
use crate::model::{ItemKind, QuestionState, RequestId, TranscriptItem};
use crate::theme::{ActiveTokens as _, Tokens};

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

    /// Drops the inputs of questions that have been answered, dismissed or left.
    fn prune_question_inputs(&mut self) {
        let asked: Vec<_> = self
            .state
            .pending_question()
            .into_iter()
            .chain(self.state.child_requests().iter().map(|r| r.item))
            .filter_map(|item| match &item.kind {
                ItemKind::Question { request_id, .. } => Some(request_id.clone()),
                _ => None,
            })
            .collect();
        self.question_inputs
            .retain(|(request, _), _| asked.contains(request));
    }

    /// A question nothing waits on, in the timeline: its choices as buttons. The composer
    /// stays free for a typed reply.
    pub(super) fn render_message_question(
        &mut self,
        request: &RequestId,
        questions: &[Question],
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lone = answered_by_one_pick(questions);
        let mut body = div().flex().flex_col().gap_2();
        for question in questions {
            let draft = self.state.question_draft(request, &question.id).cloned();
            let mut options = div().flex().flex_wrap().gap_2();
            for (ix, option) in question.options.iter().enumerate() {
                let value = option.answer_value().to_owned();
                let selected = is_option_selected(question, draft.as_ref(), &value);
                let (rid, qid) = (request.clone(), question.id.clone());
                let id = format!("message-question-{}-{}-{ix}", request.as_str(), question.id);
                options = options.child(
                    Button::new(SharedString::from(id))
                        .small()
                        .map(|b| if selected { b.primary() } else { b.outline() })
                        .label(option.label.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let command = this.state.pick_question_option(&rid, &qid, &value);
                            if command.is_some() {
                                this.after_local_transcript_edit();
                                this.execute(command);
                            }
                            cx.notify();
                        })),
                );
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(div().text_sm().child(question.question.clone()))
                    .child(options),
            );
        }
        let (submit, dismiss) = (request.clone(), request.clone());
        let ready = self.state.question_ready(request);
        body.child(
            div()
                .flex()
                .gap_2()
                .when(!lone, |d| {
                    d.child(
                        Button::new(SharedString::from(format!(
                            "message-question-submit-{}",
                            request.as_str()
                        )))
                        .primary()
                        .xsmall()
                        .label("Submit answers")
                        .disabled(!ready)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let command = this.state.submit_question(&submit);
                            this.after_local_transcript_edit();
                            this.execute(command);
                            cx.notify();
                        })),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!(
                        "message-question-dismiss-{}",
                        request.as_str()
                    )))
                    .ghost()
                    .xsmall()
                    .label("Dismiss question")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let command = this.state.dismiss_question(&dismiss);
                        this.after_local_transcript_edit();
                        this.execute(command);
                        cx.notify();
                    })),
                ),
        )
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.card)
        .into_any_element()
    }

    pub(super) fn render_question_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let item = self.state.pending_question()?.clone();
        self.question_card(&item, None, window, cx)
    }

    /// What the open thread's children wait on the user for, above the composer as in T3.
    pub(super) fn render_child_requests(
        &mut self,
        tokens: &Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let requests: Vec<_> = self
            .state
            .child_requests()
            .into_iter()
            .map(|request| (request.title, request.item.clone()))
            .collect();
        if requests.is_empty() {
            return None;
        }
        let cards: Vec<_> = requests
            .iter()
            .filter_map(|(title, item)| match item.kind {
                ItemKind::Approval { .. } => {
                    self.approval_card(item, Some(title), tokens, window, cx)
                }
                _ => self.question_card(item, Some(title), window, cx),
            })
            .collect();
        let max_height = px(440.).min(window.viewport_size().height * 0.5);
        Some(
            div()
                .id("child-requests")
                .test_support()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .w_full()
                .max_h(max_height)
                .overflow_y_scroll()
                .children(cards)
                .into_any_element(),
        )
    }

    /// A question of the open thread, or with `from`, the title of the child thread asking.
    fn question_card(
        &mut self,
        item: &TranscriptItem,
        from: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let tokens = *cx.tokens();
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
        // A CLI takes answers alone; its question is left unanswered by stopping the turn.
        let asker = match from {
            None => self.state.selected().cloned(),
            Some(_) => self.state.question_thread(request_id),
        };
        let dismissable = asker.is_none_or(|id| !self.state.runs_in_terminal(&id));
        self.prune_question_inputs();
        // Cards are told apart by their request, as two can ask questions of the same id.
        let scope = match from {
            None => String::new(),
            Some(_) => format!("child-{}-", request_id.as_str()),
        };
        let title = match (from, questions.len()) {
            (None, 1) => "The agent has a question".to_owned(),
            (None, _) => "The agent has some questions".to_owned(),
            (Some(from), 1) => format!("{from} has a question"),
            (Some(from), _) => format!("{from} has some questions"),
        };

        let mut body = div()
            .id(SharedString::from(format!("{scope}question-body")))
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
            .child(title.clone());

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
                let id = SharedString::from(format!("{scope}q-{}-opt-{ix}", question.id));
                let focus = window
                    .use_keyed_state(id.clone(), cx, |_, cx| cx.focus_handle().tab_stop(true))
                    .read(cx)
                    .clone();
                block = block.child(
                    div()
                        .id(id)
                        .test_support()
                        .track_focus(&focus)
                        .tab_stop(true)
                        .role(if question.multi_select {
                            Role::CheckBox
                        } else {
                            Role::RadioButton
                        })
                        .aria_label(match from {
                            None => option.label.clone(),
                            Some(from) => format!("{from}: {}", option.label),
                        })
                        .aria_toggled(if selected {
                            Toggled::True
                        } else {
                            Toggled::False
                        })
                        .focus_visible(|s| s.border_2().border_color(tokens.primary))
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
        let card_id = match from {
            None => "question-card".to_owned(),
            Some(_) => format!("child-question-card-{}", request_id.as_str()),
        };
        let card = div()
            .id(SharedString::from(card_id))
            .test_support()
            .flex_none()
            .when_some(from, |d, _| d.role(Role::Group).aria_label(title.clone()))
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
                    .children(dismissable.then(|| {
                        Button::new(SharedString::from(format!("{scope}question-dismiss")))
                            .outline()
                            .small()
                            .label("Dismiss")
                            .when_some(from, |button, from| {
                                button.accessibility_label(format!("Dismiss {from}'s question"))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let command = this.state.dismiss_question(&dismiss_id);
                                this.after_local_transcript_edit();
                                this.execute(command);
                                cx.notify();
                            }))
                    }))
                    .child(
                        Button::new(SharedString::from(format!("{scope}question-submit")))
                            .primary()
                            .small()
                            .label("Submit")
                            .when_some(from, |button, from| {
                                button.accessibility_label(format!("Submit answer to {from}"))
                            })
                            .disabled(!ready)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let command = this.state.submit_question(&submit_id);
                                this.after_local_transcript_edit();
                                this.execute(command);
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element(),
        )
    }
}
