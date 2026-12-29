//! This computer's server as the Server section of Settings has it: what it is doing, whether the
//! app may restart or stop it, and what is asked before it does.

use chrono::{DateTime, Utc};
use kiln_server::control::Work;

use super::manage::{Confirmation, ConfirmedAction, plural};
use super::network::{Hosting, NetworkAccess, ServerAction};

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

impl NetworkAccess {
    /// One or two words for what the server is doing.
    pub fn server_state(&self) -> &'static str {
        match (self.server.action, self.hosting) {
            (Some(action), _) => action.under_way(),
            (None, Hosting::Embedded | Hosting::Attached) => "Running",
            (None, Hosting::Stopped) if self.server.crashed => "Crashed",
            (None, Hosting::Stopped) if self.notice.is_some() => "Could not start",
            (None, Hosting::Stopped) => "Stopped",
        }
    }

    /// Why the app can't restart or stop the server that runs.
    pub fn server_out_of_reach(&self) -> Option<&'static str> {
        match self.hosting {
            Hosting::Embedded => {
                Some("The server runs inside the app: quit Kiln to stop it, and open it again.")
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

    /// The server doesn't run, and the app can start it.
    pub fn can_start_server(&self) -> bool {
        self.hosting == Hosting::Stopped && self.server.can_start && self.server.action.is_none()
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

    #[test]
    fn the_question_names_the_work_and_what_becomes_of_the_terminals() {
        let work = Work {
            turns: 2,
            waiting: 1,
            agents: 1,
            commands: vec!["cargo".into(), "npm".into()],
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
