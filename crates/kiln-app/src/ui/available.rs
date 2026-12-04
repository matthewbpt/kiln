//! Kiln-only: machines found nearby ("Available", in Add environment), the prompt that asks
//! the user about another machine's access request part by part, and the Settings section that
//! turns access requests on and lists them.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::machines::{access_choices, check_button, part_of, set_part};
use crate::model::{AccessParts, AvailableMachine, IncomingAccessRequest, MachinePart};
use crate::theme::{ActiveTokens as _, Tokens};

impl Workspace {
    fn pick_machine(
        &mut self,
        machine: &AvailableMachine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(input) = self.add_environment_target() {
            let url = machine.url.clone();
            input.update(cx, |input, cx| input.set_value(url, window, cx));
        }
        cx.notify();
    }

    /// "Available" in Add environment: a search button and the machines found, each with what it
    /// is and whether this app already has it. Picking one fills in its address.
    pub(super) fn render_available(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let prefix = "add-env";
        let searching = self.state.discovering();
        let machines: Vec<(AvailableMachine, Option<&'static str>)> = self
            .state
            .available_machines()
            .iter()
            .map(|m| {
                let row = self.state.machine(&m.environment_id);
                let status = row.and_then(|row| {
                    if row.in_app.is_some() {
                        Some("In this app")
                    } else if row.uses_it.is_some() {
                        Some("Linked")
                    } else {
                        None
                    }
                });
                (m.clone(), status)
            })
            .collect();
        let mut rows = div().flex().flex_col().gap_1();
        for (machine, status) in machines {
            let id = machine.environment_id.clone();
            let pick = machine.clone();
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
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.pick_machine(&pick, window, cx)
                        }),
                    )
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
                        status.map(|label| div().text_xs().text_color(tokens.success).child(label)),
                    ),
            );
        }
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
            .into_any_element()
    }

    /// One waiting request: who says it is asking and from where, then each part it asks for
    /// with its own checkbox and access (starting at what was asked; never more), Approve and
    /// Deny. Nothing is approved by itself.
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
            .unwrap_or(request.parts);
        let (approve_id, deny_id) = (request.request_id.clone(), request.request_id.clone());
        let mut parts = div().flex().flex_col().gap_2();
        for part in MachinePart::ALL {
            let Some(asked) = part_of(&request.parts, part) else {
                continue;
            };
            let current = part_of(&chosen, part);
            let (label, explanation) = match part {
                MachinePart::InApp => (
                    "Show this machine in its app",
                    "Its app connects here as a client: this machine's projects and threads appear there.",
                ),
                MachinePart::UsesIt => (
                    "Let its agents use this machine",
                    "A link from it to here: its agents can read and run threads here.",
                ),
                MachinePart::UsedByIt => (
                    "Let agents here use it",
                    "This machine links back to it: agents here can work there.",
                ),
            };
            let id = request.request_id.clone();
            let tick = check_button(
                SharedString::from(format!("{prefix}-part-{}", part.key())),
                current.is_some(),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let base = this.access_request_choice(&id);
                let mut next = base;
                set_part(
                    &mut next,
                    part,
                    match part_of(&base, part) {
                        Some(_) => None,
                        None => Some(asked),
                    },
                );
                this.access_prompt_choice.insert(id.clone(), next);
                cx.notify();
            }));
            let id = request.request_id.clone();
            parts = parts.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(tick)
                            .child(div().text_sm().child(label)),
                    )
                    .child(
                        div()
                            .pl_8()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(explanation),
                    )
                    .children(current.map(|current| {
                        div().pl_8().flex().flex_wrap().gap_1().children(
                            access_choices(part)
                                .into_iter()
                                // Never more than was asked.
                                .filter(|(access, _)| *access <= asked)
                                .map(|(access, name)| {
                                    let id = id.clone();
                                    let button = Button::new(SharedString::from(format!(
                                        "{prefix}-access-{}-{}",
                                        part.key(),
                                        access.wire()
                                    )))
                                    .xsmall()
                                    .label(name)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = this.access_request_choice(&id);
                                        set_part(&mut next, part, Some(access));
                                        this.access_prompt_choice.insert(id.clone(), next);
                                        cx.notify();
                                    }));
                                    if access == current {
                                        button.primary()
                                    } else {
                                        button.outline()
                                    }
                                }),
                        )
                    })),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!(
                        "“{}” asks for access to this machine",
                        request.label
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(format!(
                        "From {} · says it is {}",
                        request.source(),
                        request.environment_id,
                    )),
            )
            .child(parts)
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
                                this.answer_access_request(&deny_id, false, cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{prefix}-approve")))
                            .primary()
                            .small()
                            .label("Approve")
                            .disabled(chosen.is_empty())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.answer_access_request(&approve_id, true, cx)
                            })),
                    ),
            )
    }

    /// What the user has ticked on a request so far (at first, what it asked for).
    fn access_request_choice(&self, request_id: &str) -> AccessParts {
        self.access_prompt_choice
            .get(request_id)
            .copied()
            .or_else(|| {
                self.state
                    .access_requests()
                    .incoming
                    .iter()
                    .find(|r| r.request_id == request_id)
                    .map(|r| r.parts)
            })
            .unwrap_or_default()
    }

    fn answer_access_request(&mut self, request_id: &str, approve: bool, cx: &mut Context<Self>) {
        let parts = self.access_request_choice(request_id);
        self.access_prompt_choice.remove(request_id);
        if let Some(command) = self.state.answer_access_request(request_id, approve, parts) {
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
                    .child("Machines on your network or tailnet that find this one may ask for access: to show it in their app, to let their agents use it, and to link back. You see each part, choose its access and approve; requests expire after 5 minutes. Off by default."),
            )
            .child(list)
            .into_any_element()
    }
}
