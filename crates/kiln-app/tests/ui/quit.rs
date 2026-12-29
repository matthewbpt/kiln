//! What Quit and closing the window do to a server that is a process of its own (#158).

use gpui_kit::VisualTestContext;
use gpui_kit::test::TestQueryExt as _;
use kiln_app::model::network::{
    BuiltInTailscale, Hosting, NetworkAccess, ServerAction, TailnetState,
};
use kiln_app::ui::{Quit, QuitAndStopServer};
use kiln_server::control::Work;

use super::*;

/// This computer's server, started by an app or by its user.
fn server(started_by_app: bool) -> NetworkAccess {
    NetworkAccess {
        hosting: Hosting::Attached,
        started_by_app,
        stops_on_quit: false,
        port: 3774,
        remote_access: false,
        switching: false,
        notice: None,
        addresses: Vec::new(),
        devices: Vec::new(),
        pending: Vec::new(),
        devices_error: None,
        tailscale: None,
        server: Default::default(),
    }
}

struct Opened {
    window: WindowHandle<Root>,
    workspace: Entity<Workspace>,
    commands: Rc<RefCell<Vec<Command>>>,
    pushed: Pushed,
}

fn opened(cx: &mut TestAppContext, network: Option<NetworkAccess>) -> Opened {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let opened = Opened {
        window,
        workspace,
        commands,
        pushed,
    };
    if let Some(network) = network {
        opened.push(cx, Update::NetworkAccessChanged(Box::new(network)));
    }
    opened
}

impl Opened {
    fn push(&self, cx: &mut TestAppContext, update: Update) {
        let updates = self.pushed.borrow().clone().unwrap();
        updates.try_send(update).unwrap();
        cx.run_until_parked();
        if self.is_open(cx) {
            frame(cx, self.window);
        }
    }

    fn quit(&self, cx: &mut TestAppContext) {
        cx.dispatch_action(self.window.into(), Quit);
        self.settle(cx);
    }

    fn quit_and_stop(&self, cx: &mut TestAppContext) {
        cx.dispatch_action(self.window.into(), QuitAndStopServer);
        self.settle(cx);
    }

    /// The window manager's close button: whether the window goes.
    fn close(&self, cx: &mut TestAppContext) -> bool {
        let goes = VisualTestContext::from_window(self.window.into(), cx).simulate_close();
        self.settle(cx);
        goes
    }

    fn settle(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        if self.is_open(cx) {
            frame(cx, self.window);
        }
    }

    /// The app ends when its window closes.
    fn is_open(&self, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| !cx.windows().is_empty())
    }

    fn click(&self, cx: &mut TestAppContext, label: &str) {
        step_in(cx, self.window, &|window, cx| {
            click_label(window, label, cx)
        });
        self.settle(cx);
    }

    fn shows(&self, cx: &mut TestAppContext, label: &str) -> bool {
        cx.update_window(self.window.into(), |_, window, _| {
            window.try_find_by_label(label).is_some()
        })
        .unwrap()
    }

    fn dialog(&self, cx: &mut TestAppContext) -> Option<String> {
        cx.update_window(self.window.into(), |_, window, _| {
            let dialog = window.try_find("quit-dialog")?;
            assert_eq!(dialog.role(), Some(gpui_kit::Role::AlertDialog));
            Some(dialog.label().unwrap().to_owned())
        })
        .unwrap()
    }

    fn stops_asked(&self) -> usize {
        self.asked(&Command::StopServer { confirmed: true })
            + self.asked(&Command::StopServer { confirmed: false })
    }

    /// How often `wanted` was asked of the backend.
    fn asked(&self, wanted: &Command) -> usize {
        let commands = self.commands.borrow();
        commands.iter().filter(|command| *command == wanted).count()
    }

    /// The server says what a stop would cut off, as it was asked to.
    fn says(&self, cx: &mut TestAppContext, work: Option<Work>) {
        self.push(cx, Update::ServerWork(work));
    }

    fn says_nothing_runs(&self, cx: &mut TestAppContext) {
        self.says(cx, Some(Work::default()));
    }
}

#[gpui_kit::test]
fn quit_and_closing_the_window_both_say_that_the_server_goes_on(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));

    app.quit(cx);
    let said = app.dialog(cx).expect("the notice");
    for kept in ["Agents", "Telegram", "phone"] {
        assert!(said.contains(kept), "{said}");
    }
    cx.simulate_keystrokes(app.window.into(), "escape");
    app.settle(cx);
    assert!(app.dialog(cx).is_none() && app.is_open(cx));

    assert!(!app.close(cx), "the window closed without a word");
    assert!(app.dialog(cx).is_some());
    app.click(cx, "Quit");

    assert!(!app.is_open(cx));
    assert_eq!(app.stops_asked(), 0);
}

#[gpui_kit::test]
fn the_notice_is_answered_from_the_keyboard(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit(cx);

    step_in(cx, app.window, &|window, cx| {
        let keystroke = gpui_kit::Keystroke::parse("enter").unwrap();
        window.press("enter", cx);
        // A button is pressed when the key comes up.
        window.dispatch_event(
            gpui_kit::PlatformInput::KeyUp(gpui_kit::KeyUpEvent { keystroke }),
            cx,
        );
    });
    app.settle(cx);

    assert!(!app.is_open(cx));
}

#[gpui_kit::test]
fn dont_show_again_is_remembered_by_the_next_start(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let preferences = dir.path().join("ui-preferences.json");
    let use_file = |app: &Opened, cx: &mut TestAppContext| {
        step_in(cx, app.window, &|window, cx| {
            app.workspace.update(cx, |workspace, cx| {
                workspace.set_preferences_file(preferences.clone(), window, cx)
            })
        });
    };
    let app = opened(cx, Some(server(true)));
    use_file(&app, cx);
    app.quit(cx);
    app.click(cx, "Don't show again");
    app.click(cx, "Quit");
    assert!(!app.is_open(cx));

    let app = opened(cx, Some(server(true)));
    use_file(&app, cx);
    assert!(app.close(cx));
    assert!(app.dialog(cx).is_none());
    app.quit(cx);
    assert!(!app.is_open(cx));
}

#[gpui_kit::test]
fn quit_and_stop_server_waits_until_the_server_has_stopped(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit(cx);

    app.click(cx, "Quit and Stop Server");
    app.says_nothing_runs(cx);

    assert_eq!(app.stops_asked(), 1);
    let said = app.dialog(cx).expect("the wait");
    assert!(said.contains("Stopping"), "{said}");
    // Not before the server has.
    app.quit(cx);
    assert!(!app.close(cx) && app.is_open(cx));
    assert_eq!(app.stops_asked(), 1);

    app.push(cx, Update::ServerStopped(Ok(())));
    assert!(!app.is_open(cx));
}

/// For a moment none runs then, but the next one is on its way.
#[gpui_kit::test]
fn quit_and_stop_server_during_a_restart_stops_the_server_that_comes(cx: &mut TestAppContext) {
    let mut restarting = server(true);
    restarting.hosting = Hosting::Stopped;
    restarting.server.action = Some(ServerAction::Restart);
    let app = opened(cx, Some(restarting));
    app.quit_and_stop(cx);
    // None answers.
    app.says(cx, None);
    app.click(cx, "Quit and Stop Server");
    assert_eq!(app.stops_asked(), 1);
    let dialog = app.dialog(cx).unwrap();
    assert!(dialog.contains("Stopping the server"), "{dialog}");
    assert!(app.is_open(cx));

    app.push(cx, Update::ServerStopped(Ok(())));
    assert!(!app.is_open(cx));
}

/// Whatever Settings names before a stop, with the same words.
#[gpui_kit::test]
fn quit_and_stop_server_asks_before_it_cuts_any_work_off(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    for (work, named) in [
        (
            Work {
                turns: 1,
                ..Work::default()
            },
            "This cuts off 1 turn.",
        ),
        (
            Work {
                commands: vec!["npm".into()],
                ..Work::default()
            },
            "This cuts off `npm` in a terminal.",
        ),
        (
            Work {
                git_actions: 1,
                ..Work::default()
            },
            "This cuts off 1 Git action.",
        ),
        (
            Work {
                starting: true,
                ..Work::default()
            },
            "This cuts off a thread that is still starting.",
        ),
    ] {
        app.quit_and_stop(cx);
        app.says(cx, Some(work));
        let said = app.dialog(cx).expect("the question");
        assert!(said.contains("Stop the server?"), "{said}");
        assert!(said.contains(named), "{said}");
        assert!(said.contains("Ordinary terminals end for good"), "{said}");
        assert_eq!(app.stops_asked(), 0);
        app.click(cx, "Cancel");
        assert!(app.dialog(cx).is_none() && app.is_open(cx));
    }

    // The notice's button asks too.
    app.quit(cx);
    app.click(cx, "Quit and Stop Server");
    let turn = Work {
        turns: 1,
        ..Work::default()
    };
    app.says(cx, Some(turn));
    assert_eq!(app.stops_asked(), 0);
    app.click(cx, "Quit and Stop Server");
    assert_eq!(app.stops_asked(), 1);
}

/// Work that starts after the server said that nothing runs.
#[gpui_kit::test]
fn quit_and_stop_server_asks_when_work_has_started_meanwhile(cx: &mut TestAppContext) {
    let unasked = Command::StopServer { confirmed: false };
    let app = opened(cx, Some(server(true)));
    app.quit_and_stop(cx);
    app.says_nothing_runs(cx);
    assert_eq!(app.asked(&unasked), 1);

    let turn = Work {
        turns: 1,
        ..Work::default()
    };
    app.push(cx, Update::ServerStopCutsOff(Some(turn)));

    let said = app.dialog(cx).expect("the question");
    assert!(said.contains("This cuts off 1 turn."), "{said}");
    assert!(app.is_open(cx));
    app.click(cx, "Cancel");
    assert!(app.dialog(cx).is_none() && app.is_open(cx));
    assert_eq!(app.stops_asked(), 1);

    // Asked, it is the user's choice.
    app.quit_and_stop(cx);
    app.says_nothing_runs(cx);
    app.push(cx, Update::ServerStopCutsOff(None));
    app.click(cx, "Quit and Stop Server");
    assert_eq!(app.asked(&Command::StopServer { confirmed: true }), 1);
    assert_eq!(app.asked(&unasked), 2);
    app.push(cx, Update::ServerStopped(Ok(())));
    assert!(!app.is_open(cx));
}

#[gpui_kit::test]
fn quit_and_stop_server_asks_when_the_server_does_not_say_what_runs(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit_and_stop(cx);
    app.says(cx, None);
    let said = app.dialog(cx).expect("the question");
    assert!(said.contains("didn't say what is running"), "{said}");
    assert_eq!(app.stops_asked(), 0);
    app.click(cx, "Quit and Stop Server");
    assert_eq!(app.stops_asked(), 1);
}

#[gpui_kit::test]
fn quitting_goes_on_while_the_server_has_not_said_what_runs(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit_and_stop(cx);
    app.quit_and_stop(cx);
    assert_eq!(app.asked(&Command::AskServerWork), 1, "it is asked once");
    app.click(cx, "Cancel");
    assert!(app.dialog(cx).is_none());
    // Too late: the user has changed their mind.
    app.says_nothing_runs(cx);
    assert!(app.dialog(cx).is_none() && app.is_open(cx));

    app.quit_and_stop(cx);
    app.click(cx, "Quit Anyway");
    assert!(!app.is_open(cx));
    assert_eq!(app.stops_asked(), 0);
}

#[gpui_kit::test]
fn the_notice_says_when_other_devices_can_still_reach_the_server(cx: &mut TestAppContext) {
    let tailscale = |state| BuiltInTailscale {
        enabled: state != TailnetState::Off,
        hostname: "kiln".into(),
        state,
        can_toggle: true,
    };
    let serving = TailnetState::Serving {
        url: "https://kiln.tail1234.ts.net".into(),
    };
    let waiting = [
        TailnetState::Starting,
        TailnetState::SignIn { url: None },
        TailnetState::Approval,
        TailnetState::Failed {
            reason: "No network.".into(),
        },
    ];
    let waiting = waiting.into_iter().flat_map(|state| {
        [
            (false, state.clone(), None),
            (true, state, Some("Network access stays on")),
        ]
    });
    let connected = [
        (false, TailnetState::Off, None),
        (true, TailnetState::Off, Some("Network access stays on")),
        (false, serving.clone(), Some("Tailscale stays on")),
        (true, serving, Some("Network access and Tailscale stay on")),
    ];
    for (remote_access, state, reached_by) in connected.into_iter().chain(waiting) {
        let network = NetworkAccess {
            remote_access,
            tailscale: Some(tailscale(state)),
            ..server(true)
        };
        let app = opened(cx, Some(network));
        app.quit(cx);
        let said = app.dialog(cx).expect("the notice");
        let reachable = "other devices can still reach the server";
        assert_eq!(said.contains(reachable), reached_by.is_some(), "{said}");
        assert!(said.contains(reached_by.unwrap_or_default()), "{said}");
        app.click(cx, "Quit");
    }
}

#[gpui_kit::test]
fn quit_and_stop_server_does_not_ask_when_nothing_runs(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit_and_stop(cx);
    assert_eq!(app.stops_asked(), 0, "the server has not said yet");
    app.says_nothing_runs(cx);
    assert_eq!(app.stops_asked(), 1);
}

#[gpui_kit::test]
fn a_server_that_did_not_stop_is_reported_and_the_app_stays(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit_and_stop(cx);
    app.says_nothing_runs(cx);

    app.push(cx, Update::ServerStopped(Err("It is stuck.".into())));

    let said = app.dialog(cx).expect("the report");
    assert!(
        said.contains("did not stop") && said.contains("It is stuck."),
        "{said}"
    );
    app.click(cx, "Quit Anyway");
    assert!(!app.is_open(cx));
}

#[gpui_kit::test]
fn a_server_the_user_started_is_not_offered_to_be_stopped(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(false)));
    app.quit_and_stop(cx);
    assert!(app.dialog(cx).is_none());
    assert_eq!(app.stops_asked(), 0);

    app.quit(cx);

    assert!(app.dialog(cx).is_some());
    assert!(!app.shows(cx, "Quit and Stop Server"));
}

/// Remote environments only, a server that stops with the app, and one that does not run.
#[gpui_kit::test]
fn nothing_is_said_when_no_server_goes_on(cx: &mut TestAppContext) {
    let tied = NetworkAccess {
        stops_on_quit: true,
        ..server(true)
    };
    let stopped = NetworkAccess {
        hosting: Hosting::Stopped,
        ..server(true)
    };
    for network in [None, Some(tied), Some(stopped)] {
        let app = opened(cx, network);
        assert!(app.close(cx));
        app.quit(cx);
        assert!(!app.is_open(cx));
    }
}

/// Linux has no menu bar: the command palette has the item there.
#[gpui_kit::test]
fn the_palette_offers_quit_and_stop_server_for_the_apps_own_server(cx: &mut TestAppContext) {
    for started_by_app in [true, false] {
        let app = opened(cx, Some(server(started_by_app)));
        let offered = cx.update(|cx| {
            let items = app.workspace.read(cx).state().palette_items(&str::to_owned);
            items
                .iter()
                .any(|item| item.title == "Quit and Stop Server")
        });
        assert_eq!(offered, started_by_app);
        cx.update_window(app.window.into(), |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
    }
}

/// The close button we draw ourselves, with client-side decorations.
#[gpui_kit::test]
fn linuxs_own_close_button_says_it_too(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    cx.update(|cx| kiln_app::ui::set_window_platform(kiln_app::ui::Platform::Linux, cx));
    cx.simulate_window_decorations_change(
        app.window.into(),
        gpui_kit::Decorations::Client {
            tiling: Default::default(),
        },
    );
    app.settle(cx);
    step_in(cx, app.window, &|window, cx| {
        window.click("window-close", cx)
    });
    app.settle(cx);
    assert!(app.is_open(cx) && app.dialog(cx).is_some());
}
