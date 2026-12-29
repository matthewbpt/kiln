//! Quit, and Quit and Stop Server.
//!
//! A server that is a process of its own goes on when the app quits. Quit, and closing the window,
//! say so until the user ticks "Don't show again". Quit and Stop Server stops it first, asking as
//! Settings does if that cuts work off, and stays open if it doesn't stop.
//!
//! Only what the user does in the app asks: logging out, a signal and the Dock's Quit end the app
//! without coming through here, so the notice can't hold them up.

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_server::control::Work;

use super::backdrop::modal_backdrop;
use super::{Quit, QuitAndStopServer, Workspace};
use crate::model::network::ServerAction;
use crate::model::server::confirmation;
use crate::model::{Command, NetworkAccess};
use crate::theme::ActiveTokens as _;

pub(super) struct QuitDialog {
    step: Step,
    /// The button Enter presses, or the dialog itself while it has none.
    focus: FocusHandle,
    /// What had focus before.
    before: Option<FocusHandle>,
}

enum Step {
    /// The server goes on.
    Notice {
        never_again: bool,
    },
    /// The server is to say what stopping it would cut off.
    Asking,
    /// Stopping the server would cut this off. `None`: it did not say.
    CutsOff(Option<Work>),
    Stopping,
    /// The server goes on, against the user's wish, and why.
    NotStopped(String),
}

impl Step {
    /// `network`: of the server that is asked about.
    fn title_and_detail(&self, network: Option<&NetworkAccess>) -> (String, String) {
        let (title, detail) = match self {
            Step::Notice { .. } => {
                let mut detail = "Agents, Telegram and your phone keep working after you quit. \
                                  Open Kiln again to pick up where they are."
                    .to_owned();
                if let Some(reachable) = network.and_then(NetworkAccess::stays_reachable) {
                    detail.push(' ');
                    detail.push_str(reachable);
                }
                ("The server keeps running", detail)
            }
            Step::Asking => (
                "Stop the server?",
                "Finding out what is running, which a stop would cut off…".to_owned(),
            ),
            Step::CutsOff(work) => {
                let asked = confirmation(ServerAction::Stop, work.as_ref());
                return (asked.title, asked.detail.join(" "));
            }
            Step::Stopping => (
                "Stopping the server…",
                "Kiln quits once the server has stopped.".to_owned(),
            ),
            Step::NotStopped(reason) => ("The server did not stop", reason.clone()),
        };
        (title.to_owned(), detail)
    }
}

/// The app's menu on macOS, and Quit while no window is in front (all are minimised). Elsewhere
/// the command palette has Quit and Stop Server.
pub fn install_quit(workspace: &Entity<Workspace>, window: AnyWindowHandle, cx: &mut App) {
    if cfg!(target_os = "macos") {
        // An item whose action the window doesn't take is dimmed.
        cx.set_menus(vec![Menu::new("Kiln").items([
            MenuItem::action("Quit and Stop Server", QuitAndStopServer),
            MenuItem::action("Quit Kiln", Quit),
        ])]);
    }
    let workspace = workspace.downgrade();
    cx.on_action(move |_: &Quit, cx| {
        let workspace = workspace.clone();
        // The window may be the one that passed the action on.
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| workspace.quit(window, cx))
            });
        });
    });
}

impl Workspace {
    pub(super) fn server_can_stop(&self) -> bool {
        self.state
            .network_access()
            .is_some_and(NetworkAccess::can_stop_on_quit)
    }

    /// Quits, unless there is something to say first. The app ends when its window closes.
    pub(super) fn quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_close(window, cx) {
            window.remove_window();
        }
    }

    /// Whether the window may close now. If not, the dialog says why.
    pub(super) fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.quit_dialog.is_some() {
            window.activate_window();
            return false;
        }
        let server_goes_on = self
            .state
            .network_access()
            .is_some_and(NetworkAccess::outlives_the_app);
        if !server_goes_on || self.quit_notice_dismissed {
            return true;
        }
        self.show_quit_step(Step::Notice { never_again: false }, window, cx);
        false
    }

    pub(super) fn quit_and_stop_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let asking = matches!(
            self.quit_dialog.as_ref().map(|dialog| &dialog.step),
            Some(Step::Asking | Step::CutsOff(_) | Step::Stopping)
        );
        if asking || !self.server_can_stop() {
            return;
        }
        self.show_quit_step(Step::Asking, window, cx);
        self.backend.execute(Command::AskServerWork);
    }

    /// The server's answer to what a stop would cut off: the user decides, unless that is nothing.
    pub(super) fn server_work(&mut self, work: Option<Work>) {
        let Some(dialog) = &mut self.quit_dialog else {
            return;
        };
        if !matches!(dialog.step, Step::Asking) {
            return;
        }
        if work.as_ref().is_some_and(Work::is_empty) {
            self.stop_server_and_quit(false);
        } else {
            dialog.step = Step::CutsOff(work);
        }
    }

    /// Work has started since the server said that nothing runs, so it goes on.
    pub(super) fn server_stop_cuts_off(&mut self, work: Option<Work>) {
        if let Some(dialog) = &mut self.quit_dialog
            && matches!(dialog.step, Step::Stopping)
        {
            dialog.step = Step::CutsOff(work);
        }
    }

    /// The dialog is open: it says how that goes. `confirmed`: the user has agreed to what that
    /// cuts off.
    fn stop_server_and_quit(&mut self, confirmed: bool) {
        if let Some(dialog) = &mut self.quit_dialog {
            dialog.step = Step::Stopping;
            self.backend.execute(Command::StopServer { confirmed });
        }
    }

    /// The server's answer: whether the app is to quit now.
    pub(super) fn server_stopped(&mut self, result: Result<(), String>) -> bool {
        let Some(dialog) = &mut self.quit_dialog else {
            return false;
        };
        if !matches!(dialog.step, Step::Stopping) {
            return false;
        }
        match result {
            Ok(()) => true,
            Err(reason) => {
                dialog.step = Step::NotStopped(reason);
                false
            }
        }
    }

    fn show_quit_step(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        let before = match self.quit_dialog.take() {
            Some(dialog) => dialog.before,
            None => window.focused(cx),
        };
        let focus = cx.focus_handle().tab_stop(true);
        focus.focus(window, cx);
        self.quit_dialog = Some(QuitDialog {
            step,
            focus,
            before,
        });
        // It may be minimised, or behind others.
        window.activate_window();
        cx.notify();
    }

    /// Stays in the app. Not while the server is stopping: that can't be taken back.
    pub(super) fn cancel_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self
            .quit_dialog
            .take_if(|dialog| !matches!(dialog.step, Step::Stopping))
        else {
            return;
        };
        match dialog.before {
            Some(before) => before.focus(window, cx),
            None => self.focus.focus(window, cx),
        }
        cx.notify();
    }

    /// Keeps "Don't show again", if it is ticked.
    fn answer_quit_notice(&mut self, cx: &mut Context<Self>) {
        if let Some(QuitDialog {
            step: Step::Notice { never_again: true },
            ..
        }) = self.quit_dialog
        {
            self.quit_notice_dismissed = true;
            self.save_preferences(cx);
        }
    }

    pub(super) fn render_quit_dialog(
        &self,
        dialog: &QuitDialog,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let tokens = *cx.tokens();
        let (title, detail) = dialog.step.title_and_detail(self.state.network_access());
        let stop = |cx: &mut Context<Self>| {
            Button::new("quit-stop-server")
                .danger()
                .small()
                .label("Quit and Stop Server")
                .on_click(cx.listener(|this, _, window, cx| match &this.quit_dialog {
                    Some(QuitDialog {
                        step: Step::CutsOff(_),
                        ..
                    }) => {
                        this.stop_server_and_quit(true);
                        cx.notify();
                    }
                    _ => {
                        this.answer_quit_notice(cx);
                        this.quit_and_stop_server(window, cx);
                    }
                }))
        };
        let cancel = Button::new("quit-cancel")
            .outline()
            .small()
            .label("Cancel")
            .on_click(cx.listener(|this, _, window, cx| this.cancel_quit(window, cx)));
        let leave = Button::new("quit-leave")
            .primary()
            .small()
            .on_click(cx.listener(|this, _, window, cx| {
                this.answer_quit_notice(cx);
                window.remove_window();
            }));
        let buttons = div().flex().justify_end().gap_2().pt_1();
        let buttons = match &dialog.step {
            Step::Notice { .. } => Some(
                buttons
                    .child(cancel)
                    .when(self.server_can_stop(), |buttons| buttons.child(stop(cx)))
                    .child(leave.label("Quit").track_focus(&dialog.focus)),
            ),
            Step::CutsOff(_) => Some(
                buttons
                    .child(cancel.track_focus(&dialog.focus))
                    .child(stop(cx)),
            ),
            Step::Stopping => None,
            // Nobody has to wait for the server's answer.
            Step::Asking | Step::NotStopped(_) => Some(
                buttons
                    .child(cancel.track_focus(&dialog.focus))
                    .child(leave.label("Quit Anyway")),
            ),
        };
        let card = div()
            .id("quit-dialog")
            .test_support()
            .role(Role::AlertDialog)
            .aria_label(format!("{title} {detail}"))
            .when(buttons.is_none(), |card| card.track_focus(&dialog.focus))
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
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(detail),
            )
            .when_some(
                match dialog.step {
                    Step::Notice { never_again } => Some(never_again),
                    _ => None,
                },
                |card, never_again| {
                    card.child(
                        Checkbox::new("quit-never-again")
                            .label("Don't show again")
                            .checked(never_again)
                            .on_click(cx.listener(|this, ticked: &bool, _, cx| {
                                if let Some(dialog) = &mut this.quit_dialog {
                                    dialog.step = Step::Notice {
                                        never_again: *ticked,
                                    };
                                    cx.notify();
                                }
                            })),
                    )
                },
            )
            .children(buttons);
        modal_backdrop("quit-backdrop", px(120.), card)
    }
}
