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
use crate::model::catalog::{OptionDescriptor, OptionRow};
use crate::model::{ApprovalDecision, ComposerAction, ItemKind, OptionValue, RuntimeMode};
use crate::theme::{ActiveTokens as _, Tokens};

impl Workspace {
    pub(super) fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        self.sync_composer_menu(cx);
        let action = self.state.composer_action();
        let running = self.state.composer_running();
        let model = self.state.composer_model();
        let mode = self.state.composer_runtime_mode().unwrap_or_default();
        let entity = cx.entity().downgrade();

        let catalog = self.state.composer_catalog().clone();
        let model_label = model
            .as_ref()
            .map(|m| format!("{} · {}", catalog.provider_label(m), catalog.model_label(m)))
            .unwrap_or_else(|| "Model".into());
        let groups = catalog.picker(model.as_ref());
        let model_picker = Button::new("model-picker")
            .ghost()
            .small()
            .icon(IconName::Bot)
            .label(model_label)
            .dropdown_caret(true)
            .dropdown_menu({
                let entity = entity.clone();
                move |mut menu, _, _| {
                    for group in &groups {
                        menu = menu.label(group.label.clone());
                        if let Some(note) = group.note.as_ref().filter(|_| !group.usable) {
                            menu = menu.label(format!("Unavailable: {note}"));
                        }
                        for model in &group.models {
                            let (instance_id, slug) =
                                (group.instance_id.clone(), model.slug.clone());
                            let entity = entity.clone();
                            menu = menu.item(
                                PopupMenuItem::new(model.name.clone())
                                    .checked(model.selected)
                                    .disabled(!group.usable)
                                    .on_click(move |_, _, cx| {
                                        let (instance_id, slug) =
                                            (instance_id.clone(), slug.clone());
                                        let _ = entity.update(cx, |this, cx| {
                                            this.pick_composer_model(&instance_id, &slug, cx);
                                        });
                                    }),
                            );
                        }
                    }
                    menu
                }
            });
        let option_pickers: Vec<AnyElement> = model
            .as_ref()
            .map(|m| catalog.option_rows(m))
            .unwrap_or_default()
            .into_iter()
            .map(|row| render_option_picker(row, entity.clone()))
            .collect();

        let drafting = self.state.is_drafting();
        let mode_picker = runtime_mode_button(mode, entity.clone());

        let stop = Button::new("stop")
            .icon(IconName::Square)
            .small()
            .danger()
            .tooltip("Stop")
            .on_click(cx.listener(|this, _, _, cx| this.stop_turn(cx)));
        let editing_queued = self.state.editing_queued().is_some();
        let primary = match action {
            ComposerAction::Stop => stop.into_any_element(),
            ComposerAction::Send { enabled } => {
                // While the agent works, sending queues or steers (the setting says which;
                // ⌘/Ctrl-click does the other) and Stop stays beside it.
                let tooltip = if editing_queued {
                    "Save queued message (Enter)".to_owned()
                } else if running {
                    let first = crate::model::queue::resolve_send_mode(
                        true,
                        self.state.follow_up(),
                        false,
                        self.state.composer_can_steer(),
                    );
                    let (this_way, other) = if first == crate::model::SendMode::Steer {
                        ("Steer message (Enter)", "Queue")
                    } else {
                        ("Queue message (Enter)", "Steer")
                    };
                    if self.state.composer_can_steer() {
                        format!("{this_way} · {other} with {}-Enter", modifier_label())
                    } else {
                        this_way.to_owned()
                    }
                } else {
                    "Send (Enter)".to_owned()
                };
                let send = Button::new("send")
                    .icon(IconName::ArrowUp)
                    .small()
                    .primary()
                    .disabled(!enabled)
                    .tooltip(tooltip)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let alternate = window.modifiers().secondary(cx);
                        this.submit_composer_with(alternate, window, cx)
                    }));
                if running && !editing_queued {
                    div()
                        .flex()
                        .gap_1()
                        .child(stop)
                        .child(send)
                        .into_any_element()
                } else {
                    send.into_any_element()
                }
            }
        };
        let usage_chip = self
            .state
            .selected_thread()
            .map(|t| t.id.clone())
            .filter(|_| !self.state.is_drafting())
            .and_then(|id| self.usage_chip(&id, cx));
        let usage_strip = self.render_usage_strip(cx);
        let usage_banner = self.render_usage_limit_banner(cx);
        let background_work = self.render_background_work(cx);
        let queue = self.render_queue(cx);
        let editing_banner = self.render_queue_editing(cx);
        let menu = self.render_composer_menu(cx);
        let menu_open = menu.is_some();

        let strip = self.render_composer_attachments(cx);
        let card = div()
            .id("composer-card")
            .test_support()
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(CONTENT_MAX_WIDTH))
            .rounded_xl()
            .border_1()
            .border_color(tokens.input)
            .bg(tokens.card)
            .shadow_sm()
            // Files dropped from the desktop become attachments.
            .drag_over::<ExternalPaths>({
                let highlight = tokens.primary;
                move |style, _, _, _| style.border_color(highlight)
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.attach_paths(paths.paths().to_vec(), cx);
            }))
            .when(menu_open, |card| {
                card.key_context("ComposerMenu")
                    .on_action(cx.listener(Self::composer_menu_next))
                    .on_action(cx.listener(Self::composer_menu_previous))
                    .on_action(cx.listener(Self::composer_menu_accept))
                    .on_action(cx.listener(Self::composer_menu_dismiss))
            })
            .when_some(menu, |card, menu| card.child(menu))
            .when_some(editing_banner, |card, banner| card.child(banner))
            .when_some(strip, |card, strip| card.child(strip))
            .child(
                div().px_2().pt_2().child(
                    Textarea::new(&self.composer)
                        .token(|context, _, cx| super::composer_menu::mention_chip(context, cx))
                        .aria_label("Message")
                        .appearance(false)
                        .bordered(false)
                        .on_paste({
                            let entity = entity.clone();
                            move |clipboard, _, cx| {
                                entity
                                    .update(cx, |this, cx| this.paste_attachments(clipboard, cx))
                                    .unwrap_or(false)
                            }
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pb_2()
                    .child(super::attachments::attach_button(cx))
                    .child(model_picker)
                    .children(option_pickers)
                    .when(!drafting, |d| d.child(mode_picker))
                    .child(div().flex_1())
                    .children(usage_chip)
                    .child(primary),
            );

        // Full width, so the card fills the page up to its maximum: a parent that centres its
        // children would otherwise shrink the whole composer to the width of its contents.
        div()
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .w_full()
            .gap_2()
            .px_6()
            .pb_4()
            .when_some(self.render_question_card(window, cx), |d, c| d.child(c))
            .when_some(self.render_secret_card(window, cx), |d, c| d.child(c))
            .when_some(self.render_link_card(window, cx), |d, c| d.child(c))
            .when_some(self.render_approval_card(&tokens, cx), |d, c| d.child(c))
            .when_some(queue, |d, q| d.child(q))
            .when_some(background_work, |d, b| d.child(b))
            .when_some(usage_banner, |d, b| d.child(b))
            .when_some(usage_strip, |d, s| d.child(s))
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

/// The key that does the other of queue and steer.
fn modifier_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl"
    }
}

/// The runtime-mode dropdown ("Full access", …). Inside the composer card for a thread; under it
/// on the new-thread page.
pub(super) fn runtime_mode_button(
    mode: RuntimeMode,
    entity: WeakEntity<Workspace>,
) -> impl IntoElement {
    Button::new("mode-picker")
        .ghost()
        .small()
        .icon(if mode == RuntimeMode::FullAccess {
            IconName::Asterisk
        } else {
            IconName::Eye
        })
        .label(mode.label())
        .dropdown_caret(true)
        .dropdown_menu(move |mut menu, _, _| {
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
        })
}

/// One per-model option (reasoning effort, fast mode, …): a dropdown of choices or a toggle.
fn render_option_picker(row: OptionRow, entity: WeakEntity<Workspace>) -> AnyElement {
    match row.descriptor {
        OptionDescriptor::Select { id, label, choices } => {
            let current = match &row.current {
                OptionValue::Choice(c) => c.clone(),
                OptionValue::Flag(_) => String::new(),
            };
            let current_label = choices
                .iter()
                .find(|c| c.id == current)
                .map_or(current.clone(), |c| c.label.clone());
            Button::new(SharedString::from(format!("option-{id}")))
                .ghost()
                .small()
                .label(format!("{label}: {current_label}"))
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    for choice in &choices {
                        let (id, choice_id) = (id.clone(), choice.id.clone());
                        let entity = entity.clone();
                        menu = menu.item(
                            PopupMenuItem::new(choice.label.clone())
                                .checked(choice.id == current)
                                .on_click(move |_, _, cx| {
                                    let (id, choice_id) = (id.clone(), choice_id.clone());
                                    let _ = entity.update(cx, |this, cx| {
                                        this.state.set_composer_option(
                                            &id,
                                            OptionValue::Choice(choice_id),
                                        );
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                })
                .into_any_element()
        }
        OptionDescriptor::Flag { id, label, .. } => {
            let on = row.current == OptionValue::Flag(true);
            let button = Button::new(SharedString::from(format!("option-{id}")))
                .ghost()
                .small()
                .label(format!("{label}: {}", if on { "On" } else { "Off" }))
                .on_click(move |_, _, cx| {
                    let id = id.clone();
                    let _ = entity.update(cx, |this, cx| {
                        this.pick_composer_option(&id, OptionValue::Flag(!on), cx);
                    });
                });
            button.into_any_element()
        }
    }
}
