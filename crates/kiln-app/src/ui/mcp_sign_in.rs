//! The "Sign in to <server>" card (`system_notice` with `mcpSignIn`) and the dialog that takes
//! the address the browser ended on (MSI2): for a browser on another machine, or to tell the
//! server a sign-in that the agent's own localhost page already finished (`complete` succeeds
//! at once then).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::{McpSignInCard, McpSignInPhase, McpSignInPrompt, TranscriptItem};
use crate::theme::{ActiveTokens as _, Tokens};

/// The paste field of the open dialog.
pub(super) struct McpSignInInput {
    server: String,
    address: Entity<InputState>,
    _subscription: Subscription,
}

impl Workspace {
    pub(super) fn render_mcp_sign_in_card(
        &mut self,
        item: &TranscriptItem,
        card: &McpSignInCard,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let phase = self.state.mcp_sign_in_phase(&card.server);
        let row = div()
            .id(SharedString::from(format!(
                "mcp-sign-in-{}",
                item.id.as_str()
            )))
            .test_support()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.card)
            .text_sm();
        if phase == McpSignInPhase::SignedIn {
            return row
                .text_color(tokens.muted_foreground)
                .child(
                    Icon::new(IconName::Check)
                        .small()
                        .text_color(tokens.success),
                )
                .child(div().flex_1().child(card.signed_in_line()))
                .into_any_element();
        }
        let working = matches!(
            phase,
            McpSignInPhase::Starting | McpSignInPhase::Completing { .. }
        );
        let label = match &phase {
            McpSignInPhase::Starting => "Opening the browser…".to_owned(),
            McpSignInPhase::AwaitingAddress { .. } | McpSignInPhase::Completing { .. } => {
                "Waiting for the sign-in".to_owned()
            }
            McpSignInPhase::Failed(_) => "Try again".to_owned(),
            _ => card.title(),
        };
        let server = card.server.clone();
        let button = Button::new(SharedString::from(format!(
            "mcp-sign-in-button-{}",
            item.id.as_str()
        )))
        .primary()
        .small()
        .label(label)
        .disabled(working)
        .on_click(cx.listener(move |this, _, window, cx| {
            this.begin_mcp_sign_in(&server, window, cx);
        }));
        row.child(
            Icon::new(IconName::CircleAlert)
                .small()
                .text_color(tokens.primary),
        )
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .child(format!("The {} MCP server needs a sign-in.", card.server))
                .when_some(
                    match &phase {
                        McpSignInPhase::Failed(error) => Some(error.clone()),
                        _ => None,
                    },
                    |d, error| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(tokens.error_foreground)
                                .child(error),
                        )
                    },
                ),
        )
        .child(button)
        .into_any_element()
    }

    /// The card's button: ask the agent's session for the sign-in address.
    fn begin_mcp_sign_in(&mut self, server: &str, _: &mut Window, cx: &mut Context<Self>) {
        let command = self.state.start_mcp_sign_in(server);
        self.execute(command);
        cx.notify();
    }

    fn finish_mcp_sign_in(&mut self, server: &str, cx: &mut Context<Self>) {
        let Some(input) = self
            .mcp_sign_in_input
            .as_ref()
            .filter(|i| i.server == server)
        else {
            return;
        };
        let address = input.address.read(cx).value().to_string();
        let command = self.state.complete_mcp_sign_in(server, &address);
        self.execute(command);
        cx.notify();
    }

    pub(super) fn cancel_mcp_sign_in(&mut self, cx: &mut Context<Self>) {
        if let Some(prompt) = self.state.pending_mcp_sign_in() {
            self.state.cancel_mcp_sign_in(&prompt.server);
        }
        self.mcp_sign_in_input = None;
        cx.notify();
    }

    fn mcp_sign_in_address(
        &mut self,
        server: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if self
            .mcp_sign_in_input
            .as_ref()
            .is_none_or(|input| input.server != server)
        {
            let address = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Paste the address from your browser")
            });
            let name = server.to_owned();
            let subscription = cx.subscribe_in(
                &address,
                window,
                move |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::PressEnter { .. } => this.finish_mcp_sign_in(&name, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
            address.read(cx).focus_handle(cx).focus(window, cx);
            self.mcp_sign_in_input = Some(McpSignInInput {
                server: server.to_owned(),
                address,
                _subscription: subscription,
            });
        }
        self.mcp_sign_in_input
            .as_ref()
            .expect("just set")
            .address
            .clone()
    }

    pub(super) fn render_mcp_sign_in_dialog(
        &mut self,
        prompt: McpSignInPrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let address = self.mcp_sign_in_address(&prompt.server, window, cx);
        let ready = !address.read(cx).value().trim().is_empty() && !prompt.completing;
        let (server, url) = (prompt.server.clone(), prompt.authorization_url.clone());
        let card = div()
            .id("mcp-sign-in-dialog")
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
                    .child(format!("Sign in to {}", prompt.server)),
            )
            .child(div().text_sm().text_color(tokens.muted_foreground).child(
                "Sign in in your browser. When it ends on a page that says you're done, or one \
                         that won't load, copy that page's address from the address bar and \
                         paste it here to finish.",
            ))
            .child(
                Button::new("mcp-sign-in-reopen")
                    .outline()
                    .small()
                    .label("Open the sign-in page again")
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            )
            .child(Input::new(&address).aria_label("Address from your browser"))
            .when_some(prompt.error.clone(), |d, error| {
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
                        Button::new("mcp-sign-in-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .disabled(prompt.completing)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_mcp_sign_in(cx))),
                    )
                    .child(
                        Button::new("mcp-sign-in-finish")
                            .primary()
                            .small()
                            .label(if prompt.completing {
                                "Signing in…"
                            } else {
                                "Finish sign-in"
                            })
                            .disabled(!ready)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.finish_mcp_sign_in(&server, cx)
                            })),
                    ),
            );
        backdrop(
            "mcp-sign-in-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, _, cx| this.cancel_mcp_sign_in(cx)),
        )
    }
}
