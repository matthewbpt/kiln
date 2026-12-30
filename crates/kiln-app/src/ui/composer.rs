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
use crate::model::{ApprovalDecision, ComposerAction, ItemKind, RuntimeMode, TranscriptItem};
use crate::theme::{ActiveTokens as _, Tokens};

/// The tallest the approval card gets, or half the window if that is less.
const APPROVAL_MAX_HEIGHT: f32 = 440.;

impl Workspace {
    /// Stops the open thread's turn.
    pub(super) fn stop_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("stop")
            .icon(IconName::Square)
            .small()
            .danger()
            .accessibility_label("Stop response")
            .tooltip("Stop")
            .on_click(cx.listener(|this, _, _, cx| this.stop_turn(cx)))
    }

    pub(super) fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        self.sync_composer_menu(cx);
        let action = self.state.composer_action();
        let running = self.state.composer_running();
        let mode = self.state.composer_runtime_mode().unwrap_or_default();
        let entity = cx.entity().downgrade();

        let model_picker =
            self.render_model_picker(super::model_picker::PickerTarget::Composer, cx);

        let drafting = self.state.is_drafting();
        let mode_picker = runtime_mode_button(mode, entity.clone());

        let stop = self.stop_button(cx);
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
                    .accessibility_label(tooltip.clone())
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
            .when(!menu_open && self.caret_touches_quote(cx), |card| {
                card.key_context("ComposerCitation")
                    .on_action(cx.listener(Self::edit_citation_at_caret))
            })
            .when_some(menu, |card, menu| card.child(menu))
            .when_some(editing_banner, |card, banner| card.child(banner))
            .when_some(self.render_composer_excerpt(&tokens, cx), |card, e| {
                card.child(e)
            })
            .children(self.render_comment_editor(&tokens, cx))
            .when_some(strip, |card, strip| card.child(strip))
            .child(
                div().px_2().pt_2().child(
                    Textarea::new(&self.composer)
                        .token(|context, _, cx| super::composer_menu::mention_chip(context, cx))
                        .on_token_click({
                            let entity = entity.clone();
                            move |event, window, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    this.open_composer_chip(event.token(), window, cx)
                                });
                            }
                        })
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
                    .children(self.render_draft_surface(&tokens, cx))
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
            .when_some(self.render_child_requests(&tokens, window, cx), |d, c| {
                d.child(c)
            })
            .when_some(self.render_question_card(window, cx), |d, c| d.child(c))
            .when_some(self.render_secret_card(window, cx), |d, c| d.child(c))
            .when_some(self.render_link_card(window, cx), |d, c| d.child(c))
            .when_some(self.render_approval_card(&tokens, window, cx), |d, c| {
                d.child(c)
            })
            .children(self.render_pending_handoff(&tokens))
            .when_some(queue, |d, q| d.child(q))
            .when_some(background_work, |d, b| d.child(b))
            .when_some(usage_banner, |d, b| d.child(b))
            .when_some(usage_strip, |d, s| d.child(s))
            .children(self.render_send_refusal(&tokens, cx))
            .child(card)
    }

    /// "Context handoff pending": the picked provider is not the one that ran last, so the next
    /// message hands the conversation over (T3's timeline footer).
    fn render_pending_handoff(&self, tokens: &Tokens) -> Option<AnyElement> {
        let handoff = self.state.pending_handoff()?;
        let label = format!(
            "Context handoff pending {}",
            self.state.composer_catalog().handoff_label(&handoff)
        );
        Some(
            div()
                .id("pending-handoff")
                .test_support()
                .role(Role::Status)
                .aria_label(label.clone())
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .child(super::thread_view::divider(
                    label,
                    tokens.muted_foreground,
                    tokens,
                ))
                .into_any_element(),
        )
    }

    /// Why the last message was refused, until it is sent again or dismissed.
    fn render_send_refusal(&self, tokens: &Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        let reason = self.state.send_refusal()?.to_owned();
        Some(
            div()
                .id("send-refusal")
                .test_support()
                .role(Role::Alert)
                .aria_label(reason.clone())
                .flex()
                .items_start()
                .gap_2()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .px_3()
                .py_2()
                .rounded_xl()
                .border_1()
                .border_color(tokens.error.opacity(0.3))
                .bg(tokens.error_surface)
                .text_sm()
                .text_color(tokens.error_foreground)
                .child(Icon::new(IconName::CircleAlert).small())
                .child(div().flex_1().min_w_0().child(reason))
                .child(
                    Button::new("dismiss-send-refusal")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .accessibility_label("Dismiss why the message was not sent")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.dismiss_send_refusal();
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_approval_card(
        &self,
        tokens: &Tokens,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let item = self.state.pending_approval()?;
        self.approval_card(item, None, tokens, window, cx)
    }

    /// An approval of the open thread, or with `from`, the title of the child thread asking.
    pub(super) fn approval_card(
        &self,
        item: &TranscriptItem,
        from: Option<&str>,
        tokens: &Tokens,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let ItemKind::Approval {
            request_id,
            summary,
            detail,
            app_name,
            options,
            unanswerable,
            ..
        } = &item.kind
        else {
            return None;
        };
        let default_options = [
            ("Deny", ApprovalDecision::Deny),
            ("Approve", ApprovalDecision::Approve),
        ];
        let buttons = default_options
            .into_iter()
            .filter(|_| options.is_empty())
            .chain(
                options
                    .iter()
                    .map(|option| (option.label.as_str(), option.decision)),
            )
            .enumerate()
            .map(|(index, (label, decision))| {
                let request = request_id.clone();
                // Cards are told apart by their request: a child can ask several times over.
                let id: ElementId = match from {
                    None => ("approval-choice", index).into(),
                    Some(_) => SharedString::from(format!(
                        "child-approval-choice-{}-{index}",
                        request_id.as_str()
                    ))
                    .into(),
                };
                Button::new(id)
                    .small()
                    .label(label.to_owned())
                    .when_some(from, |button, from| {
                        button.accessibility_label(format!("{label} {from}: {summary}"))
                    })
                    .disabled(unanswerable.is_some())
                    .when(decision == ApprovalDecision::Approve, |button| {
                        button.primary()
                    })
                    .when(decision != ApprovalDecision::Approve, |button| {
                        button.outline()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let cmd = this.state.respond_to_approval(&request, decision);
                        this.after_local_transcript_edit();
                        this.execute(cmd);
                        cx.notify();
                    }))
            });
        // The request can be a whole script: it scrolls, so the buttons stay on screen. A new
        // request starts at the top.
        let body = div()
            .id(SharedString::from(format!(
                "approval-body-{}",
                request_id.as_str()
            )))
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .id("approval-summary")
                    .test_support()
                    .flex_none()
                    .text_sm()
                    .child(summary.clone()),
            )
            .when(!detail.is_empty(), |d| {
                d.child(code_block(detail, tokens).flex_none())
            });
        let max_height = px(APPROVAL_MAX_HEIGHT).min(window.viewport_size().height * 0.5);
        let card_id: ElementId = match from {
            None => "approval-card".into(),
            Some(_) => {
                SharedString::from(format!("child-approval-card-{}", request_id.as_str())).into()
            }
        };
        let title = match from {
            Some(from) => format!("Approval needed from {from}"),
            None => app_name
                .clone()
                .unwrap_or_else(|| "Approval required".into()),
        };
        Some(
            div()
                .id(card_id)
                .test_support()
                .flex_none()
                .when_some(from, |d, _| d.role(Role::Group).aria_label(title.clone()))
                .flex()
                .flex_col()
                .gap_2()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .max_h(max_height)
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
                        .child(title),
                )
                .child(body)
                // The child's card is headed by its name, so the app asking follows.
                .when_some(from.and(app_name.clone()), |d, app| {
                    d.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(app),
                    )
                })
                .when(unanswerable.is_some(), |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(tokens.warning_foreground)
                            .child(
                                "Provider process is gone. Interrupt or restart the child \
                                 thread to respond.",
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .flex_wrap()
                        .justify_end()
                        .gap_2()
                        .children(buttons),
                )
                .into_any_element(),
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
