//! What Quit and closing the window do to a server that is a process of its own (#158).

use gpui_kit::VisualTestContext;
use gpui_kit::test::TestQueryExt as _;
use kiln_app::model::SessionStatus;
use kiln_app::model::network::{Hosting, NetworkAccess, ServerAction};
use kiln_app::ui::{Quit, QuitAndStopServer};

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

/// A window whose threads are all idle.
fn opened(cx: &mut TestAppContext, network: Option<NetworkAccess>) -> Opened {
    let (window, workspace, commands, _, pushed) = open_with_hooks(cx);
    let opened = Opened {
        window,
        workspace,
        commands,
        pushed,
    };
    let mut snapshot = demo_snapshot(Utc::now());
    for thread in &mut snapshot.threads {
        thread.session = None;
        thread.has_pending_approval = false;
        thread.activity.run_active = false;
        thread.activity.running_subagent_count = None;
    }
    // A request still open in a transcript counts as a turn.
    snapshot.transcripts.clear();
    for thread in &snapshot.threads {
        let thread_id = thread.id.clone();
        let items = Vec::new();
        opened.push(cx, Update::TranscriptLoaded { thread_id, items });
    }
    opened.push(cx, Update::Snapshot(snapshot));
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
        let commands = self.commands.borrow();
        commands
            .iter()
            .filter(|command| **command == Command::StopServer)
            .count()
    }

    fn start_a_turn(&self, cx: &mut TestAppContext) {
        let snapshot = demo_snapshot(Utc::now());
        let mut thread = snapshot
            .threads
            .into_iter()
            .find(|thread| thread.id == ThreadId::new("t-relay"))
            .unwrap();
        thread.session = Some(SessionStatus::Running);
        thread.activity.run_active = true;
        self.push(cx, Update::ThreadUpserted(thread));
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
    assert_eq!(app.stops_asked(), 1);
    let dialog = app.dialog(cx).unwrap();
    assert!(dialog.contains("Stopping the server"), "{dialog}");
    assert!(app.is_open(cx));

    app.push(cx, Update::ServerStopped(Ok(())));
    assert!(!app.is_open(cx));
}

#[gpui_kit::test]
fn quit_and_stop_server_asks_first_only_when_turns_are_running(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.start_a_turn(cx);

    app.quit_and_stop(cx);
    let said = app.dialog(cx).expect("the question");
    assert!(said.contains("1 thread"), "{said}");
    assert_eq!(app.stops_asked(), 0);
    app.click(cx, "Cancel");
    assert!(app.dialog(cx).is_none() && app.is_open(cx));

    // The notice's button asks too.
    app.quit(cx);
    app.click(cx, "Quit and Stop Server");
    assert_eq!(app.stops_asked(), 0);
    app.click(cx, "Quit and Stop Server");
    assert_eq!(app.stops_asked(), 1);
}

#[gpui_kit::test]
fn quit_and_stop_server_does_not_ask_when_nothing_runs(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit_and_stop(cx);
    assert_eq!(app.stops_asked(), 1);
}

#[gpui_kit::test]
fn a_server_that_did_not_stop_is_reported_and_the_app_stays(cx: &mut TestAppContext) {
    let app = opened(cx, Some(server(true)));
    app.quit_and_stop(cx);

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
