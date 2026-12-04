//! The card an agent's `t3_environment_link` shows (`link_request`, T3's `LinkRequestCard`): the
//! user picks a machine and the access, then pastes a pairing code or chooses an existing link,
//! or declines. The pairing code goes with the answer to the server (`peerLinks.answerRequest`)
//! and nowhere else; the thread only learns how the card ended.

use super::links::{LinkAccess, LinkStatus, LinkedEnvironment};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkCardStatus {
    Pending,
    Linked,
    Declined,
    Cancelled,
    Failed,
}

/// A `link_request` turn item, as the app shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkCard {
    /// The turn item the answer names.
    pub turn_item_id: String,
    /// The address the agent named.
    pub url: Option<String>,
    pub reason: String,
    /// The machine the agent named. Beside a `url` it is what answered there, unauthenticated,
    /// so it is ignored (as T3's client does).
    pub environment_id: Option<String>,
    /// A phrase from the user's words ("vps") that preselects a machine.
    pub hint: Option<String>,
    /// The access the agent suggested; the user's choice is final.
    pub requested_access: Option<LinkAccess>,
    pub status: LinkCardStatus,
    pub linked_label: Option<String>,
    pub linked_access: Option<LinkAccess>,
    pub failure: Option<String>,
}

/// The user's answer to a [`LinkCard`] (`PeerLinkRequestAnswerInput.answer`).
#[derive(Clone, PartialEq, Eq)]
pub enum LinkAnswer {
    /// Link with a pairing code from the other machine.
    Link {
        urls: Vec<String>,
        pairing_code: String,
        access: LinkAccess,
        environment_id: Option<String>,
        label: Option<String>,
    },
    /// A machine this environment is already linked to, as it is.
    UseExisting {
        environment_id: String,
    },
    Decline,
}

impl std::fmt::Debug for LinkAnswer {
    /// Never prints the pairing code.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Link { urls, access, .. } => write!(f, "Link({urls:?}, {})", access.wire()),
            Self::UseExisting { environment_id } => write!(f, "UseExisting({environment_id})"),
            Self::Decline => write!(f, "Decline"),
        }
    }
}

impl LinkCard {
    /// The machine the agent named, by id only when it gave no address.
    fn named_environment(&self) -> Option<&str> {
        match self.url {
            Some(_) => None,
            None => self.environment_id.as_deref(),
        }
    }

    /// The card's heading (`Link {target} to this environment`).
    pub fn title(&self, links: &[LinkedEnvironment]) -> String {
        let named = self.named_environment().map(|id| {
            links
                .iter()
                .find(|l| l.environment_id == id)
                .map_or_else(|| id.to_owned(), |l| l.label.clone())
        });
        match self.url.clone().or(named) {
            Some(target) => format!("Link {target} to this environment"),
            None => "Link a machine to this environment".to_owned(),
        }
    }

    /// The existing link the card starts on: the machine the agent named, else one whose label
    /// matches the hint. Expired links need a new code, so they never count.
    pub fn preselected<'a>(&self, links: &'a [LinkedEnvironment]) -> Option<&'a LinkedEnvironment> {
        let usable = links.iter().filter(|l| l.status != LinkStatus::Expired);
        if let Some(id) = self.named_environment() {
            return usable.clone().find(|l| l.environment_id == id);
        }
        let hint = self.hint.as_deref()?.trim().to_lowercase();
        if hint.is_empty() || self.url.is_some() {
            return None;
        }
        usable
            .clone()
            .find(|l| l.label.to_lowercase().contains(&hint))
    }

    /// The access the card starts on: the agent's suggestion, else T3's default.
    pub fn initial_access(&self) -> LinkAccess {
        self.requested_access.unwrap_or_default()
    }

    /// One line for the transcript once answered.
    pub fn outcome_line(&self) -> String {
        let target = self
            .linked_label
            .clone()
            .or_else(|| self.url.clone())
            .unwrap_or_else(|| "a machine".into());
        match self.status {
            LinkCardStatus::Pending => format!("Link requested: {target}"),
            LinkCardStatus::Linked => format!(
                "Linked {target}{}",
                self.linked_access
                    .map(|a| format!(" · {}", a.label()))
                    .unwrap_or_default()
            ),
            LinkCardStatus::Declined => format!("Declined to link {target}"),
            LinkCardStatus::Cancelled => format!("Link request closed: {target}"),
            LinkCardStatus::Failed => format!(
                "Could not link {target}{}",
                self.failure
                    .as_deref()
                    .map(|f| format!(": {f}"))
                    .unwrap_or_default()
            ),
        }
    }
}

/// What the user filled in on a card, turned into an answer: an existing link when one is
/// chosen, else a link to the typed address with the pasted code. `None` while incomplete.
pub fn answer_from_form(
    chosen_link: Option<&str>,
    address: &str,
    pairing_code: &str,
    access: LinkAccess,
) -> Option<LinkAnswer> {
    if let Some(id) = chosen_link {
        return Some(LinkAnswer::UseExisting {
            environment_id: id.to_owned(),
        });
    }
    let address = address.trim();
    let code = pairing_code.trim();
    if address.is_empty() || code.is_empty() {
        return None;
    }
    let url = if address.contains("://") {
        address.trim_end_matches('/').to_owned()
    } else {
        format!("http://{}", address.trim_end_matches('/'))
    };
    Some(LinkAnswer::Link {
        urls: vec![url],
        pairing_code: code.to_owned(),
        access,
        environment_id: None,
        label: None,
    })
}
