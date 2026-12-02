//! The private card above the composer for an agent's `request_secret`. What the user types
//! stays in the inputs until Save sends it to the server (`secrets.answerRequest`); the thread
//! only ever learns the card's status.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::{SecretAnswer, SecretCard, SecretCardField};
use crate::theme::ActiveTokens as _;

impl Workspace {
    fn secret_input(
        &mut self,
        card: &SecretCard,
        ix: usize,
        field: &SecretCardField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let key = (card.turn_item_id.clone(), ix);
        if let Some((input, _)) = self.secret_inputs.get(&key) {
            return input.clone();
        }
        let placeholder = field
            .placeholder
            .clone()
            .unwrap_or_else(|| field.label.clone());
        let secret = field.secret;
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .masked(secret)
        });
        // Save is enabled once every value is typed.
        let subscription = cx.subscribe_in(&input, window, |_, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        self.secret_inputs
            .insert(key, (input.clone(), subscription));
        input
    }

    /// The values typed into `card`'s inputs, or `None` while one is empty.
    fn secret_values(&self, card: &SecretCard, cx: &App) -> Option<Vec<(Option<String>, String)>> {
        card.fields
            .iter()
            .enumerate()
            .map(|(ix, field)| {
                let (input, _) = self.secret_inputs.get(&(card.turn_item_id.clone(), ix))?;
                let value = input.read(cx).value().trim().to_owned();
                (!value.is_empty()).then(|| (field.name.clone(), value))
            })
            .collect()
    }

    fn answer_secret(&mut self, turn_item_id: &str, answer: SecretAnswer, cx: &mut Context<Self>) {
        let command = self.state.answer_secret(turn_item_id, answer);
        // The typed values go with the command and nowhere else.
        self.secret_inputs.retain(|(id, _), _| id != turn_item_id);
        self.after_local_transcript_edit();
        self.execute(command);
        cx.notify();
    }

    pub(super) fn render_secret_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let tokens = *cx.tokens();
        let card = self.state.pending_secret()?.clone();
        // Inputs of cards that closed are not needed any more.
        self.secret_inputs
            .retain(|(id, _), _| *id == card.turn_item_id);
        let mut inputs = div().flex().flex_col().gap_2();
        for (ix, field) in card.fields.iter().enumerate() {
            let input = self.secret_input(&card, ix, field, window, cx);
            inputs = inputs.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(card.fields.len() > 1 || field.name.is_some(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child(field.label.clone()),
                        )
                    })
                    .child(Input::new(&input).when(field.secret, |i| i.mask_toggle())),
            );
        }
        let ready = self.secret_values(&card, cx).is_some();
        let where_it_goes = if card.to_file {
            "Saved to a private file only the agent's commands read. It is not shown in the thread."
        } else {
            "Handed to the agent's tools once. It is not shown in the thread."
        };
        let (save_id, decline_id, url) = (
            card.turn_item_id.clone(),
            card.turn_item_id.clone(),
            card.url.clone(),
        );
        let save_card = card.clone();
        Some(
            div()
                .id("secret-card")
                .test_support()
                .flex()
                .flex_col()
                .gap_3()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .p_3()
                .rounded_xl()
                .border_1()
                .border_color(tokens.primary.opacity(0.35))
                .bg(tokens.card)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(Icon::new(IconName::Eye).small().text_color(tokens.primary))
                        .child(format!("The agent asks for {}", card.label)),
                )
                .child(div().text_sm().child(card.reason.clone()))
                .child(inputs)
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(where_it_goes),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .justify_end()
                        .gap_2()
                        .when_some(url, |d, url| {
                            d.child(
                                Button::new("secret-open-url")
                                    .outline()
                                    .small()
                                    .label("Open page")
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            )
                        })
                        .child(
                            Button::new("secret-decline")
                                .outline()
                                .small()
                                .label("Decline")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.answer_secret(&decline_id, SecretAnswer::Decline, cx);
                                })),
                        )
                        .child(
                            Button::new("secret-save")
                                .primary()
                                .small()
                                .label("Save")
                                .disabled(!ready)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(values) = this.secret_values(&save_card, cx) {
                                        this.answer_secret(
                                            &save_id,
                                            SecretAnswer::Save(values),
                                            cx,
                                        );
                                    }
                                })),
                        ),
                ),
        )
    }
}
