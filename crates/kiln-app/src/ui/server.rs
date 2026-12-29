//! Settings → Server: this computer's server as a process, with Restart, Stop and its log. The
//! sidebar says when it doesn't run.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use kiln_build::Build;
use kiln_server::control::Work;

use super::Workspace;
use super::settings::{heading, hint};
use crate::model::Command;
use crate::model::network::{NetworkAccess, ServerAction};
use crate::model::server::{TERMINALS, WhenIdle, confirmation, uptime};
use crate::theme::{ActiveTokens as _, Tokens};

impl Workspace {
    fn control_server(&mut self, action: ServerAction) {
        self.backend.execute(Command::ControlServer {
            action,
            confirmed: false,
        });
    }

    /// The server would cut this work off: the user decides.
    pub(super) fn ask_server_action(&mut self, action: ServerAction, work: Option<&Work>) {
        self.palette = None;
        self.confirm = Some(confirmation(action, work));
    }

    fn start_server_button(
        &self,
        id: &'static str,
        network: &NetworkAccess,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        network.can_start_server().then(|| {
            Button::new(id)
                .primary()
                .small()
                .label(network.start_label())
                .on_click(cx.listener(|this, _, _, _| this.control_server(ServerAction::Start)))
        })
    }

    fn open_log_button(id: &'static str, network: &NetworkAccess) -> Option<Button> {
        let url = url::Url::from_file_path(network.server.log.as_ref()?).ok()?;
        Some(
            Button::new(id)
                .outline()
                .small()
                .label("Open log")
                .accessibility_label("Open the server's log")
                .on_click(move |_, _, cx| cx.open_url(url.as_str())),
        )
    }

    /// Why this computer's server is not running, and the way back: without it the list lacks this
    /// machine.
    pub(super) fn render_server_problem(
        &self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let network = self.state.network_access()?;
        let reason = network.server_problem()?.to_owned();
        let start = self.start_server_button("server-problem-start", network, cx);
        // The log of a server that was stopped on purpose is of no interest here.
        let log = network
            .notice
            .is_some()
            .then(|| Self::open_log_button("server-problem-log", network))
            .flatten();
        let buttons = start.is_some() || log.is_some();
        Some(
            div()
                .flex_none()
                .my_2()
                .p_2()
                .flex()
                .flex_col()
                .gap_2()
                .rounded_md()
                .text_xs()
                .bg(tokens.warning_surface)
                .text_color(tokens.warning_foreground)
                .child(
                    div()
                        .id("server-problem")
                        .test_support()
                        .role(Role::Alert)
                        .aria_label(reason.clone())
                        .child(reason),
                )
                .when(buttons, |d| {
                    d.child(div().flex().gap_2().children(start).children(log))
                }),
        )
    }

    /// That the app has replaced the server by itself, until the user has seen it.
    pub(super) fn render_replacement_notice(
        &self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let (pid, text) = self.state.network_access()?.replacement_notice()?;
        (self.replacement_seen != Some(pid)).then(|| {
            div()
                .flex_none()
                .my_2()
                .p_2()
                .flex()
                .flex_col()
                .items_start()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(tokens.border)
                .text_xs()
                .child(
                    div()
                        .id("server-replaced")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(text)
                        .child(text),
                )
                .child(
                    Button::new("server-replaced-dismiss")
                        .outline()
                        .small()
                        .label("OK")
                        .accessibility_label("Dismiss the notice about the replaced server")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.replacement_seen = Some(pid);
                            cx.notify();
                        })),
                )
        })
    }

    /// That the server is from an older or newer build than this app, and the way out. `ids`: for
    /// the text, the button that restarts now, and the one for when nothing runs.
    pub(super) fn render_build_notice(
        &self,
        ids: [&'static str; 3],
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let network = self.state.network_access()?;
        let notice = network.build_notice()?;
        let text = SharedString::from(notice.text);
        let busy = network.server.action.is_some();
        let when_idle = notice.when_idle.map(|when_idle| {
            let (label, name, wait) = match when_idle {
                WhenIdle::Offered => (
                    "Restart when idle",
                    "Restart the server when nothing is running",
                    true,
                ),
                WhenIdle::Waiting => (
                    "Cancel restart",
                    "Don't restart the server when nothing is running",
                    false,
                ),
            };
            Button::new(ids[2])
                .outline()
                .small()
                .label(label)
                .accessibility_label(name)
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, _| {
                    this.backend.execute(Command::RestartServerWhenIdle(wait));
                }))
        });
        Some(
            div()
                .flex_none()
                .my_2()
                .p_2()
                .flex()
                .flex_col()
                .items_start()
                .gap_2()
                .rounded_md()
                .text_xs()
                .bg(tokens.warning_surface)
                .text_color(tokens.warning_foreground)
                .child(
                    div()
                        .id(ids[0])
                        .test_support()
                        .role(Role::Status)
                        .aria_label(text.clone())
                        .child(text),
                )
                .when(notice.restart, |d| {
                    let now = Button::new(ids[1])
                        .primary()
                        .small()
                        .label("Restart now")
                        .accessibility_label("Restart the server now")
                        .disabled(busy)
                        .on_click(
                            cx.listener(|this, _, _, _| this.control_server(ServerAction::Restart)),
                        );
                    d.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(now)
                            .children(when_idle),
                    )
                }),
        )
    }

    pub(super) fn settings_server(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let Some(network) = self.state.network_access().cloned() else {
            return hint("This app runs no server on this computer.", &tokens).into_any_element();
        };
        let fact = |id: &'static str, name: &'static str, value: String| {
            div()
                .flex()
                .gap_3()
                .text_sm()
                .child(
                    div()
                        .w(px(110.))
                        .flex_none()
                        .text_color(tokens.muted_foreground)
                        .child(name),
                )
                .child(
                    div()
                        .id(id)
                        .test_support()
                        .role(Role::Label)
                        .aria_label(format!("{name}: {value}"))
                        .child(value),
                )
        };
        let mut facts = div().flex().flex_col().gap_1().child(fact(
            "server-state",
            "Status",
            network.server_state().into(),
        ));
        if let Some(process) = &network.server.process {
            let version = process.version.clone();
            let build = process.build.as_ref().map(Build::identity);
            let up = process
                .started_at
                .map(|since| uptime(since, chrono::Utc::now()));
            let unknown = || "Unknown".to_owned();
            facts = facts
                .child(fact(
                    "server-version",
                    "Version",
                    version.unwrap_or_else(unknown),
                ))
                .child(fact("server-build", "Build", build.unwrap_or_else(unknown)))
                .child(fact("server-uptime", "Uptime", up.unwrap_or_else(unknown)))
                .child(fact("server-pid", "Process ID", process.pid.to_string()))
                .child(fact("server-port", "Port", network.port.to_string()));
        }
        facts = facts.child(fact("app-build", "This app", Build::this().to_string()));

        let out_of_reach = network.server_out_of_reach();
        let busy = network.server.action.is_some();
        let running = network.server.process.is_some();
        let cant_restart = network.server.cant_restart.is_some();
        let control = |id, label, name, action| {
            let blocked = action == ServerAction::Restart && cant_restart;
            Button::new(id)
                .outline()
                .small()
                .label(label)
                .accessibility_label(name)
                .disabled(busy || blocked || out_of_reach.is_some())
                .on_click(cx.listener(move |this, _, _, _| this.control_server(action)))
        };
        let buttons = div()
            .flex()
            .gap_2()
            .when(running, |d| {
                d.child(control(
                    "server-restart",
                    "Restart",
                    "Restart the server",
                    ServerAction::Restart,
                ))
                .child(control(
                    "server-stop",
                    "Stop",
                    "Stop the server",
                    ServerAction::Stop,
                ))
            })
            .children(self.start_server_button("server-start", &network, cx))
            .children(Self::open_log_button("server-log", &network));
        let note = |text: SharedString| {
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(text)
        };

        div()
            .id("settings-server")
            .test_support()
            .flex()
            .flex_col()
            .gap_3()
            .child(heading("Server", &tokens))
            .children(
                network
                    .server_problem()
                    .filter(|_| network.notice.is_some())
                    .map(|reason| {
                        div()
                            .id("settings-server-problem")
                            .test_support()
                            .role(Role::Alert)
                            .aria_label(reason.to_owned())
                            .p_2()
                            .rounded_md()
                            .text_xs()
                            .bg(tokens.warning_surface)
                            .text_color(tokens.warning_foreground)
                            .child(reason.to_owned())
                    }),
            )
            .children(self.render_build_notice(
                [
                    "settings-server-build-notice",
                    "settings-server-build-restart",
                    "settings-server-build-when-idle",
                ],
                &tokens,
                cx,
            ))
            .child(facts)
            .child(buttons)
            .map(|d| match out_of_reach {
                Some(reason) => d.child(
                    note(reason.into())
                        .id("server-out-of-reach")
                        .test_support()
                        .role(Role::Label)
                        .aria_label(reason),
                ),
                None => d
                    .child(note(
                        "The server reads your login shell's environment, such as PATH, when it \
                         starts. Restart it to pick up changes."
                            .into(),
                    ))
                    .child(note(TERMINALS.into()))
                    .child(note(
                        "A stopped server starts again with the app's next launch.".into(),
                    )),
            })
            .into_any_element()
    }
}
