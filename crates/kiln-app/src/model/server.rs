//! This computer's server as the Server section of Settings has it: what it is doing, whether the
//! app may restart or stop it, and what is asked before it does.

use chrono::{DateTime, Utc};
use kiln_server::control::Work;

use super::manage::{Confirmation, ConfirmedAction, plural};
use super::network::{Age, CutsOff, Hosting, NetworkAccess, ServerAction, TailnetState};

/// What becomes of the terminals, in Settings and before a stop.
pub const TERMINALS: &str = "Ordinary terminals end for good when the server stops. Terminal threads' CLIs reopen in the same conversation \
     when it is back, without text that was typed but not sent.";

impl ServerAction {
    fn under_way(self) -> &'static str {
        match self {
            ServerAction::Start => "Starting…",
            ServerAction::Stop => "Stopping…",
            ServerAction::Restart => "Restarting…",
        }
    }
}

/// How to end a server of [`NetworkAccess::may_be_an_older_app`].
const END_AN_OLDER_ONE: &str = "An older version of Kiln runs this computer's server. If its app is \
     still open, quit that app; that also ends what is running in it. If you started a \
     `kiln-server`, stop it where you started it. Then choose Start server.";

/// The app and the server come from different builds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildNotice {
    pub text: String,
    /// The app can restart the server, with its own build.
    pub restart: bool,
    pub when_idle: Option<WhenIdle>,
}

/// Restarting the server once that cuts nothing off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhenIdle {
    /// Something runs, so it can be chosen.
    Offered,
    /// Chosen; it can be cancelled.
    Waiting,
}

impl NetworkAccess {
    /// One or two words for what the server is doing.
    pub fn server_state(&self) -> &'static str {
        match (self.server.action, self.hosting) {
            (Some(action), _) => action.under_way(),
            (None, Hosting::Attached) => "Running",
            (None, Hosting::Stopped) if self.server.crashed => "Crashed",
            (None, Hosting::Stopped) if self.notice.is_some() => "Could not start",
            (None, Hosting::Stopped) => "Stopped",
        }
    }

    /// The server is from before servers said their build. Then an app ran one in its own process.
    fn may_be_an_older_app(&self) -> bool {
        let process = self.server.process.as_ref();
        !self.started_by_app && process.is_some_and(|process| process.build.is_none())
    }

    /// Why the app can't restart or stop the server that runs.
    pub fn server_out_of_reach(&self) -> Option<&'static str> {
        match self.hosting {
            Hosting::Attached if self.may_be_an_older_app() => {
                Some("This app didn't start this server, so it doesn't restart or stop it.")
            }
            Hosting::Attached if !self.started_by_app => Some(
                "You started this server yourself, so the app doesn't restart or stop it. Do that \
                 where you started it, or stop it with `kiln-server stop`.",
            ),
            _ => None,
        }
    }

    /// What to say outside Settings about a server that doesn't run: the list then lacks this
    /// computer.
    pub fn server_problem(&self) -> Option<&str> {
        match (self.hosting, self.server.action) {
            (Hosting::Stopped, None) => Some(
                self.notice
                    .as_deref()
                    .unwrap_or("This computer's server is stopped."),
            ),
            _ => None,
        }
    }

    /// What to say when the server that runs is not of this app's build.
    pub fn build_notice(&self) -> Option<BuildNotice> {
        let other = self.server.other_build.as_ref()?;
        if self.may_be_an_older_app() {
            return Some(BuildNotice {
                text: END_AN_OLDER_ONE.to_owned(),
                restart: false,
                when_idle: None,
            });
        }
        let mut text = match (other.age, self.started_by_app) {
            (Age::Older, true) => {
                "This computer's server is from an older build of Kiln than this app."
            }
            (Age::Older, false) => {
                "The server you started is from an older build of Kiln than this app."
            }
            (Age::Newer, true) => "This app is older than this computer's server.",
            (Age::Newer, false) => "This app is older than the server you started.",
        }
        .to_owned();
        let mut say = |sentence: &str| {
            text.push(' ');
            text.push_str(sentence);
        };
        if let Some(reason) = &self.server.cant_restart {
            say(reason);
            return Some(BuildNotice {
                text,
                restart: false,
                when_idle: None,
            });
        }
        let restart = self.started_by_app;
        if other.age == Age::Newer {
            say("Update the app, or have the server run the app's older build.");
        }
        say(if restart {
            "Restarting the server replaces it with this app's own."
        } else {
            "To replace it, stop it where you started it, or with `kiln-server stop`. Then start \
             the `kiln-server` that came with this app, or open Kiln again."
        });
        if let Some(reason) = &self.server.not_replaced {
            say(reason);
        }
        let waiting = self.server.waits_for_idle;
        match &other.cuts_off {
            CutsOff::Work(work) if waiting && !work.is_empty() => say(&format!(
                "It restarts by itself once nothing is running. It still waits for {}.",
                describe_work(work)
            )),
            _ if waiting => say("It restarts by itself once nothing is running."),
            CutsOff::NotAskedYet => {}
            CutsOff::Unknown => say("It can't say what is running, which a restart cuts off."),
            CutsOff::Work(work) if work.is_empty() => {
                say("Nothing is running that a restart would cut off.");
            }
            CutsOff::Work(work) => say(&format!("A restart cuts off {}.", describe_work(work))),
        }
        let busy = matches!(&other.cuts_off, CutsOff::Work(work) if !work.is_empty());
        let when_idle = match (waiting, restart && busy) {
            (true, _) => Some(WhenIdle::Waiting),
            (false, true) => Some(WhenIdle::Offered),
            (false, false) => None,
        };
        Some(BuildNotice {
            text,
            restart,
            when_idle,
        })
    }

    /// That the app has replaced the server by itself, and with which process.
    pub fn replacement_notice(&self) -> Option<(u32, &'static str)> {
        let process = self.server.process.as_ref()?;
        self.server.replaced_another.then_some((
            process.pid,
            "This computer's server was from another build of Kiln. Nothing was running, so it \
             was replaced with this app's own.",
        ))
    }

    /// That devices other than this computer can reach the server, also once this app has quit.
    pub fn stays_reachable(&self) -> Option<&'static str> {
        let tailscale = self
            .tailscale
            .as_ref()
            .is_some_and(|tailscale| matches!(tailscale.state, TailnetState::Serving { .. }));
        match (self.remote_access, tailscale) {
            (false, false) => None,
            (true, false) => {
                Some("Network access stays on, so other devices can still reach the server.")
            }
            (false, true) => {
                Some("Tailscale stays on, so other devices can still reach the server.")
            }
            (true, true) => Some(
                "Network access and Tailscale stay on, so other devices can still reach the \
                 server.",
            ),
        }
    }

    /// The server doesn't run, and the app can start it.
    pub fn can_start_server(&self) -> bool {
        self.hosting == Hosting::Stopped && self.server.action.is_none()
    }

    /// The button that starts the server again.
    pub fn start_label(&self) -> &'static str {
        if self.server.crashed {
            "Restart server"
        } else {
            "Start server"
        }
    }
}

/// How long something has run, to the minute.
pub fn uptime(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let minutes = (now - since).num_minutes().max(0);
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => "Less than a minute".to_owned(),
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

/// Names what a stop would cut off, such as "2 turns and `npm` in a terminal". Empty for nothing.
pub fn describe_work(work: &Work) -> String {
    let mut parts = Vec::new();
    if work.turns > 0 {
        parts.push(plural(work.turns, "turn", "turns"));
    }
    if work.waiting > 0 {
        parts.push(plural(
            work.waiting,
            "approval or question that waits for you",
            "approvals or questions that wait for you",
        ));
    }
    if work.agents > 0 {
        parts.push(plural(
            work.agents,
            "Terminal thread's CLI",
            "Terminal threads' CLIs",
        ));
    }
    if !work.commands.is_empty() {
        let names: Vec<String> = work.commands.iter().map(|c| format!("`{c}`")).collect();
        let place = if names.len() == 1 {
            "a terminal"
        } else {
            "terminals"
        };
        parts.push(format!("{} in {place}", names.join(", ")));
    }
    if work.git_actions > 0 {
        parts.push(plural(work.git_actions, "Git action", "Git actions"));
    }
    if work.background_tasks > 0 {
        parts.push(plural(
            work.background_tasks,
            "background command or monitor of an agent",
            "background commands or monitors of agents",
        ));
    }
    if work.scripts > 0 {
        parts.push(plural(
            work.scripts,
            "script of a project",
            "scripts of projects",
        ));
    }
    if work.provider_updates > 0 {
        parts.push(plural(
            work.provider_updates,
            "update of an agent's CLI",
            "updates of agents' CLIs",
        ));
    }
    if work.access_requests > 0 {
        parts.push(plural(
            work.access_requests,
            "request for access to another machine",
            "requests for access to other machines",
        ));
    }
    if work.starting {
        parts.push("a thread that is still starting".to_owned());
    }
    match parts.pop() {
        Some(last) if !parts.is_empty() => format!("{} and {last}", parts.join(", ")),
        Some(only) => only,
        None => String::new(),
    }
}

/// Asked before the server is stopped or restarted. `work`: what that cuts off; `None` when the
/// server did not say.
pub fn confirmation(action: ServerAction, work: Option<&Work>) -> Confirmation {
    let verb = match action {
        ServerAction::Start => "Start",
        ServerAction::Stop => "Stop",
        ServerAction::Restart => "Restart",
    };
    let cut_off = match work {
        Some(work) => format!("This cuts off {}.", describe_work(work)),
        None => "The server didn't say what is running. Whatever is gets cut off.".to_owned(),
    };
    Confirmation {
        title: format!("{verb} the server?"),
        detail: vec![cut_off, TERMINALS.to_owned()],
        confirm_label: format!("{verb} server"),
        action: ConfirmedAction::ControlServer(action),
        destructive: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::network::{LocalServer, OtherBuild, ServerProcess};
    use chrono::Duration;

    #[test]
    fn uptime_reads_naturally() {
        let now = Utc::now();
        for (ago, expected) in [
            (Duration::seconds(-5), "Less than a minute"),
            (Duration::seconds(59), "Less than a minute"),
            (Duration::minutes(12), "12 min"),
            (Duration::minutes(125), "2 h 5 min"),
            (Duration::minutes(3 * 1440 + 4 * 60 + 59), "3 d 4 h"),
        ] {
            assert_eq!(uptime(now - ago, now), expected);
        }
    }

    /// An older server that an app started, with nothing running.
    fn other(age: Age) -> NetworkAccess {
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
                other_build: Some(OtherBuild {
                    age,
                    cuts_off: CutsOff::Work(Work::default()),
                }),
                ..LocalServer::default()
            },
        }
    }

    fn cutting_off(cuts_off: CutsOff) -> String {
        let mut network = other(Age::Older);
        network.server.other_build.as_mut().unwrap().cuts_off = cuts_off;
        network.build_notice().unwrap().text
    }

    #[test]
    fn the_notice_names_each_kind_of_work_a_restart_would_cut_off() {
        for (work, named) in [
            (
                Work {
                    turns: 2,
                    ..Work::default()
                },
                "A restart cuts off 2 turns.",
            ),
            (
                Work {
                    waiting: 1,
                    ..Work::default()
                },
                "A restart cuts off 1 approval or question that waits for you.",
            ),
            (
                Work {
                    agents: 1,
                    ..Work::default()
                },
                "A restart cuts off 1 Terminal thread's CLI.",
            ),
            (
                Work {
                    turns: 2,
                    commands: vec!["npm".into()],
                    ..Work::default()
                },
                "A restart cuts off 2 turns and `npm` in a terminal.",
            ),
            (
                Work {
                    starting: true,
                    ..Work::default()
                },
                "A restart cuts off a thread that is still starting.",
            ),
            (
                Work {
                    turns: 1,
                    git_actions: 1,
                    ..Work::default()
                },
                "A restart cuts off 1 turn and 1 Git action.",
            ),
            (
                Work {
                    background_tasks: 1,
                    scripts: 1,
                    ..Work::default()
                },
                "A restart cuts off 1 background command or monitor of an agent and 1 script of a \
                 project.",
            ),
            (
                Work {
                    background_tasks: 2,
                    scripts: 2,
                    provider_updates: 1,
                    access_requests: 1,
                    ..Work::default()
                },
                "A restart cuts off 2 background commands or monitors of agents, 2 scripts of \
                 projects, 1 update of an agent's CLI and 1 request for access to another machine.",
            ),
        ] {
            let text = cutting_off(CutsOff::Work(work));
            assert!(text.ends_with(named), "{text}");
        }
        let idle = cutting_off(CutsOff::Work(Work::default()));
        assert!(idle.contains("Nothing is running"), "{idle}");
        let unknown = cutting_off(CutsOff::Unknown);
        assert!(unknown.contains("can't say what is running"), "{unknown}");
        let not_yet = cutting_off(CutsOff::NotAskedYet);
        assert!(!not_yet.contains("cuts off") && !not_yet.contains("running"));
    }

    #[test]
    fn the_notice_says_who_is_older_and_who_can_restart() {
        let notice = |network: &NetworkAccess| {
            let notice = network.build_notice().unwrap();
            (notice.text, notice.restart)
        };
        let (text, restart) = notice(&other(Age::Older));
        assert!(text.contains("server is from an older build"), "{text}");
        assert!(restart);
        let (text, restart) = notice(&other(Age::Newer));
        assert!(text.starts_with("This app is older than"), "{text}");
        assert!(text.contains("Update the app") && restart, "{text}");

        let mut blocked = other(Age::Newer);
        blocked.server.cant_restart = Some("The database is too new.".into());
        let (text, restart) = notice(&blocked);
        assert!(text.contains("The database is too new."), "{text}");
        assert!(!text.contains("cut") && !restart, "{text}");

        for age in [Age::Older, Age::Newer] {
            let mut users = other(age);
            users.started_by_app = false;
            let (text, restart) = notice(&users);
            assert!(text.contains("you started"), "{text}");
            assert!(text.contains("`kiln-server stop`"), "{text}");
            assert!(!restart);
        }

        let mut same = other(Age::Older);
        same.server.other_build = None;
        assert!(same.build_notice().is_none());
    }

    /// It may be the one inside an app from before the server was a process of its own, which
    /// `kiln-server stop` doesn't reach.
    #[test]
    fn a_server_from_before_builds_were_told_apart_may_be_an_older_app() {
        let mut network = other(Age::Older);
        network.started_by_app = false;
        network.server.process = Some(ServerProcess {
            pid: 1,
            version: None,
            build: None,
            started_at: None,
        });
        let notice = network.build_notice().unwrap();
        assert!(notice.text.contains("quit that app"), "{}", notice.text);
        for text in [&*notice.text, network.server_out_of_reach().unwrap()] {
            assert!(!text.contains("`kiln-server stop`"), "{text}");
        }
        assert!(!notice.restart);
    }

    #[test]
    fn the_question_names_the_work_and_what_becomes_of_the_terminals() {
        let work = Work {
            turns: 2,
            waiting: 1,
            agents: 1,
            commands: vec!["cargo".into(), "npm".into()],
            ..Work::default()
        };
        let asked = confirmation(ServerAction::Restart, Some(&work));
        assert_eq!(asked.title, "Restart the server?");
        assert_eq!(
            asked.detail[0],
            "This cuts off 2 turns, 1 approval or question that waits for you, 1 Terminal \
             thread's CLI and `cargo`, `npm` in terminals."
        );
        assert!(asked.detail[1].contains("Ordinary terminals end for good"));
        assert!(asked.detail[1].contains("Terminal threads' CLIs reopen"));

        let one = Work {
            turns: 1,
            ..Work::default()
        };
        let asked = confirmation(ServerAction::Stop, Some(&one));
        assert_eq!(asked.title, "Stop the server?");
        assert_eq!(asked.detail[0], "This cuts off 1 turn.");
        let unknown = confirmation(ServerAction::Stop, None);
        assert!(unknown.detail[0].contains("didn't say"));
    }
}
