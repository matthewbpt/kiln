//! Composer: pending-approval card, multi-line input, model/mode pickers,
//! send/stop.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::{CONTENT_MAX_WIDTH, code_block};
use crate::model::{
    ApprovalDecision, ComposerAction, ItemKind, ModelSelection, ProviderKind, RuntimeMode,
};
use crate::theme::{ActiveTokens as _, Tokens};

impl Workspace {
    pub(super) fn render_composer(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        let action = self.state.composer_action();
        let model = self.state.composer_model();
        let mode = self.state.composer_runtime_mode().unwrap_or_default();
        let entity = cx.entity().downgrade();

        let model_label = model
            .as_ref()
            .map(|m| format!("{} · {}", m.provider.label(), m.model))
            .unwrap_or_else(|| "Model".into());
        let current_model = model.clone();
        let model_picker = Button::new("model-picker")
            .ghost()
            .small()
            .icon(IconName::Bot)
            .label(model_label)
            .dropdown_caret(true)
            .dropdown_menu({
                let entity = entity.clone();
                move |mut menu, _, _| {
                    for provider in ProviderKind::ALL {
                        menu = menu.label(provider.label());
                        for model in provider.models() {
                            let selection = ModelSelection {
                                provider,
                                model: model.to_string(),
                            };
                            let checked = current_model.as_ref() == Some(&selection);
                            let entity = entity.clone();
                            menu = menu.item(PopupMenuItem::new(*model).checked(checked).on_click(
                                move |_, _, cx| {
                                    let selection = selection.clone();
                                    let _ = entity.update(cx, |this, cx| {
                                        this.state.set_composer_model(selection);
                                        cx.notify();
                                    });
                                },
                            ));
                        }
                    }
                    menu
                }
            });

        let mode_picker = Button::new("mode-picker")
            .ghost()
            .small()
            .icon(if mode == RuntimeMode::FullAccess {
                IconName::Asterisk
            } else {
                IconName::Eye
            })
            .label(mode.label())
            .dropdown_caret(true)
            .dropdown_menu({
                let entity = entity.clone();
                move |mut menu, _, _| {
                    for option in RuntimeMode::ALL {
                        let entity = entity.clone();
                        menu = menu.item(
                            PopupMenuItem::new(option.label())
                                .checked(option == mode)
                                .on_click(move |_, _, cx| {
                                    let _ = entity.update(cx, |this, cx| {
                                        this.state.set_composer_runtime_mode(option);
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                }
            });

        let primary = match action {
            ComposerAction::Stop => Button::new("stop")
                .icon(IconName::Square)
                .small()
                .danger()
                .tooltip("Stop")
                .on_click(cx.listener(|this, _, _, cx| this.stop_turn(cx)))
                .into_any_element(),
            ComposerAction::Send { enabled } => Button::new("send")
                .icon(IconName::ArrowUp)
                .small()
                .primary()
                .disabled(!enabled)
                .tooltip("Send (Enter)")
                .on_click(cx.listener(|this, _, window, cx| this.submit_composer(window, cx)))
                .into_any_element(),
        };

        let card = div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(CONTENT_MAX_WIDTH))
            .rounded_xl()
            .border_1()
            .border_color(tokens.input)
            .bg(tokens.card)
            .shadow_sm()
            .child(
                div().px_2().pt_2().child(
                    Textarea::new(&self.composer)
                        .aria_label("Message")
                        .appearance(false)
                        .bordered(false),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pb_2()
                    .child(model_picker)
                    .child(mode_picker)
                    .child(div().flex_1())
                    .child(primary),
            );

        div()
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .gap_2()
            .px_6()
            .pb_4()
            .when_some(self.render_approval_card(&tokens, cx), |d, c| d.child(c))
            .child(card)
    }

    fn render_approval_card(
        &self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let item = self.state.pending_approval()?;
        let ItemKind::Approval {
            request_id,
            summary,
            detail,
            ..
        } = &item.kind
        else {
            return None;
        };
        let (approve_id, deny_id) = (request_id.clone(), request_id.clone());
        Some(
            div()
                .id("approval-card")
                .flex()
                .flex_col()
                .gap_2()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .p_3()
                .rounded_xl()
                .border_1()
                .border_color(tokens.warning.opacity(0.4))
                .bg(tokens.warning_surface)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.warning_foreground)
                        .child(Icon::new(IconName::TriangleAlert).small())
                        .child("Approval required"),
                )
                .child(div().text_sm().child(summary.clone()))
                .when(!detail.is_empty(), |d| d.child(code_block(detail, tokens)))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("deny")
                                .outline()
                                .small()
                                .label("Deny")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let cmd = this
                                        .state
                                        .respond_to_approval(&deny_id, ApprovalDecision::Deny);
                                    this.after_local_transcript_edit();
                                    this.execute(cmd);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("approve")
                                .primary()
                                .small()
                                .label("Approve")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let cmd = this.state.respond_to_approval(
                                        &approve_id,
                                        ApprovalDecision::Approve,
                                    );
                                    this.after_local_transcript_edit();
                                    this.execute(cmd);
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }
}
