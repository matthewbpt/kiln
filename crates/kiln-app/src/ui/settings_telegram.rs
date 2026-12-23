use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputState},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_client::session::RpcError;
use kiln_protocol::telegram::{self, Action, Mode, Status};
use serde_json::{Value, json};

use super::Workspace;
use crate::model::{ConnectionState, EnvironmentId};
use crate::theme::ActiveTokens as _;

const SETUP_GUIDE: [(&str, &str); 4] = [
    (
        "telegram-setup-1",
        "1. In Telegram, open @BotFather and send /newbot.",
    ),
    (
        "telegram-setup-2",
        "2. Choose a name and a username ending in \"bot\".",
    ),
    ("telegram-setup-3", "3. Paste the token it gives you below."),
    (
        "telegram-setup-note",
        "Use a separate bot for each Kiln server. Alerts arrive only while this server is running.",
    ),
];

pub(super) struct TelegramUi {
    environment: EnvironmentId,
    online: bool,
    token: Entity<InputState>,
    status: Option<Status>,
    notice: Option<(String, bool)>,
    _subscription: Option<Task<()>>,
    request: Option<Task<()>>,
}

impl Workspace {
    pub(super) fn has_telegram(&self) -> bool {
        self.state.environments().iter().any(|env| env.telegram)
    }

    fn telegram_ui(
        &self,
        environment: EnvironmentId,
        online: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TelegramUi {
        let session = self.backend.telegram_session(&environment);
        let subscription = session.map(|session| {
            let mut stream = session.stream(telegram::SUBSCRIBE, json!({}));
            cx.spawn(async move |this, cx| {
                while let Some(item) = stream.next().await {
                    let result = item.map_err(error_message).and_then(decode_status);
                    let failed = result.is_err();
                    if this
                        .update(cx, |this, cx| {
                            if let Some(ui) = this.telegram.as_mut() {
                                match result {
                                    Ok(status) => ui.status = Some(status),
                                    Err(error) => {
                                        ui.status = None;
                                        ui.notice = Some((error, true));
                                    }
                                }
                                cx.notify();
                            }
                        })
                        .is_err()
                        || failed
                    {
                        break;
                    }
                }
            })
        });
        let token = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Token from @BotFather");
            input.set_masked(true, window, cx);
            input
        });
        TelegramUi {
            environment,
            online,
            token,
            status: None,
            // Say so rather than load for ever when there is no connection to ask.
            notice: (online && subscription.is_none()).then(|| {
                (
                    "Could not reach this server's Telegram settings.".into(),
                    true,
                )
            }),
            _subscription: subscription,
            request: None,
        }
    }

    fn telegram_request(
        &mut self,
        tag: &'static str,
        payload: Value,
        success: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        let Some(ui) = self.telegram.as_mut().filter(|ui| ui.request.is_none()) else {
            return;
        };
        let Some(session) = self.backend.telegram_session(&ui.environment) else {
            ui.notice = Some(("The server is offline.".into(), true));
            cx.notify();
            return;
        };
        ui.notice = None;
        ui.request = Some(cx.spawn(async move |this, cx| {
            let result = session.call(tag, payload).await.map_err(error_message);
            let _ = this.update(cx, |this, cx| {
                if let Some(ui) = this.telegram.as_mut() {
                    ui.request = None;
                    ui.notice = match result {
                        Ok(_) => success.map(|message| (message.into(), false)),
                        Err(error) => Some((error, true)),
                    };
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn telegram_action(&mut self, action: Action, cx: &mut Context<Self>) {
        self.telegram_request(
            telegram::CONFIGURE,
            json!(action),
            matches!(action, Action::Test).then_some("Test message sent."),
            cx,
        );
    }

    pub(super) fn settings_telegram(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let environments: Vec<_> = self
            .state
            .environments()
            .iter()
            .filter(|env| env.telegram)
            .map(|env| {
                (
                    env.id.clone(),
                    env.label.clone(),
                    env.connection == ConnectionState::Connected,
                )
            })
            .collect();
        let selection = self
            .telegram
            .as_ref()
            .and_then(|ui| environments.iter().find(|env| env.0 == ui.environment))
            .or_else(|| environments.first());
        let Some((id, _, online)) = selection else {
            return div().into_any_element();
        };
        if !self
            .telegram
            .as_ref()
            .is_some_and(|ui| &ui.environment == id && ui.online == *online)
        {
            self.telegram = Some(self.telegram_ui(id.clone(), *online, window, cx));
        }
        let ui = self.telegram.as_ref().expect("Telegram settings open");
        let status = ui.status.clone();
        let busy = ui.request.is_some();
        let mut content = div()
            .flex()
            .flex_col()
            .gap_3()
            .id("settings-telegram")
            .test_support()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Telegram"),
            );
        if environments.len() > 1 {
            content = content.child(div().flex().flex_wrap().gap_2().children(
                environments.iter().map(|(environment, label, online)| {
                    let active = environment == id;
                    let env = environment.clone();
                    let online = *online;
                    let button = Button::new(SharedString::from(format!(
                        "telegram-server-{}",
                        environment.as_str()
                    )))
                    .label(label.clone())
                    .small()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.telegram = Some(this.telegram_ui(env.clone(), online, window, cx));
                        cx.notify();
                    }));
                    let button = button.toggled(active);
                    if active {
                        button.primary()
                    } else {
                        button.outline()
                    }
                }),
            ));
        }
        if let Some((notice, error)) = &ui.notice {
            let color = if *error {
                cx.tokens().error
            } else {
                cx.tokens().foreground
            };
            content =
                content.child(telegram_text("telegram-notice", notice.clone()).text_color(color));
        }
        if !online {
            return content
                .child(telegram_text("telegram-offline", "The server is offline."))
                .into_any_element();
        }
        let Some(status) = status else {
            return content
                .when(ui.notice.is_none(), |d| {
                    d.child(telegram_text(
                        "telegram-loading",
                        "Loading Telegram settings…",
                    ))
                })
                .into_any_element();
        };
        let connected = status.bot_name.is_some();
        let paired = status.paired_user_id.is_some();
        let token = ui.token.clone();
        let state_label = match (connected, paired, status.problem.is_some()) {
            (_, _, true) => "Telegram needs attention",
            (_, true, false) => "Paired",
            (true, false, false) => "Connected",
            _ => "No bot connected",
        };
        content
            .child(telegram_text("telegram-status", state_label).font_weight(FontWeight::MEDIUM))
            .when_some(status.problem, |d, problem| d.child(telegram_text("telegram-problem", problem)))
            .when_some(status.bot_name, |d, name| d.child(telegram_text("telegram-bot-name", name)))
            .when_some(status.paired_user_id, |d, id| {
                d.child(
                    telegram_text("telegram-paired-user", format!("Paired with Telegram user ID {id}")),
                )
            })
            .when_some(status.chat_url, |d, url| d.child(
                div().flex().child(Button::new("telegram-open-chat")
                    .small().outline().label("Open bot chat")
                    .on_click(move |_, _, cx| {
                        if url.starts_with("https://t.me/") {
                            cx.open_url(&url);
                        }
                    }))
            ))
            .when(!connected, |d| d.child(setup_guide()))
            .child(div().flex().items_center().gap_2()
                .child(Input::new(&token).small().aria_label("Telegram bot token").disabled(busy))
                .child(Button::new("telegram-connect")
                    .small().primary().disabled(busy)
                    .label(if connected { "Replace token" } else { "Connect bot" })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let value = token.read(cx).value().trim().to_owned();
                        token.update(cx, |input, cx| input.set_value("", window, cx));
                        this.telegram_request(telegram::CONNECT, json!({"token": value}), None, cx);
                    }))))
            .child(telegram_text("telegram-privacy-warning", "Bot chat text passes through Telegram and is not end-to-end encrypted."))
            .child(div().flex().gap_2().children(
                [("full", "Full content", Mode::FullContent), ("alerts", "Alerts only", Mode::AlertsOnly)]
                    .into_iter().map(|(id, label, mode)| {
                        let button = Button::new(SharedString::from(format!("telegram-mode-{id}")))
                            .small().label(label)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| this.telegram_action(Action::SetMode { mode }, cx)));
                        let button = button.toggled(status.mode == mode);
                        if status.mode == mode {
                            button.primary()
                        } else {
                            button.outline()
                        }
                    })))
            .child(telegram_text("telegram-mode-warning", match status.mode {
                Mode::FullContent => "With full content, whoever controls your Telegram account can direct code execution on this server.",
                Mode::AlertsOnly => "Alerts only shares thread titles and reasons. The bot takes no messages or commands.",
            }))
            .child(
                div().flex().child(
                    Switch::new("telegram-completion-alerts")
                        .label("Completion alerts")
                        .accessibility_label("Completion alerts")
                        .checked(status.completion_alerts)
                        .disabled(busy)
                        .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                            let enabled = *enabled;
                            this.telegram_action(Action::SetCompletionAlerts { enabled }, cx)
                        })),
                ),
            )
            .child(
                div().flex().child(
                    Switch::new("telegram-remote-approvals")
                        .label("Remote approvals")
                        .accessibility_label("Remote approvals")
                        .checked(status.remote_approvals)
                        .disabled(busy || !paired || status.mode == Mode::AlertsOnly)
                        .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                            let enabled = *enabled;
                            this.telegram_action(Action::SetRemoteApprovals { enabled }, cx)
                        })),
                ),
            )
            .child(telegram_text("telegram-remote-approvals-info", match (status.mode, paired) {
                (Mode::AlertsOnly, _) => "Remote approvals need full content.",
                (Mode::FullContent, false) => "Pair an account to turn on remote approvals.",
                (Mode::FullContent, true) => "Adds Approve and Decline buttons to approval alerts. Approve allows that request once.",
            }))
            .when_some(status.pairing_code, |d, code| d.child(
                div().flex().flex_col().gap_1()
                    .child(telegram_text("telegram-pairing-info", "Open the bot chat, press Start, then send this one-time code within 10 minutes:"))
                    .child(div().flex().items_center().gap_2()
                        .child(telegram_text("telegram-pairing-code", code.clone())
                            .font_family(crate::theme::mono_font()))
                        .child(Button::new("telegram-copy-pairing-code")
                            .small().outline().label("Copy code")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_text(&code, "Pairing code copied", cx)
                            }))))
            ))
            .when(connected, |d| d.child(div().flex().flex_wrap().gap_2()
                .when(!paired, |d| d.child(
                    Button::new("telegram-pair").small().primary().label("Get pairing code").disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.telegram_action(Action::BeginPairing, cx)))
                ))
                .when(paired, |d| d.child(
                    Button::new("telegram-test").small().outline().label("Send test message").disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.telegram_action(Action::Test, cx)))
                ).child(
                    Button::new("telegram-unpair").small().outline().label("Unpair").disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.telegram_action(Action::Unpair, cx)))
                ))
                .child(Button::new("telegram-remove").small().outline().label("Remove token").disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.telegram_action(Action::Remove, cx))))))
            .into_any_element()
    }
}

/// How to get a bot and its token, for a server that has none.
fn setup_guide() -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .children(SETUP_GUIDE.map(|(id, text)| telegram_text(id, text)))
        .child(
            div().flex().child(
                Button::new("telegram-open-botfather")
                    .small()
                    .outline()
                    .label("Open @BotFather")
                    .on_click(|_, _, cx| cx.open_url("https://t.me/BotFather")),
            ),
        )
}

fn telegram_text(id: &'static str, text: impl Into<SharedString>) -> impl IntoElement + Styled {
    let text = text.into();
    div()
        .id(id)
        .test_support()
        .role(Role::Label)
        .aria_label(text.clone())
        .text_sm()
        .child(text)
}

fn decode_status(value: Value) -> Result<Status, String> {
    serde_json::from_value(value).map_err(|_| "Could not read the Telegram settings.".into())
}

fn error_message(error: RpcError) -> String {
    if let RpcError::Fail(value) = error
        && let Some(message) = value["message"].as_str()
    {
        return message.into();
    }
    "Could not complete the Telegram request.".into()
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use gpui_kit::test::TestWindowExt as _;

    use gpui_kit::{AppContext as _, Role, TestAppContext, WindowOptions};
    use kiln_protocol::telegram::Status;

    use super::{ConnectionState, Workspace};
    use crate::{demo::DemoBackend, model::Update, model::settings_nav::SettingsSection};

    #[gpui_kit::test]
    fn pairing_instructions_warnings_and_feedback_have_accessible_labels(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        cx.update(crate::init);
        let (window, workspace) = cx.update(|cx| {
            let backend = Rc::new(DemoBackend::new(runtime.handle().clone()));
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Workspace::new(backend, window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let mut environment = workspace.state.environments()[0].clone();
                environment.telegram = true;
                environment.connection = ConnectionState::Connected;
                workspace.state.apply(Update::EnvironmentUpserted(environment.clone()));
                workspace.open_settings_at(SettingsSection::Telegram, window, cx);
                let mut ui = workspace.telegram_ui(environment.id, true, window, cx);
                ui.status = Some(Status {
                    pairing_code: Some("example-code".into()),
                    ..Default::default()
                });
                ui.notice = Some(("Telegram rejected the bot token.".into(), true));
                workspace.telegram = Some(ui);
            });
            window.render_frame(cx);
            for (id, text) in [
                ("telegram-notice", "Telegram rejected the bot token."),
                ("telegram-privacy-warning", "Bot chat text passes through Telegram and is not end-to-end encrypted."),
                ("telegram-mode-warning", "With full content, whoever controls your Telegram account can direct code execution on this server."),
                ("telegram-pairing-info", "Open the bot chat, press Start, then send this one-time code within 10 minutes:"),
                ("telegram-pairing-code", "example-code"),
            ] {
                let label = window.find(id);
                assert_eq!(label.role(), Some(Role::Label));
                assert_eq!(label.label(), Some(text));
            }
            assert_eq!(window.find("settings-close").label(), Some("Close Settings"));
            let copy = window.find("telegram-copy-pairing-code");
            assert_eq!(copy.role(), Some(Role::Button));
            assert_eq!(copy.label(), Some("Copy code"));
            window.click("telegram-copy-pairing-code", cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some("example-code"),
            );
            for (id, text) in super::SETUP_GUIDE {
                assert_eq!(window.find(id).label(), Some(text));
            }
            let open = window.find("telegram-open-botfather");
            assert_eq!(open.role(), Some(Role::Button));
            assert_eq!(open.label(), Some("Open @BotFather"));
            window.click("telegram-open-botfather", cx);

            workspace.update(cx, |workspace, cx| {
                let status = workspace.telegram.as_mut().unwrap().status.as_mut().unwrap();
                status.bot_name = Some("Test".into());
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("telegram-connect").is_some());
            assert!(window.try_find("telegram-setup-1").is_none());
            assert!(window.try_find("telegram-open-botfather").is_none());
        })
        .unwrap();
        assert_eq!(cx.opened_url().as_deref(), Some("https://t.me/BotFather"));
    }
}
