//! Settings → Connections → Machines: one row per other machine this app knows of, keyed by
//! environment id, merging the environments this app connects to, the links this computer's
//! server holds, the links each saved environment holds back to this one, and the machines
//! discovery found.
//!
//! Three independent things can be true of a machine, and each row says them plainly:
//!
//! - **In this app** ([`MachinePart::InApp`]): this app connects to its server as a client, so
//!   its projects and threads appear here (a saved environment).
//! - **Agents here can use it** ([`MachinePart::UsesIt`]): this computer's server holds a link
//!   to it, so agents here can work there.
//! - **Its agents can use this machine** ([`MachinePart::UsedByIt`]): it holds a link to this
//!   computer's server. Known only when this app can read its links (it is in this app).
//!
//! Turning a link on is direct when this app holds sessions on both machines with
//! `access:write`, exactly as T3's `linkBackOffer` / `linkWithMintedCode`
//! (`packages/client-runtime/src/linkBatch.ts`): a one-use code is minted on the machine being
//! linked to, with the app's session there, and `peerLinks.link` is called on the other. Only T3
//! wire is used, so it works with T3 machines too. Otherwise the row says why and offers an
//! access request (a found Kiln that takes them) or a pairing code.

use super::discovery::{AccessParts, AvailableMachine};
use super::links::{LinkAccess, LinkStatus, LinkedEnvironment};
use super::manage::{Confirmation, ConfirmedAction};
use super::{AppState, Command, ConnectionState, EnvironmentId, EnvironmentKind};

/// One of the three things a machine row can turn on or off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MachinePart {
    InApp,
    UsesIt,
    UsedByIt,
}

impl MachinePart {
    pub const ALL: [MachinePart; 3] = [
        MachinePart::InApp,
        MachinePart::UsesIt,
        MachinePart::UsedByIt,
    ];

    /// The toggle's label.
    pub fn label(self) -> &'static str {
        match self {
            MachinePart::InApp => "In this app",
            MachinePart::UsesIt => "Agents here can use it",
            MachinePart::UsedByIt => "Its agents can use this machine",
        }
    }

    /// The one line under the label.
    pub fn explanation(self) -> &'static str {
        match self {
            MachinePart::InApp => "Its projects and threads appear in this app's sidebar.",
            MachinePart::UsesIt => {
                "Agents on this computer can read and run threads there, at the access chosen."
            }
            MachinePart::UsedByIt => {
                "Its agents can read and run threads on this computer, at the access chosen."
            }
        }
    }

    /// The word used in ids (`machine-<part>-<id>`).
    pub fn key(self) -> &'static str {
        match self {
            MachinePart::InApp => "in-app",
            MachinePart::UsesIt => "uses-it",
            MachinePart::UsedByIt => "used-by-it",
        }
    }
}

/// Which way a link between this computer and a machine goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkDirection {
    /// This computer's server links to it: agents here can use it.
    HereToIt,
    /// It links to this computer's server: its agents can use this machine.
    ItToHere,
}

/// What this app knows of a saved environment beyond its connection, read with the app's
/// session there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EnvironmentAccess {
    /// This app's session scopes there (`GET /api/auth/session`); `None` until read.
    pub scopes: Option<Vec<String>>,
    /// Its own links (`peerLinks.list`); `None` until read, or when they cannot be.
    pub links: Option<Vec<LinkedEnvironment>>,
    /// Linked environments is on there (its config); `None` until known.
    pub links_enabled: Option<bool>,
    /// It is a Kiln (its descriptor carries Kiln's capabilities); `None` until known.
    pub kiln: Option<bool>,
}

impl EnvironmentAccess {
    pub fn can_manage_providers(&self) -> Option<bool> {
        self.scopes.as_ref().map(|scopes| {
            scopes
                .iter()
                .any(|s| s == kiln_protocol::auth::AuthScope::ProvidersManage.as_str())
        })
    }

    /// This app's session there may start work and change scheduled tasks
    /// (`orchestration:operate`).
    pub fn can_operate(&self) -> Option<bool> {
        self.scopes.as_ref().map(|scopes| {
            scopes
                .iter()
                .any(|s| s == kiln_protocol::auth::AuthScope::OrchestrationOperate.as_str())
        })
    }

    /// This app's session there may create pairing codes and links (`access:write`).
    pub fn can_manage_links(&self) -> Option<bool> {
        self.scopes
            .as_ref()
            .map(|scopes| scopes.iter().any(|s| s == "access:write"))
    }
}

/// Whether a machine links to this computer.
#[derive(Clone, Debug, PartialEq)]
pub enum Reverse {
    /// This app cannot read its links (it is not in this app, or the session may not).
    Unknown,
    No,
    Yes(LinkedEnvironment),
}

/// One row of the Machines list.
#[derive(Clone, Debug, PartialEq)]
pub struct Machine {
    pub environment_id: String,
    pub label: String,
    /// Kiln or T3 Code, once known.
    pub kiln: Option<bool>,
    /// Saved in this app: how its connection is.
    pub in_app: Option<ConnectionState>,
    /// This computer's link to it.
    pub uses_it: Option<LinkedEnvironment>,
    /// Its link to this computer.
    pub used_by_it: Reverse,
    /// Where discovery found it.
    pub found: Option<AvailableMachine>,
}

impl Machine {
    pub fn is_on(&self, part: MachinePart) -> bool {
        match part {
            MachinePart::InApp => self.in_app.is_some(),
            MachinePart::UsesIt => self.uses_it.is_some(),
            MachinePart::UsedByIt => matches!(self.used_by_it, Reverse::Yes(_)),
        }
    }

    /// The row's second line: Kiln or T3, how it answers, where it was found, and a short id.
    pub fn detail(&self) -> String {
        let mut words: Vec<String> = Vec::new();
        match self.kiln {
            Some(true) => words.push("Kiln".into()),
            Some(false) => words.push("T3 Code".into()),
            None => {}
        }
        let reach = match (&self.in_app, &self.uses_it) {
            (Some(connection), _) => connection.label().to_owned(),
            (None, Some(link)) => link.status.label().to_owned(),
            (None, None) if self.found.is_some() => "Answers on the network".to_owned(),
            (None, None) => "Not reachable".to_owned(),
        };
        words.push(reach);
        if let Some(found) = &self.found {
            words.push(found.found.clone());
        }
        words.push(self.environment_id.chars().take(8).collect());
        words.join(" · ")
    }

    /// The state line under a part that is on: the link's access and status.
    pub fn part_state(&self, part: MachinePart) -> Option<String> {
        let link_state = |link: &LinkedEnvironment| {
            let mut line = format!("{} · {}", link.access.label(), link.status.label());
            if link.status == LinkStatus::Expired {
                line.push_str(": turn it off and on again to renew");
            }
            line
        };
        match part {
            MachinePart::InApp => self.in_app.map(|c| c.label().to_owned()),
            MachinePart::UsesIt => self.uses_it.as_ref().map(link_state),
            MachinePart::UsedByIt => match &self.used_by_it {
                Reverse::Yes(link) => Some(link_state(link)),
                Reverse::No => None,
                Reverse::Unknown => Some("Not known: this app can't read its links".into()),
            },
        }
    }

    fn can_request_access(&self) -> bool {
        self.found
            .as_ref()
            .is_some_and(|f| f.kiln && f.accepts_access_requests)
    }
}

/// What turning a part on does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOn {
    /// Done at once with this app's own sessions.
    Direct,
    /// Not possible from here; `reason` says why, and what else may work.
    Unavailable {
        reason: String,
        /// The machine is a Kiln that takes access requests.
        request_access: bool,
        /// A pairing link or code from that machine works (Add environment…, or the link form).
        pairing_code: bool,
    },
}

impl AppState {
    fn local_environment_id(&self) -> Option<&EnvironmentId> {
        self.environments
            .iter()
            .find(|e| e.kind == EnvironmentKind::Local)
            .map(|e| &e.id)
    }

    /// What this app knows of an environment (scopes, links), once read.
    pub fn environment_access(&self, id: &str) -> Option<&EnvironmentAccess> {
        self.environment_access.get(id)
    }

    /// Every other machine this app knows of: saved environments first (in their order), then
    /// machines only linked, then machines only found.
    pub fn machine_rows(&self) -> Vec<Machine> {
        let local = self.local_environment_id().map(|id| id.as_str().to_owned());
        let mut rows: Vec<Machine> = Vec::new();
        let row = |rows: &mut Vec<Machine>, id: &str, label: &str| -> usize {
            match rows.iter().position(|m| m.environment_id == id) {
                Some(ix) => ix,
                None => {
                    rows.push(Machine {
                        environment_id: id.to_owned(),
                        label: label.to_owned(),
                        kiln: None,
                        in_app: None,
                        uses_it: None,
                        used_by_it: Reverse::Unknown,
                        found: None,
                    });
                    rows.len() - 1
                }
            }
        };
        for env in &self.environments {
            if env.kind == EnvironmentKind::Local || Some(env.id.as_str()) == local.as_deref() {
                continue;
            }
            let ix = row(&mut rows, env.id.as_str(), &env.label);
            let machine = &mut rows[ix];
            machine.in_app = Some(env.connection);
            if let Some(access) = self.environment_access.get(env.id.as_str()) {
                machine.kiln = access.kiln;
                if let (Some(links), Some(local)) = (&access.links, &local) {
                    machine.used_by_it = match links.iter().find(|l| &l.environment_id == local) {
                        Some(link) => Reverse::Yes(link.clone()),
                        None => Reverse::No,
                    };
                }
            }
        }
        for link in &self.linked_environments {
            if Some(&link.environment_id) == local.as_ref() {
                continue;
            }
            let ix = row(&mut rows, &link.environment_id, &link.label);
            rows[ix].uses_it = Some(link.clone());
        }
        for found in &self.available_machines {
            if Some(&found.environment_id) == local.as_ref() {
                continue;
            }
            let ix = row(&mut rows, &found.environment_id, &found.label);
            let machine = &mut rows[ix];
            machine.kiln = machine.kiln.or(Some(found.kiln));
            machine.found = Some(found.clone());
        }
        rows
    }

    pub fn machine(&self, environment_id: &str) -> Option<Machine> {
        self.machine_rows()
            .into_iter()
            .find(|m| m.environment_id == environment_id)
    }

    /// What turning `part` on for `machine` would do.
    pub fn turn_on(&self, machine: &Machine, part: MachinePart) -> TurnOn {
        let request_access = machine.can_request_access();
        let unavailable = |reason: &str, pairing_code: bool| TurnOn::Unavailable {
            reason: reason.to_owned(),
            request_access,
            pairing_code,
        };
        if part == MachinePart::InApp {
            return unavailable(
                if request_access {
                    "Ask it for access, or add it with a pairing link from it."
                } else {
                    "Add it with a pairing link or code from that machine (its Sharing & access)."
                },
                true,
            );
        }
        if self.linked_environments_enabled == Some(false) {
            return unavailable(
                "Linked environments is off on this computer: turn it on in Labs.",
                false,
            );
        }
        let local_ok = self
            .local_environment_id()
            .and_then(|id| self.environment_access.get(id.as_str()))
            .and_then(EnvironmentAccess::can_manage_links)
            // The app's own server: allowed unless it says otherwise.
            .unwrap_or(true);
        if !local_ok {
            return unavailable(
                "This app's session on this computer's server can't manage links.",
                part == MachinePart::UsesIt,
            );
        }
        let Some(connection) = machine.in_app else {
            return unavailable(
                match (part, request_access) {
                    (MachinePart::UsesIt, true) => {
                        "Add it to this app first, ask it for access, or paste a link code from it."
                    }
                    (MachinePart::UsesIt, false) => {
                        "Add it to this app first, or paste a link code from it."
                    }
                    (_, true) => "Add it to this app first, or ask it for access.",
                    _ => "Add it to this app first, so this app can make the link there.",
                },
                part == MachinePart::UsesIt,
            );
        };
        if connection != ConnectionState::Connected {
            return unavailable("It isn't connected right now.", part == MachinePart::UsesIt);
        }
        let there = self.environment_access.get(&machine.environment_id);
        if part == MachinePart::UsedByIt && there.and_then(|a| a.links_enabled) == Some(false) {
            return unavailable("Linked environments is off on that machine.", false);
        }
        match there.and_then(EnvironmentAccess::can_manage_links) {
            Some(true) => TurnOn::Direct,
            Some(false) => unavailable(
                if request_access {
                    "This app's session there can't create pairing codes or links. Ask it for access instead."
                } else {
                    "This app's session there can't create pairing codes or links. Pair it again with full permissions."
                },
                part == MachinePart::UsesIt,
            ),
            None => unavailable("Checking this app's access there…", false),
        }
    }

    /// The command that turns `part` on directly, when [`Self::turn_on`] says it can be.
    pub fn link_machine(
        &self,
        environment_id: &str,
        part: MachinePart,
        access: LinkAccess,
    ) -> Option<Command> {
        let machine = self.machine(environment_id)?;
        let direction = match part {
            MachinePart::InApp => return None,
            MachinePart::UsesIt => LinkDirection::HereToIt,
            MachinePart::UsedByIt => LinkDirection::ItToHere,
        };
        (self.turn_on(&machine, part) == TurnOn::Direct).then(|| Command::LinkMachine {
            environment_id: environment_id.to_owned(),
            direction,
            access,
        })
    }

    /// What to ask before turning `part` off, or why it can't be from here.
    pub fn turn_off_prompt(
        &self,
        environment_id: &str,
        part: MachinePart,
    ) -> Result<Confirmation, String> {
        let machine = self
            .machine(environment_id)
            .ok_or_else(|| "That machine is gone.".to_owned())?;
        let label = machine.label.clone();
        match part {
            MachinePart::InApp => self
                .environment_removal_prompt(&EnvironmentId::new(environment_id))
                .ok_or_else(|| "It isn't in this app.".to_owned()),
            MachinePart::UsesIt => Ok(Confirmation {
                title: format!("Stop agents here using \"{label}\"?"),
                detail: vec![format!(
                    "This computer forgets its link to {label} and ends the link's session there. Threads stay where they are."
                )],
                confirm_label: "Forget link".into(),
                action: ConfirmedAction::ForgetLink {
                    environment_id: environment_id.to_owned(),
                    direction: LinkDirection::HereToIt,
                },
                destructive: true,
            }),
            MachinePart::UsedByIt => {
                let can = self
                    .environment_access
                    .get(environment_id)
                    .and_then(EnvironmentAccess::can_manage_links)
                    == Some(true)
                    && machine.in_app == Some(ConnectionState::Connected);
                if !can {
                    return Err(format!(
                        "This app can't change {label}'s links: forget the link on {label} (its Settings → Connections)."
                    ));
                }
                Ok(Confirmation {
                    title: format!("Stop \"{label}\"'s agents using this computer?"),
                    detail: vec![format!(
                        "{label} forgets its link to this computer, and the link's session here ends."
                    )],
                    confirm_label: "Forget link".into(),
                    action: ConfirmedAction::ForgetLink {
                        environment_id: environment_id.to_owned(),
                        direction: LinkDirection::ItToHere,
                    },
                    destructive: true,
                })
            }
        }
    }

    /// Forgets a link once confirmed: gone from the row at once; the server's lists follow.
    pub(super) fn forget_link(
        &mut self,
        environment_id: &str,
        direction: LinkDirection,
    ) -> Option<Command> {
        match direction {
            LinkDirection::HereToIt => Some(self.unlink_environment(environment_id)),
            LinkDirection::ItToHere => {
                let local = self.local_environment_id()?.as_str().to_owned();
                if let Some(links) = self
                    .environment_access
                    .get_mut(environment_id)
                    .and_then(|a| a.links.as_mut())
                {
                    links.retain(|l| l.environment_id != local);
                }
                Some(Command::UnlinkMachine {
                    environment_id: environment_id.to_owned(),
                })
            }
        }
    }

    /// Asks a found Kiln machine for `parts`. The link back travels over the link this way, so
    /// it needs that link (asked for now, or already there); without one it is dropped.
    pub fn request_machine_access(
        &self,
        environment_id: &str,
        mut parts: AccessParts,
    ) -> Option<Command> {
        let machine = self.machine(environment_id)?;
        let found = machine
            .found
            .clone()
            .filter(|f| f.kiln && f.accepts_access_requests)?;
        if parts.link.is_none() && machine.uses_it.is_none() {
            parts.link_back = None;
        }
        (!parts.is_empty()).then(|| Command::RequestAccess {
            url: found.url,
            environment_id: found.environment_id,
            parts,
        })
    }
}
