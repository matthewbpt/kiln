//! Settings → Connections → Machines: one row per other machine, each saying plainly whether it
//! is in this app and which way agents can use it, with a toggle for each (see
//! [`crate::model::machines`]). Turning a link on asks for its access, then links at once when
//! this app holds sessions on both machines; otherwise the row says why and offers an access
//! request or a pairing code. Turning anything off asks first.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::{
    AccessParts, Command, ConnectionState, LinkAccess, Machine, MachinePart, TurnOn,
};
use crate::theme::{ActiveTokens as _, Tokens};

/// A link being turned on: the access to make it at, until confirmed.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PendingLink {
    pub environment_id: String,
    pub part: MachinePart,
    pub access: LinkAccess,
}

/// Why a toggle could not be turned on, under its row.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MachineNotice {
    pub environment_id: String,
    pub part: MachinePart,
    pub reason: String,
    pub request_access: bool,
    pub pairing_code: bool,
}

/// The "Request access" form of a found Kiln: what to ask for, each at an access.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RequestForm {
    pub environment_id: String,
    pub parts: AccessParts,
}

/// The access choices for a part: showing a machine in an app takes three levels (look, use,
/// everything); a link takes the five agent levels.
pub(super) fn access_choices(part: MachinePart) -> Vec<(LinkAccess, &'static str)> {
    match part {
        MachinePart::InApp => vec![
            (LinkAccess::ReadOnly, "Look only"),
            (LinkAccess::Auto, "Use it"),
            (LinkAccess::FullAccess, "Full access"),
        ],
        _ => LinkAccess::ALL
            .into_iter()
            .map(|a| (a, a.label()))
            .collect(),
    }
}

pub(super) fn default_access(part: MachinePart) -> LinkAccess {
    match part {
        MachinePart::InApp => LinkAccess::Auto,
        _ => LinkAccess::default(),
    }
}

pub(super) fn part_of(parts: &AccessParts, part: MachinePart) -> Option<LinkAccess> {
    match part {
        MachinePart::InApp => parts.environment,
        MachinePart::UsesIt => parts.link,
        MachinePart::UsedByIt => parts.link_back,
    }
}

pub(super) fn set_part(parts: &mut AccessParts, part: MachinePart, access: Option<LinkAccess>) {
    match part {
        MachinePart::InApp => parts.environment = access,
        MachinePart::UsesIt => parts.link = access,
        MachinePart::UsedByIt => parts.link_back = access,
    }
}

/// A small check box drawn as a button: a tick when on.
pub(super) fn check_button(id: SharedString, on: bool) -> Button {
    let button = Button::new(id)
        .xsmall()
        .icon(if on { IconName::Check } else { IconName::Plus });
    if on {
        button.primary()
    } else {
        button.outline()
    }
}

impl Workspace {
    /// The toggle of `part` on a row was clicked.
    fn toggle_machine_part(
        &mut self,
        environment_id: &str,
        part: MachinePart,
        cx: &mut Context<Self>,
    ) {
        self.machine_notice = None;
        self.machine_pending = None;
        let Some(machine) = self.state.machine(environment_id) else {
            return;
        };
        if machine.is_on(part) {
            match self.state.turn_off_prompt(environment_id, part) {
                Ok(prompt) => self.show_confirm(Some(prompt), cx),
                Err(reason) => {
                    self.machine_notice = Some(MachineNotice {
                        environment_id: environment_id.to_owned(),
                        part,
                        reason,
                        request_access: false,
                        pairing_code: false,
                    })
                }
            }
        } else {
            match self.state.turn_on(&machine, part) {
                TurnOn::Direct => {
                    self.machine_pending = Some(PendingLink {
                        environment_id: environment_id.to_owned(),
                        part,
                        access: default_access(part),
                    })
                }
                TurnOn::Unavailable {
                    reason,
                    request_access,
                    pairing_code,
                } => {
                    self.machine_notice = Some(MachineNotice {
                        environment_id: environment_id.to_owned(),
                        part,
                        reason,
                        request_access,
                        pairing_code,
                    })
                }
            }
        }
        cx.notify();
    }

    fn confirm_pending_link(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.machine_pending.take()
            && let Some(command) =
                self.state
                    .link_machine(&pending.environment_id, pending.part, pending.access)
        {
            self.backend.execute(command);
        }
        cx.notify();
    }

    /// Opens the request form of a machine, with `part` (if any) ticked.
    fn open_request_form(
        &mut self,
        environment_id: &str,
        part: Option<MachinePart>,
        cx: &mut Context<Self>,
    ) {
        let mut parts = AccessParts::default();
        if let Some(part) = part {
            set_part(&mut parts, part, Some(default_access(part)));
            if part == MachinePart::UsedByIt
                && self
                    .state
                    .machine(environment_id)
                    .is_some_and(|m| m.uses_it.is_none())
            {
                // The link back travels over the link this way.
                parts.link = Some(default_access(MachinePart::UsesIt));
            }
        }
        self.machine_notice = None;
        self.machine_request = Some(RequestForm {
            environment_id: environment_id.to_owned(),
            parts,
        });
        cx.notify();
    }

    fn send_request_form(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = self.machine_request.take()
            && let Some(command) = self
                .state
                .request_machine_access(&form.environment_id, form.parts)
        {
            self.backend.execute(command);
        }
        cx.notify();
    }

    /// The Machines section: what each word means, finding machines, adding one by pairing link,
    /// and a row per machine.
    pub(super) fn render_machines(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let searching = self.state.discovering();
        let machines = self.state.machine_rows();
        let mut rows = div().flex().flex_col().gap_2();
        for machine in &machines {
            rows = rows.child(self.render_machine_row(machine, &tokens, cx));
        }
        if machines.is_empty() {
            rows = rows.child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("No other machines yet. Find machines on your tailnet and in ~/.ssh/config, or add one with a pairing link from it."),
            );
        }
        let outgoing: Vec<String> = self
            .state
            .access_requests()
            .outgoing
            .iter()
            .map(|o| o.line())
            .collect();
        div()
            .id("settings-machines")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("Each machine can be in this app (its threads appear here), and linked either way: \"Agents here can use it\" lets agents on this computer work there; \"Its agents can use this machine\" lets its agents work here. Each is separate, and each link has its own access."),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("machines-discover")
                            .outline()
                            .small()
                            .icon(IconName::Network)
                            .label(if searching { "Looking…" } else { "Find machines" })
                            .disabled(searching)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let command = this.state.discover_machines();
                                this.backend.execute(command);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings-add-environment")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add with a pairing link…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.settings_open = false;
                                this.open_add_environment(window, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-import")
                            .outline()
                            .small()
                            .icon(IconName::ArrowDown)
                            .label("Import from T3 Code…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.settings_open = false;
                                this.open_import_wizard(window, cx);
                            })),
                    ),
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

    fn render_machine_row(
        &mut self,
        machine: &Machine,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = machine.environment_id.clone();
        let dot = match (machine.in_app, &machine.uses_it) {
            (Some(ConnectionState::Connected), _) => tokens.success,
            (Some(ConnectionState::AuthFailed), _) => tokens.error,
            (Some(_), _) => tokens.warning,
            (None, Some(_)) => tokens.success,
            (None, None) => tokens.muted_foreground,
        };
        let requestable = machine
            .found
            .as_ref()
            .is_some_and(|f| f.kiln && f.accepts_access_requests);
        let mut parts = div().flex().flex_col().gap_1p5().pl_4();
        for part in MachinePart::ALL {
            parts = parts.child(self.render_machine_part(machine, part, tokens, cx));
        }
        let saved = machine.in_app.is_some();
        let (rename_id, reconnect_id, label) = (id.clone(), id.clone(), machine.label.clone());
        let request_id = id.clone();
        div()
            .id(SharedString::from(format!("machine-{id}")))
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_none().size(px(8.)).rounded_full().bg(dot))
                    .child(
                        match self
                            .settings_rename
                            .as_ref()
                            .filter(|r| r.environment.as_str() == id)
                        {
                            Some(rename) => div()
                                .flex_1()
                                .child(gpui_kit::component::input::Input::new(&rename.input))
                                .into_any_element(),
                            None => div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().child(machine.label.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(tokens.muted_foreground)
                                        .truncate()
                                        .child(machine.detail()),
                                )
                                .into_any_element(),
                        },
                    )
                    .when(requestable, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("machine-request-{id}")))
                                .outline()
                                .xsmall()
                                .label("Request access…")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_request_form(&request_id, None, cx)
                                })),
                        )
                    })
                    .when(saved, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("rename-{id}")))
                                .ghost()
                                .xsmall()
                                .label("Rename")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_rename(
                                        &crate::model::EnvironmentId::new(rename_id.as_str()),
                                        &label,
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("reconnect-{id}")))
                                .ghost()
                                .xsmall()
                                .label("Reconnect")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.execute(Some(Command::ReconnectEnvironment {
                                        environment_id: crate::model::EnvironmentId::new(
                                            reconnect_id.as_str(),
                                        ),
                                    }));
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(parts)
            .children(self.render_machine_notice(&id, tokens, cx))
            .children(self.render_request_form(machine, tokens, cx))
            .into_any_element()
    }

    fn render_machine_part(
        &mut self,
        machine: &Machine,
        part: MachinePart,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = machine.environment_id.clone();
        let on = machine.is_on(part);
        let toggle_id = id.clone();
        let pending = self
            .machine_pending
            .clone()
            .filter(|p| p.environment_id == id && p.part == part);
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(
                        check_button(
                            SharedString::from(format!("machine-toggle-{}-{id}", part.key())),
                            on,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_machine_part(&toggle_id, part, cx)
                        })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().child(part.label()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .child(part.explanation()),
                            )
                            .children(machine.part_state(part).map(|state| {
                                let line = div().text_xs().child(state);
                                if on {
                                    line.id(SharedString::from(format!(
                                        "machine-on-{}-{id}",
                                        part.key()
                                    )))
                                    .test_support()
                                    .text_color(tokens.success)
                                    .into_any_element()
                                } else {
                                    line.text_color(tokens.muted_foreground).into_any_element()
                                }
                            })),
                    ),
            )
            .children(pending.map(|pending| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .pl_8()
                    .child(div().text_xs().child(match part {
                        MachinePart::UsedByIt => "What its agents may do on this computer:",
                        _ => "What agents here may do there:",
                    }))
                    .child(div().flex().flex_wrap().gap_1().children(
                        access_choices(part).into_iter().map(|(access, label)| {
                            let button = Button::new(SharedString::from(format!(
                                "machine-link-access-{}",
                                access.wire()
                            )))
                            .xsmall()
                            .label(label)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(pending) = &mut this.machine_pending {
                                        pending.access = access;
                                    }
                                    cx.notify();
                                },
                            ));
                            if access == pending.access {
                                button.primary()
                            } else {
                                button.outline()
                            }
                        }),
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("machine-link-confirm")
                                    .primary()
                                    .xsmall()
                                    .label("Link")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.confirm_pending_link(cx)),
                                    ),
                            )
                            .child(
                                Button::new("machine-link-cancel")
                                    .ghost()
                                    .xsmall()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.machine_pending = None;
                                        cx.notify();
                                    })),
                            ),
                    )
            }))
    }

    fn render_machine_notice(
        &mut self,
        environment_id: &str,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let notice = self
            .machine_notice
            .clone()
            .filter(|n| n.environment_id == environment_id)?;
        let (request_id, part) = (notice.environment_id.clone(), notice.part);
        Some(
            div()
                .id(SharedString::from(format!(
                    "machine-notice-{environment_id}"
                )))
                .test_support()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_md()
                .text_xs()
                .bg(tokens.muted)
                .child(notice.reason.clone())
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .when(notice.request_access, |d| {
                            d.child(
                                Button::new("machine-notice-request")
                                    .outline()
                                    .xsmall()
                                    .label("Request access…")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_request_form(&request_id, Some(part), cx)
                                    })),
                            )
                        })
                        .when(notice.pairing_code, |d| {
                            d.child(
                                Button::new("machine-notice-code")
                                    .outline()
                                    .xsmall()
                                    .label(if part == MachinePart::InApp {
                                        "Add with a pairing link…"
                                    } else {
                                        "Use a link code…"
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.machine_notice = None;
                                        if part == MachinePart::InApp {
                                            this.settings_open = false;
                                            this.open_add_environment(window, cx);
                                        } else if let Some(input) = this.settings_link_target() {
                                            input.read(cx).focus_handle(cx).focus(window, cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            Button::new("machine-notice-dismiss")
                                .ghost()
                                .xsmall()
                                .label("OK")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.machine_notice = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The request form under a found Kiln's row: the three parts, each ticked or not and at an
    /// access, and Send.
    fn render_request_form(
        &mut self,
        machine: &Machine,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let form = self
            .machine_request
            .clone()
            .filter(|f| f.environment_id == machine.environment_id)?;
        let has_link = form.parts.link.is_some() || machine.uses_it.is_some();
        let mut rows = div().flex().flex_col().gap_2();
        for part in MachinePart::ALL {
            let chosen = part_of(&form.parts, part);
            let blocked = part == MachinePart::UsedByIt && !has_link;
            let tick = check_button(
                SharedString::from(format!("request-part-{}", part.key())),
                chosen.is_some(),
            )
            .disabled(blocked)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(form) = &mut this.machine_request {
                    let next = match part_of(&form.parts, part) {
                        Some(_) => None,
                        None => Some(default_access(part)),
                    };
                    set_part(&mut form.parts, part, next);
                    // No link this way, no link back over it.
                    if part == MachinePart::UsesIt && next.is_none() {
                        form.parts.link_back = None;
                    }
                }
                cx.notify();
            }));
            rows = rows.child(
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
                            .child(div().text_sm().child(part.label())),
                    )
                    .when(blocked, |d| {
                        d.child(
                            div()
                                .pl_8()
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child("Needs \"Agents here can use it\": the link back is made over that link."),
                        )
                    })
                    .children(chosen.map(|chosen| {
                        div().pl_8().flex().flex_wrap().gap_1().children(
                            access_choices(part).into_iter().map(|(access, label)| {
                                let button = Button::new(SharedString::from(format!(
                                    "request-access-{}-{}",
                                    part.key(),
                                    access.wire()
                                )))
                                .xsmall()
                                .label(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(form) = &mut this.machine_request {
                                        set_part(&mut form.parts, part, Some(access));
                                    }
                                    cx.notify();
                                }));
                                if access == chosen {
                                    button.primary()
                                } else {
                                    button.outline()
                                }
                            }),
                        )
                    })),
            );
        }
        Some(
            div()
                .id("request-form")
                .test_support()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(tokens.border)
                .child(div().text_xs().child(format!(
                    "Ask {} for access. Its user sees exactly what you ask for, and can untick or lower each part.",
                    machine.label
                )))
                .child(rows)
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("request-send")
                                .primary()
                                .xsmall()
                                .label("Send request")
                                .disabled(form.parts.is_empty())
                                .on_click(cx.listener(|this, _, _, cx| this.send_request_form(cx))),
                        )
                        .child(
                            Button::new("request-cancel")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.machine_request = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}
