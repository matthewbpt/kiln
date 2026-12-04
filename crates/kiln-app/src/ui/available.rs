//! Kiln-only: machines found nearby ("Available", in the link form and Add environment), the
//! prompt that asks the user about another machine's access request, and the Settings section
//! that turns access requests on and lists them.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::{AvailableMachine, IncomingAccessRequest, LinkAccess, MachineStatus};
use crate::theme::{ActiveTokens as _, Tokens};

/// Where picking a found machine puts its address.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PickInto {
    /// Settings → Linked environments → Link.
    LinkForm,
    /// Add environment.
    AddEnvironment,
}

impl PickInto {
    fn prefix(self) -> &'static str {
        match self {
            PickInto::LinkForm => "link",
            PickInto::AddEnvironment => "add-env",
        }
    }
}

impl Workspace {
    fn pick_machine(
        &mut self,
        into: PickInto,
        machine: &AvailableMachine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = match into {
            PickInto::LinkForm => self.settings_link_target(),
            PickInto::AddEnvironment => self.add_environment_target(),
        };
        if let Some(input) = input {
            let url = machine.url.clone();
            input.update(cx, |input, cx| input.set_value(url, window, cx));
        }
        cx.notify();
    }

    /// "Available": a search button and the machines found, each with what it is and whether
    /// this computer already has it. In the link form, a Kiln machine that takes requests offers
    /// "Request access" at the form's access.
    pub(super) fn render_available(
        &mut self,
        into: PickInto,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = *cx.tokens();
        let prefix = into.prefix();
        let searching = self.state.discovering();
        let machines: Vec<(AvailableMachine, MachineStatus)> = self
            .state
            .available_machines()
            .iter()
            .map(|m| (m.clone(), self.state.machine_status(m)))
            .collect();
        let request_access = self.settings_link_access();
        let mut rows = div().flex().flex_col().gap_1();
        for (machine, status) in machines {
            let id = machine.environment_id.clone();
            let pick = machine.clone();
            let requestable = into == PickInto::LinkForm
                && machine.kiln
                && machine.accepts_access_requests
                && status != MachineStatus::Linked;
            let ask = machine.clone();
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("{prefix}-available-{id}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.muted))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_machine(into, &pick, window, cx)
                    }))
                    .child(
                        Icon::new(IconName::Network)
                            .small()
                            .text_color(tokens.muted_foreground),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(machine.label.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .truncate()
                                    .child(machine.detail()),
                            ),
                    )
                    .children(
                        status
                            .label()
                            .map(|label| div().text_xs().text_color(tokens.success).child(label)),
                    )
                    .when(requestable, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("{prefix}-request-{id}")))
                                .outline()
                                .xsmall()
                                .label("Request access")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let command = this.state.request_access(&ask, request_access);
                                    this.backend.execute(command);
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        let outgoing: Vec<String> = if into == PickInto::LinkForm {
            self.state
                .access_requests()
                .outgoing
                .iter()
                .map(|o| o.line())
                .collect()
        } else {
            Vec::new()
        };
        div()
            .id(SharedString::from(format!("{prefix}-available")))
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Available"),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{prefix}-discover")))
                            .ghost()
                            .xsmall()
                            .label(if searching {
                                "Looking…"
                            } else {
                                "Find machines"
                            })
                            .disabled(searching)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let command = this.state.discover_machines();
                                this.backend.execute(command);
                                cx.notify();
                            })),
                    ),
            )
            .when(
                self.state.available_machines().is_empty() && !searching,
                |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child("Looks for Tailscale peers and hosts in ~/.ssh/config that answer as Kiln or T3 Code."),
                    )
                },
            )
            .child(rows)
            .children(outgoing.into_iter().map(|line| {
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(line)
            }))
            .into_any_element()
    }

    fn access_row(
        &self,
        prefix: &str,
        request: &IncomingAccessRequest,
        chosen: LinkAccess,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = request.request_id.clone();
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(LinkAccess::ALL.into_iter().map(|access| {
                let id = id.clone();
                let button = Button::new(SharedString::from(format!(
                    "{prefix}-access-{}",
                    access.wire()
                )))
                .xsmall()
                .label(access.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.access_prompt_choice.insert(id.clone(), access);
                    cx.notify();
                }));
                if access == chosen {
                    button.primary()
                } else {
                    button.outline()
                }
            }))
    }

    /// One waiting request: who says it is asking, where it came from, the access to grant
    /// (starting at what it asked for), Approve and Deny. Nothing is approved by itself.
    fn access_request_card(
        &self,
        prefix: &'static str,
        request: &IncomingAccessRequest,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let chosen = self
            .access_prompt_choice
            .get(&request.request_id)
            .copied()
            .unwrap_or(request.requested_access);
        let (approve_id, deny_id) = (request.request_id.clone(), request.request_id.clone());
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("“{}” asks to link to this machine", request.label)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(format!(
                        "From {} · says it is {} · asked for {}",
                        request.source(),
                        request.environment_id,
                        request.requested_access.label()
                    )),
            )
            .child(div().text_xs().child("Its agents may then work here with:"))
            .child(self.access_row(prefix, request, chosen, cx))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new(SharedString::from(format!("{prefix}-deny")))
                            .outline()
                            .small()
                            .label("Deny")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.answer_access_request(&deny_id, false, chosen, cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{prefix}-approve")))
                            .primary()
                            .small()
                            .label("Approve")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.answer_access_request(&approve_id, true, chosen, cx)
                            })),
                    ),
            )
    }

    fn answer_access_request(
        &mut self,
        request_id: &str,
        approve: bool,
        access: LinkAccess,
        cx: &mut Context<Self>,
    ) {
        self.access_prompt_choice.remove(request_id);
        if let Some(command) = self
            .state
            .answer_access_request(request_id, approve, access)
        {
            self.backend.execute(command);
        }
        cx.notify();
    }

    /// The prompt for the oldest waiting access request, over the window's top right.
    pub(super) fn render_access_request_prompt(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let tokens = *cx.tokens();
        let request = self.state.access_requests().incoming.first()?.clone();
        Some(
            div()
                .id("access-request-prompt")
                .test_support()
                .occlude()
                .absolute()
                .top(px(48.))
                .right(px(16.))
                .w(px(380.))
                .p_3()
                .rounded_xl()
                .border_1()
                .border_color(tokens.primary.opacity(0.35))
                .bg(tokens.popover)
                .shadow_lg()
                .child(self.access_request_card("access-request", &request, &tokens, cx)),
        )
    }

    /// Settings → Sharing & access: "Allow access requests", and what is waiting.
    pub(super) fn render_access_requests_section(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let requests = self.state.access_requests().clone();
        let enabled = requests.enabled;
        let toggle = Button::new("allow-access-requests")
            .small()
            .icon(if enabled {
                IconName::Check
            } else {
                IconName::Plus
            })
            .label("Allow access requests")
            .on_click(cx.listener(move |this, _, _, cx| {
                let command = this.state.set_access_requests_enabled(!enabled);
                this.backend.execute(command);
                cx.notify();
            }));
        let toggle = if enabled {
            toggle.primary()
        } else {
            toggle.outline()
        };
        let mut list = div().flex().flex_col().gap_3();
        for request in &requests.incoming {
            let prefix: &'static str = "settings-access-request";
            list = list.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .child(self.access_request_card(prefix, request, &tokens, cx)),
            );
        }
        div()
            .id("settings-access-requests")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().flex().child(toggle))
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("Machines on your network or tailnet that find this one may ask to be linked to it. You choose the access and approve each one; requests expire after 5 minutes. Off by default."),
            )
            .child(list)
            .into_any_element()
    }
}
