//! The card above the composer for an agent's `t3_environment_link` (T3's `LinkRequestCard`):
//! pick a machine (an existing link, or another address with a pairing code from that machine)
//! and the access, then Link, or Decline. The pairing code stays in its input until the answer
//! goes to the server (`peerLinks.answerRequest`); the thread only learns how the card ended.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::link_card::answer_from_form;
use crate::model::{LinkAccess, LinkAnswer, LinkCard, LinkStatus};
use crate::theme::ActiveTokens as _;

/// What the user has filled in on the open card.
pub(super) struct LinkCardForm {
    turn_item_id: String,
    /// The existing link chosen, by environment id; `None` is "another machine".
    chosen: Option<String>,
    address: Entity<InputState>,
    code: Entity<InputState>,
    access: LinkAccess,
    _subscriptions: [Subscription; 2],
}

impl Workspace {
    fn link_card_form(
        &mut self,
        card: &LinkCard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut LinkCardForm {
        if self
            .link_card_form
            .as_ref()
            .is_none_or(|form| form.turn_item_id != card.turn_item_id)
        {
            let address = cx.new(|cx| {
                let mut input =
                    InputState::new(window, cx).placeholder("https://machine.tailnet.ts.net");
                if let Some(url) = &card.url {
                    input = input.default_value(url.clone());
                }
                input
            });
            let code = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Paste the pairing code")
                    .masked(true)
            });
            // Link is enabled once the address and code are typed.
            let notify = |_: &mut Self,
                          _: &Entity<InputState>,
                          event: &InputEvent,
                          _: &mut Window,
                          cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            };
            let subscriptions = [
                cx.subscribe_in(&address, window, notify),
                cx.subscribe_in(&code, window, notify),
            ];
            let chosen = card
                .preselected(self.state.linked_environments())
                .map(|link| link.environment_id.clone());
            self.link_card_form = Some(LinkCardForm {
                turn_item_id: card.turn_item_id.clone(),
                chosen,
                address,
                code,
                access: card.initial_access(),
                _subscriptions: subscriptions,
            });
        }
        self.link_card_form.as_mut().expect("just set")
    }

    fn link_card_answer(&self, cx: &App) -> Option<LinkAnswer> {
        let form = self.link_card_form.as_ref()?;
        answer_from_form(
            form.chosen.as_deref(),
            &form.address.read(cx).value(),
            &form.code.read(cx).value(),
            form.access,
        )
    }

    fn answer_link_card(&mut self, turn_item_id: &str, answer: LinkAnswer, cx: &mut Context<Self>) {
        let command = self.state.answer_link_request(turn_item_id, answer);
        // The typed code goes with the command and nowhere else.
        self.link_card_form = None;
        self.after_local_transcript_edit();
        self.execute(command);
        cx.notify();
    }

    pub(super) fn render_link_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let tokens = *cx.tokens();
        let Some(card) = self.state.pending_link_request().cloned() else {
            self.link_card_form = None;
            return None;
        };
        let links: Vec<_> = self
            .state
            .linked_environments()
            .iter()
            .filter(|l| l.status != LinkStatus::Expired)
            .cloned()
            .collect();
        let title = card.title(&links);
        let form = self.link_card_form(&card, window, cx);
        let (chosen, access, address, code) = (
            form.chosen.clone(),
            form.access,
            form.address.clone(),
            form.code.clone(),
        );
        let ready = self.link_card_answer(cx).is_some();

        let machine = |id: Option<String>, label: String, detail: Option<String>| {
            let selected = chosen == id;
            let key = id.clone().unwrap_or_else(|| "other".into());
            div()
                .id(SharedString::from(format!("link-card-machine-{key}")))
                .test_support()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1p5()
                .rounded_lg()
                .border_1()
                .border_color(if selected {
                    tokens.primary
                } else {
                    tokens.border
                })
                .cursor_pointer()
                .text_sm()
                .child(
                    Icon::new(if id.is_some() {
                        IconName::Network
                    } else {
                        IconName::Plus
                    })
                    .small()
                    .text_color(tokens.muted_foreground),
                )
                .child(div().flex_1().truncate().child(label))
                .when_some(detail, |d, detail| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(detail),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = &mut this.link_card_form {
                        form.chosen = id.clone();
                    }
                    cx.notify();
                }))
        };
        let mut machines = div().flex().flex_col().gap_1();
        // An address the agent named is the machine; existing links only answer the others.
        if card.url.is_none() {
            for link in &links {
                machines = machines.child(machine(
                    Some(link.environment_id.clone()),
                    link.label.clone(),
                    Some(format!("Linked · {}", link.access.label())),
                ));
            }
        }
        machines = machines.child(machine(None, "Another machine".into(), None));

        let access_row =
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(LinkAccess::ALL.into_iter().map(|option| {
                    let button = Button::new(SharedString::from(format!(
                        "link-card-access-{}",
                        option.wire()
                    )))
                    .small()
                    .label(option.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(form) = &mut this.link_card_form {
                            form.access = option;
                        }
                        cx.notify();
                    }));
                    if option == access {
                        button.primary()
                    } else {
                        button.outline()
                    }
                }));
        let other = chosen.is_none();
        let (link_id, decline_id) = (card.turn_item_id.clone(), card.turn_item_id.clone());
        Some(
            div()
                .id("link-card")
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
                        .child(Icon::new(IconName::Network).small().text_color(tokens.primary))
                        .child(title),
                )
                .when(!card.reason.trim().is_empty(), |d| {
                    d.child(div().text_sm().child(card.reason.clone()))
                })
                .child(machines)
                .when(other, |d| {
                    d.child(Input::new(&address))
                        .child(Input::new(&code).mask_toggle())
                        .child(
                            div()
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child("Get a pairing code on that machine: Settings → Sharing & access → Link code. It goes straight to the link and is never shown in the thread."),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .child("What its agents may do from here"),
                        )
                        .child(access_row)
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child("Agents here can then launch, message and wait on threads there. Revoke it in that machine's Sharing & access."),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("link-card-decline")
                                .outline()
                                .small()
                                .label("Decline")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.answer_link_card(&decline_id, LinkAnswer::Decline, cx);
                                })),
                        )
                        .child(
                            Button::new("link-card-link")
                                .primary()
                                .small()
                                .label(if other { "Link" } else { "Use this link" })
                                .disabled(!ready)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(answer) = this.link_card_answer(cx) {
                                        this.answer_link_card(&link_id, answer, cx);
                                    }
                                })),
                        ),
                ),
        )
    }
}
