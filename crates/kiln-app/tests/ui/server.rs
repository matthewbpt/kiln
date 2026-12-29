//! The Server section of Settings, and what the sidebar says when no server runs.

use kiln_app::model::network::{
    Age, CutsOff, Hosting, LocalServer, NetworkAccess, OtherBuild, ServerAction, ServerProcess,
};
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
                build: Some(kiln_build::Build::this().clone()),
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

/// From before servers said their build: it may be the one inside an app that is still open.
#[gpui_kit::test]
fn an_older_apps_server_is_explained_and_out_of_reach(cx: &mut TestAppContext) {
    let mut older = running();
    older.started_by_app = false;
    older.server.log = None;
    older.server.process.as_mut().unwrap().build = None;
    older.server.other_build = Some(OtherBuild {
        age: Age::Older,
        cuts_off: CutsOff::Unknown,
    });
    let page = Page::open(cx, older);
    page.see(cx, |window, _| {
        let explained = window.find("server-out-of-reach");
        let why = explained.label().unwrap();
        assert!(why.contains("didn't start this server"), "{why}");
        let notice = window.find("settings-server-build-notice");
        let notice = notice.label().unwrap();
        assert!(notice.contains("quit that app"), "{notice}");
        assert!(window.try_find_by_label("Restart the server now").is_none());
    });
    page.click(cx, "server-restart");
    page.click(cx, "server-stop");
    assert_eq!(page.asked(), []);
}

fn from_another_build(age: Age) -> NetworkAccess {
    let mut network = running();
    network.server.process.as_mut().unwrap().build = Some(kiln_build::Build {
        version: "0.1.0".into(),
        commit: Some("66374e2c08a1f0de57bb1b2f6d6f1b1f5a3c9e10".into()),
        built_at: "2026-12-28T22:10:31Z".parse().unwrap(),
    });
    network.server.other_build = Some(OtherBuild {
        age,
        cuts_off: CutsOff::Work(Work {
            turns: 2,
            commands: vec!["npm".into()],
            ..Work::default()
        }),
    });
    network
}

#[gpui_kit::test]
fn an_older_server_is_announced_with_its_work_and_restarted_from_there(cx: &mut TestAppContext) {
    let page = Page::open(cx, from_another_build(Age::Older));
    page.see(cx, |window, _| {
        let build = "Build: 66374e2c0, built 2026-12-28 22:10 UTC";
        assert!(window.try_find_by_label(build).is_some());
        let own = format!("This app: {}", kiln_build::Build::this());
        assert!(window.try_find_by_label(&own).is_some(), "{own}");
        assert!(window.try_find("settings-server-build-notice").is_some());
        let button = window.find("settings-server-build-restart");
        assert_eq!(button.role(), Some(gpui::Role::Button));
    });
    page.click(cx, "settings-server-build-restart");

    // Seen without opening Settings.
    page.click(cx, "settings-close");
    page.see(cx, |window, _| {
        let notice = window.find("server-build-notice");
        assert_eq!(notice.role(), Some(gpui::Role::Status));
        let said = notice.label().unwrap().to_string();
        assert!(said.contains("older build"), "{said}");
        assert!(said.contains("2 turns and `npm` in a terminal"), "{said}");
        let button = window.find("server-build-restart");
        assert_eq!(button.label(), Some("Restart the server now"));
    });
    page.click(cx, "server-build-restart");
    assert_eq!(
        page.asked(),
        [
            control(ServerAction::Restart, false),
            control(ServerAction::Restart, false)
        ]
    );
}

#[gpui_kit::test]
fn a_server_whose_database_is_too_new_offers_no_restart(cx: &mut TestAppContext) {
    let mut network = from_another_build(Age::Newer);
    network.server.cant_restart = Some("The database is too new.".into());
    let page = Page::open(cx, network);
    page.click(cx, "server-restart");
    assert_eq!(page.asked(), []);
    page.see(cx, |window, _| {
        assert!(window.try_find("settings-server-build-restart").is_none());
    });
    page.click(cx, "settings-close");
    page.see(cx, |window, _| {
        let said = window.find("server-build-notice");
        let said = said.label().unwrap().to_string();
        assert!(said.contains("This app is older"), "{said}");
        assert!(said.contains("The database is too new."), "{said}");
        assert!(window.try_find("server-build-restart").is_none());
    });
}

#[gpui_kit::test]
fn a_server_from_before_builds_were_told_apart_says_so(cx: &mut TestAppContext) {
    let mut network = running();
    network.server.process.as_mut().unwrap().build = None;
    let page = Page::open(cx, network);
    page.see(cx, |window, _| {
        assert!(window.try_find_by_label("Build: Unknown").is_some());
        assert!(window.try_find("server-build-notice").is_none());
    });
}

fn said(window: &gpui_kit::Window, id: &'static str) -> String {
    window.find(id).label().unwrap().to_string()
}

#[gpui_kit::test]
fn a_busy_servers_restart_can_wait_until_it_is_idle_and_be_cancelled(cx: &mut TestAppContext) {
    let page = Page::open(cx, from_another_build(Age::Older));
    page.click(cx, "settings-server-build-when-idle");
    page.click(cx, "settings-close");
    page.see(cx, |window, _| {
        let button = window.find("server-build-when-idle");
        assert_eq!(button.role(), Some(gpui::Role::Button));
        let name = "Restart the server when nothing is running";
        assert_eq!(button.label(), Some(name));
    });
    page.click(cx, "server-build-when-idle");

    let mut waiting = from_another_build(Age::Older);
    waiting.server.waits_for_idle = true;
    page.push(cx, Update::NetworkAccessChanged(Box::new(waiting)));
    page.see(cx, |window, _| {
        let said = said(window, "server-build-notice");
        let waits = "It still waits for 2 turns and `npm` in a terminal.";
        assert!(said.ends_with(waits), "{said}");
        let button = window.find("server-build-when-idle");
        let name = "Don't restart the server when nothing is running";
        assert_eq!(button.label(), Some(name));
    });
    page.click(cx, "server-build-when-idle");
    let asked = [true, true, false].map(Command::RestartServerWhenIdle);
    assert_eq!(page.asked(), asked);
}

#[gpui_kit::test]
fn an_idle_server_is_not_offered_a_wait_and_a_failed_replacement_is_explained(
    cx: &mut TestAppContext,
) {
    let mut idle = from_another_build(Age::Older);
    idle.server.other_build.as_mut().unwrap().cuts_off = CutsOff::Work(Work::default());
    idle.server.not_replaced = Some("It is missing.".into());
    let page = Page::open(cx, idle);
    page.click(cx, "settings-close");
    page.see(cx, |window, _| {
        assert!(window.try_find("server-build-when-idle").is_none());
        assert!(window.try_find("server-build-restart").is_some());
        let said = said(window, "server-build-notice");
        assert!(said.contains("It is missing."), "{said}");
    });
}

#[gpui_kit::test]
fn a_replaced_server_is_announced_until_that_is_dismissed(cx: &mut TestAppContext) {
    let mut replaced = running();
    replaced.server.replaced_another = true;
    let page = Page::open(cx, replaced.clone());
    page.click(cx, "settings-close");
    page.see(cx, |window, _| {
        let notice = window.find("server-replaced");
        assert_eq!(notice.role(), Some(gpui::Role::Status));
        let said = said(window, "server-replaced");
        assert!(said.contains("replaced with this app's own"), "{said}");
        let button = window.find("server-replaced-dismiss");
        assert_eq!(button.role(), Some(gpui::Role::Button));
    });
    page.click(cx, "server-replaced-dismiss");
    page.push(cx, Update::NetworkAccessChanged(Box::new(replaced)));
    page.see(cx, |window, _| {
        assert!(window.try_find("server-replaced").is_none());
    });
}
