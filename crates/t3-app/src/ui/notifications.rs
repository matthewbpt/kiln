//! Desktop notifications in the window: running the model's alerts through the delivery,
//! the in-app toasts, and Settings → Notifications (T3's *Thread notifications* and *In-app
//! notifications*). What alerts and when is [`crate::model::notifications`]; this is the glue.

use std::rc::Rc;

use chrono::{DateTime, Utc};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{IconName, Sizable as _};
use gpui_kit::*;

use super::Workspace;
use crate::model::notifications::{Context as Where, Reason, Sound, present};
use crate::model::{NotificationMode, NotificationSettings, ThreadId};
use crate::notify::{Delivery, Desktop};
use crate::theme::ActiveTokens as _;

impl Workspace {
    /// Installs how alerts reach the user (the platform's by default in the app; tests fake it).
    pub fn set_notification_delivery(&mut self, delivery: Rc<dyn Delivery>) {
        self.delivery = delivery;
    }

    /// Whether the window counts as the one in front. It follows the OS on its own; this is for
    /// tests, whose headless windows are never in front.
    #[doc(hidden)]
    pub fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
    }

    pub fn set_notification_settings(
        &mut self,
        settings: NotificationSettings,
        cx: &mut Context<Self>,
    ) {
        self.state.set_notification_settings(settings);
        // Turning it on starts watching from how things stand now.
        self.process_notifications(Utc::now());
        self.save_preferences(cx);
        cx.notify();
    }

    /// Runs the alerts earned by the threads as they stand at `now` through the delivery.
    pub(super) fn process_notifications(&mut self, now: DateTime<Utc>) {
        let alerts = self.state.take_alerts(now);
        if alerts.is_empty() {
            return;
        }
        let settings = self.state.notification_settings();
        // A burst of alerts plays each sound once (T3 coalesces them).
        let mut played: Vec<Sound> = Vec::new();
        for alert in alerts {
            let shown = present(
                &alert,
                settings,
                Where {
                    window_focused: self.window_active,
                    open_thread: self.state.selected(),
                },
            );
            if let Some(sound) = shown.sound
                && !played.contains(&sound)
            {
                played.push(sound);
                self.delivery.play(sound);
            }
            if shown.desktop {
                let clicks = self.notification_clicks.clone();
                let thread = alert.thread.clone();
                self.delivery.show(
                    Desktop {
                        title: alert.reason.title().to_owned(),
                        body: alert.body.clone(),
                    },
                    Box::new(move || {
                        let _ = clicks.try_send(thread);
                    }),
                );
            }
            if shown.toast {
                self.state.push_toast(alert);
            }
        }
    }

    /// A notification was clicked: bring the app forward and open its thread.
    pub(super) fn open_from_notification(
        &mut self,
        thread: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.activate(true);
        window.activate_window();
        if self.state.thread(thread).is_some() {
            self.select_thread(thread, window, cx);
        }
    }

    /// The in-app toasts, stacked at the window's bottom right.
    pub(super) fn render_toasts(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        div()
            .id("toasts")
            .test_support()
            .absolute()
            .bottom_4()
            .right_4()
            .flex()
            .flex_col()
            .gap_2()
            .children(self.state.toasts().iter().map(|toast| {
                let id = toast.id;
                let thread = toast.alert.thread.clone();
                let tint = match toast.alert.reason {
                    Reason::Completion => tokens.success,
                    Reason::Failed | Reason::Limited => tokens.error,
                    _ => tokens.warning,
                };
                div()
                    .id(SharedString::from(format!("toast-{id}")))
                    .test_support()
                    // Clicks on a toast are for the toast, not what is under it.
                    .occlude()
                    .w(px(320.))
                    .flex()
                    .items_start()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.popover)
                    .shadow_lg()
                    .child(
                        div()
                            .mt_1()
                            .size(px(8.))
                            .flex_none()
                            .rounded_full()
                            .bg(tint),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(toast.alert.reason.title()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(tokens.muted_foreground)
                                    .truncate()
                                    .child(toast.alert.body.clone()),
                            )
                            .child(
                                div().flex().child(
                                    Button::new(SharedString::from(format!("toast-open-{id}")))
                                        .outline()
                                        .small()
                                        .label("Open thread")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_thread(&thread, window, cx)
                                        })),
                                ),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("toast-dismiss-{id}")))
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.dismiss_toast(id);
                                cx.notify();
                            })),
                    )
            }))
    }

    /// The *Notifications* section of Settings.
    pub(super) fn render_notification_settings(
        &mut self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let settings = self.state.notification_settings();
        let row = |title: &'static str, description: &'static str| {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(div().child(title))
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(description),
                )
        };
        div()
            .id("settings-notifications")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted_foreground)
                    .child("NOTIFICATIONS"),
            )
            .child(row(
                "Thread notifications",
                "System alerts when a thread finishes, fails, or needs input or approval. \
                 Applies to this device while t3r is open.",
            ))
            .child(div().flex().flex_wrap().gap_1().children(
                NotificationMode::ALL.into_iter().map(|mode| {
                    let button =
                        Button::new(SharedString::from(format!("notify-mode-{}", mode.wire())))
                            .small()
                            .label(mode.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut settings = this.state.notification_settings();
                                settings.mode = mode;
                                this.set_notification_settings(settings, cx);
                            }));
                    if mode == settings.mode {
                        button.primary()
                    } else {
                        button.outline()
                    }
                }),
            ))
            .child(
                div()
                    .id("notify-in-app")
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(row(
                        "In-app notifications",
                        "Show a toast when another thread finishes, fails, or needs input or \
                         approval while this app has focus.",
                    ))
                    .child(
                        Switch::new("notify-in-app-switch")
                            .checked(settings.in_app)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let mut settings = this.state.notification_settings();
                                settings.in_app = *checked;
                                this.set_notification_settings(settings, cx);
                            })),
                    ),
            )
    }
}
