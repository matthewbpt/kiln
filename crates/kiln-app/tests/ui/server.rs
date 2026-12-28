//! The Server section of Settings, and what the sidebar says when no server runs.

use kiln_app::model::network::{Hosting, LocalServer, NetworkAccess, ServerAction, ServerProcess};
use kiln_app::model::settings_nav::SettingsSection;
use kiln_server::control::Work;

use super::*;

fn running() -> NetworkAccess {
    NetworkAccess {
        hosting: Hosting::Attached,
        started_by_app: true,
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
        server: LocalServer {
            process: Some(ServerProcess {
                pid: 4242,
                version: Some("0.1.0".into()),
                started_at: Some(Utc::now() - chrono::Duration::minutes(125)),
            }),
            can_start: true,
            log: Some("/k/my logs/server.log".into()),
            ..LocalServer::default()
        },
    }
}

fn not_running() -> NetworkAccess {
    let mut network = running();
    network.hosting = Hosting::Stopped;
    network.server.process = None;
    network
}

struct Page {
    window: WindowHandle<Root>,
    commands: Rc<RefCell<Vec<Command>>>,
    pushed: Pushed,
}

impl Page {
    fn open(cx: &mut TestAppContext, network: NetworkAccess) -> Page {
        let (window, workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(900.)));
        cx.update_window(window.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_settings_at(SettingsSection::Server, window, cx)
            });
        })
        .unwrap();
        let page = Page {
            window,
            commands,
            pushed,
        };
        page.push(cx, Update::NetworkAccessChanged(Box::new(network)));
        page.commands.borrow_mut().clear();
        page
    }

    fn push(&self, cx: &mut TestAppContext, update: Update) {
        let pushed = self.pushed.borrow();
        pushed.as_ref().unwrap().try_send(update).unwrap();
        cx.run_until_parked();
    }

    fn see<T>(
        &self,
        cx: &mut TestAppContext,
        look: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App) -> T,
    ) -> T {
        let seen = cx.update_window(self.window.into(), |_, window, cx| {
            window.render_frame(cx);
            look(window, cx)
        });
        cx.run_until_parked();
        seen.unwrap()
    }

    fn click(&self, cx: &mut TestAppContext, id: &'static str) {
        self.see(cx, |window, cx| window.click(id, cx));
    }

    /// What was asked of the backend since the last look.
    fn asked(&self) -> Vec<Command> {
        self.commands.borrow_mut().drain(..).collect()
    }
}

fn control(action: ServerAction, confirmed: bool) -> Command {
    Command::ControlServer { action, confirmed }
}

#[gpui_kit::test]
fn the_server_section_shows_the_server_and_restarts_and_stops_it(cx: &mut TestAppContext) {
    let page = Page::open(cx, running());
    page.see(cx, |window, _| {
        for label in [
            "Status: Running",
            "Version: 0.1.0",
            "Uptime: 2 h 5 min",
            "Process ID: 4242",
        ] {
            assert!(window.try_find_by_label(label).is_some(), "{label}");
        }
        for name in [
            "Restart the server",
            "Stop the server",
            "Open the server's log",
        ] {
            let button = window.find_by_label(name);
            assert_eq!(button.role(), Some(gpui::Role::Button), "{name}");
        }
        assert!(window.try_find("server-problem").is_none());
    });

    page.click(cx, "server-restart");
    page.click(cx, "server-stop");
    page.click(cx, "server-log");

    assert_eq!(
        page.asked(),
        [
            control(ServerAction::Restart, false),
            control(ServerAction::Stop, false)
        ]
    );
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("file:///k/my%20logs/server.log")
    );
}

#[gpui_kit::test]
fn a_restart_that_would_cut_work_off_is_asked_about(cx: &mut TestAppContext) {
    let page = Page::open(cx, running());
    let ask = Update::ConfirmServerAction {
        action: ServerAction::Restart,
        work: Some(Work {
            turns: 2,
            ..Work::default()
        }),
    };
    page.push(cx, ask.clone());
    page.see(cx, |window, _| {
        let said = window.find("confirm-dialog").label().unwrap().to_string();
        assert!(said.contains("2 turns"), "{said}");
        assert!(said.contains("Ordinary terminals end for good"), "{said}");
        assert!(said.contains("CLIs reopen"), "{said}");
    });
    page.click(cx, "confirm-cancel");
    assert_eq!(page.asked(), []);

    page.push(cx, ask);
    page.click(cx, "confirm-accept");
    assert_eq!(page.asked(), [control(ServerAction::Restart, true)]);
}

#[gpui_kit::test]
fn a_stopped_server_can_be_started_from_settings_and_the_sidebar(cx: &mut TestAppContext) {
    let page = Page::open(cx, not_running());
    page.see(cx, |window, _| {
        assert!(window.try_find_by_label("Status: Stopped").is_some());
        assert!(window.try_find("server-restart").is_none());
        assert!(window.try_find("server-stop").is_none());
        let said = window.find("server-problem").label().unwrap().to_string();
        assert!(said.contains("stopped"), "{said}");
    });
    page.click(cx, "server-start");
    page.click(cx, "settings-close");
    page.click(cx, "server-problem-start");
    assert_eq!(
        page.asked(),
        [
            control(ServerAction::Start, false),
            control(ServerAction::Start, false)
        ]
    );

    let mut starting = not_running();
    starting.server.action = Some(ServerAction::Start);
    page.push(cx, Update::NetworkAccessChanged(Box::new(starting)));
    page.see(cx, |window, _| {
        assert!(window.try_find("server-problem").is_none());
    });
}

#[gpui_kit::test]
fn a_crash_is_reported_with_its_reason_a_restart_and_the_log(cx: &mut TestAppContext) {
    let reason = "The server crashed: it was ended by signal 9 (SIGKILL).";
    let mut crashed = not_running();
    crashed.server.crashed = true;
    crashed.notice = Some(reason.into());
    let page = Page::open(cx, crashed);
    page.see(cx, |window, _| {
        assert!(window.try_find_by_label("Status: Crashed").is_some());
        let said = window
            .find("settings-server-problem")
            .label()
            .unwrap()
            .to_string();
        assert_eq!(said, reason);
    });
    // Seen without opening Settings.
    page.click(cx, "settings-close");
    page.see(cx, |window, _| {
        assert_eq!(
            window.find("server-problem").role(),
            Some(gpui::Role::Alert)
        );
        assert!(window.try_find_by_label("Restart server").is_some());
    });
    page.click(cx, "server-problem-log");
    page.click(cx, "server-problem-start");
    assert_eq!(page.asked(), [control(ServerAction::Start, false)]);
    assert!(cx.opened_url().unwrap().ends_with("server.log"));
}

#[gpui_kit::test]
fn the_users_own_server_cannot_be_restarted_or_stopped_here(cx: &mut TestAppContext) {
    let mut own = running();
    own.started_by_app = false;
    own.server.log = None;
    let page = Page::open(cx, own);
    page.see(cx, |window, _| {
        assert!(window.try_find_by_label("Status: Running").is_some());
        let why = window
            .find("server-out-of-reach")
            .label()
            .unwrap()
            .to_string();
        assert!(why.contains("You started this server yourself"), "{why}");
        assert!(window.try_find("server-log").is_none());
    });
    page.click(cx, "server-restart");
    page.click(cx, "server-stop");
    assert_eq!(page.asked(), []);
}
