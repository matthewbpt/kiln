//! "Add environment": pair with another T3 server from a pairing link, or host + code.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::{Command, EnvironmentId};
use crate::theme::ActiveTokens as _;

pub(super) struct AddEnvironmentDialog {
    target: Entity<InputState>,
    code: Entity<InputState>,
    error: Option<String>,
    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn open_add_environment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Pairing link, or host (192.168.1.5:3773)")
        });
        let code = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Pairing code (optional with a link)")
        });
        let subscriptions = [&target, &code]
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_add_environment(window, cx);
                    }
                })
            })
            .into();
        target.read(cx).focus_handle(cx).focus(window, cx);
        self.add_environment = Some(AddEnvironmentDialog {
            target,
            code,
            error: None,
            busy: false,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    pub(super) fn submit_add_environment(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.add_environment else {
            return;
        };
        let target = dialog.target.read(cx).value().trim().to_string();
        let code = dialog.code.read(cx).value().trim().to_string();
        if target.is_empty() || dialog.busy {
            return;
        }
        dialog.busy = true;
        dialog.error = None;
        self.backend.execute(Command::AddEnvironment {
            target,
            code: (!code.is_empty()).then_some(code),
        });
        cx.notify();
    }

    /// Asks before forgetting an environment (as T3 does for its destructive actions).
    pub(super) fn remove_environment(&mut self, id: &EnvironmentId, cx: &mut Context<Self>) {
        self.ask_remove_environment(id, cx);
    }

    /// The backend's answer to [`Command::AddEnvironment`].
    pub(super) fn finish_add_environment(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.add_environment = None,
            Err(message) => {
                if let Some(dialog) = &mut self.add_environment {
                    dialog.busy = false;
                    dialog.error = Some(message);
                }
            }
        }
    }

    /// The dialog's address input, for a picked machine's address.
    pub(super) fn add_environment_target(&self) -> Option<Entity<InputState>> {
        self.add_environment.as_ref().map(|d| d.target.clone())
    }

    pub(super) fn render_add_environment(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let available = self.render_available(super::available::PickInto::AddEnvironment, cx);
        let dialog = self.add_environment.as_ref().expect("dialog is open");
        let label = |text: &'static str| {
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(text)
        };
        let card = div()
            .id("add-environment")
            .test_support()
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
                    .child("Add environment"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child("Paste a pairing link from another T3 server, or enter its address and a pairing code."),
            )
            .child(label("Link or host"))
            .child(Input::new(&dialog.target))
            .child(label("Pairing code"))
            .child(Input::new(&dialog.code))
            .child(available)
            .when_some(dialog.error.clone(), |d, error| {
                d.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .text_sm()
                        .bg(tokens.error_surface)
                        .text_color(tokens.error_foreground)
                        .child(error),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("add-environment-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.add_environment = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("add-environment-submit")
                            .primary()
                            .small()
                            .label(if dialog.busy { "Pairing…" } else { "Add" })
                            .disabled(dialog.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_environment(window, cx)
                            })),
                    ),
            );

        backdrop(
            "add-environment-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, _, cx| {
                this.add_environment = None;
                cx.notify();
            }),
        )
    }
}
