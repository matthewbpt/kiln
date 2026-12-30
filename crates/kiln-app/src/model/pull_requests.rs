//! A thread's pull requests as the sidebar row badge and the thread header chip show them
//! (T3's `ThreadStatusIndicators.tsx`, `PullRequestThreadLinks.tsx`): which one is current, the
//! badge's state and text, and tooltips. The wire links are read by [`crate::client`], which
//! calls the same `kiln-protocol` helpers the server uses to pick the current link and the badge.

use kiln_protocol::orchestration::PullRequestKey;

/// What a pull request looks like (`PULL_REQUEST_STATE_PRESENTATION`): drafts are open pull
/// requests marked as drafts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullRequestState {
    Open,
    Draft,
    Closed,
    Merged,
}

impl PullRequestState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Draft => "Draft",
            Self::Closed => "Closed",
            Self::Merged => "Merged",
        }
    }
}

/// One linked pull request.
#[derive(Clone, Debug, PartialEq)]
pub struct PullRequestRef {
    pub number: u64,
    pub host: String,
    /// `owner/repo`.
    pub repository: String,
    pub url: String,
    pub title: Option<String>,
    /// `None` until the server has read it from the host; it shows as open meanwhile.
    pub state: Option<PullRequestState>,
    pub watching: bool,
    /// What the server last read of it, whole.
    pub snapshot: Option<Box<kiln_protocol::orchestration::PullRequestSnapshot>>,
}

/// The pull request a thread's branch has, which nobody linked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchPullRequest {
    pub key: PullRequestKey,
    pub url: String,
}

impl PullRequestRef {
    pub fn key(&self) -> PullRequestKey {
        PullRequestKey {
            host: self.host.clone(),
            repository: self.repository.clone(),
            number: self.number,
        }
    }

    pub fn display_state(&self) -> PullRequestState {
        self.state.unwrap_or(PullRequestState::Open)
    }

    /// `PR #7 - Open`, as T3 words a badge tooltip.
    pub fn tooltip(&self) -> String {
        format!("PR #{} - {}", self.number, self.display_state().label())
    }
}

/// Several links that stack on each other, or one link and the others the thread has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeKind {
    Stack { layers: usize },
    PullRequest { others: usize },
}

/// The one badge a thread shows for all its pull requests (`resolveThreadPullRequestBadge`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PullRequestBadge {
    pub state: PullRequestState,
    pub kind: BadgeKind,
}

/// A thread's pull requests.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadPullRequests {
    /// The visible links, one stack after another (the newest first).
    pub links: Vec<PullRequestRef>,
    /// Index into `links` of the one the header chip names.
    pub current: Option<usize>,
    pub badge: Option<PullRequestBadge>,
    pub branch: Option<BranchPullRequest>,
}

impl ThreadPullRequests {
    pub fn is_empty(&self) -> bool {
        self.links.is_empty() && self.branch.is_none()
    }

    pub fn current_link(&self) -> Option<&PullRequestRef> {
        self.current.and_then(|index| self.links.get(index))
    }

    /// The state the sidebar badge is coloured by: the thread's, else a branch-only pull
    /// request's, which is not read and so shows as plain.
    pub fn badge_state(&self) -> Option<PullRequestState> {
        self.badge.map(|b| b.state)
    }

    /// The badge's text: the pull request's number, `+N` when the thread has more than one, or
    /// the layer count of a stack.
    pub fn badge_text(&self) -> Option<String> {
        match (self.badge, self.current_link(), &self.branch) {
            (
                Some(PullRequestBadge {
                    kind: BadgeKind::Stack { layers },
                    ..
                }),
                _,
                _,
            ) => Some(layers.to_string()),
            (
                Some(PullRequestBadge {
                    kind: BadgeKind::PullRequest { others },
                    ..
                }),
                Some(current),
                _,
            ) => Some(if others > 0 {
                format!("+{}", others + 1)
            } else {
                current.number.to_string()
            }),
            (None, _, Some(branch)) => Some(branch.key.number.to_string()),
            _ => None,
        }
    }

    /// The badge's tooltip (`stackBadgeLabel`, `moreLinkedBadgeLabel`, `prStatusLabels`).
    pub fn badge_tooltip(&self) -> Option<String> {
        let badge = self.badge;
        let current = self.current_link();
        match (badge, current, &self.branch) {
            (
                Some(PullRequestBadge {
                    state,
                    kind: BadgeKind::Stack { layers },
                }),
                _,
                _,
            ) => Some(format!(
                "Stack of {layers} pull request{}, {}",
                if layers == 1 { "" } else { "s" },
                state.label().to_lowercase()
            )),
            (
                Some(PullRequestBadge {
                    state,
                    kind: BadgeKind::PullRequest { others },
                }),
                Some(current),
                _,
            ) if others > 0 => Some(format!(
                "{}, and {others} more linked; overall {}",
                current.tooltip(),
                state.label().to_lowercase()
            )),
            (Some(_), Some(current), _) => Some(current.tooltip()),
            (None, _, Some(branch)) => Some(format!("PR #{}", branch.key.number)),
            _ => None,
        }
    }

    /// Where clicking the badge goes: the pull request itself when there is one to name, else
    /// nowhere (a stack or several links open a list, which the sidebar leaves to the thread).
    pub fn badge_url(&self) -> Option<&str> {
        match (self.badge, self.current_link(), &self.branch) {
            (
                Some(PullRequestBadge {
                    kind: BadgeKind::PullRequest { others: 0 },
                    ..
                }),
                Some(c),
                _,
            ) => Some(&c.url),
            (None, _, Some(branch)) => Some(&branch.url),
            _ => None,
        }
    }

    /// How many of the links are watched (the agent wakes when they change).
    pub fn watching(&self) -> usize {
        self.links.iter().filter(|link| link.watching).count()
    }

    /// The watching indicator's tooltip (T3's pull request panel words it so), when any link is
    /// watched.
    pub fn watching_tooltip(&self) -> Option<String> {
        let numbers: Vec<String> = self
            .links
            .iter()
            .filter(|link| link.watching)
            .map(|link| format!("#{}", link.number))
            .collect();
        (!numbers.is_empty()).then(|| {
            format!(
                "Watching {}: the agent wakes when checks finish, someone comments, or the branch conflicts",
                numbers.join(", ")
            )
        })
    }

    /// The header chip's accessible name: what it says, whether a watch is on, and what a click
    /// does.
    pub fn chip_accessible_name(&self) -> Option<String> {
        let (_, label, url) = self.chip()?;
        let mut name = label;
        match self.watching() {
            0 => {}
            1 if self.links.len() == 1 => name.push_str(", watching"),
            n => name.push_str(&format!(", watching {n}")),
        }
        if url.is_some() {
            name.push_str(", open in browser");
        }
        Some(name)
    }

    /// What the header chip says: `PR #7 · Open`, with how many more the thread has.
    pub fn chip(&self) -> Option<(PullRequestState, String, Option<&str>)> {
        if let Some(current) = self.current_link() {
            let more = self.links.len().saturating_sub(1);
            let mut label = format!(
                "PR #{} · {}",
                current.number,
                current.display_state().label()
            );
            if more > 0 {
                label.push_str(&format!(" +{more}"));
            }
            return Some((current.display_state(), label, Some(&current.url)));
        }
        self.branch.as_ref().map(|branch| {
            (
                PullRequestState::Open,
                format!("PR #{}", branch.key.number),
                Some(branch.url.as_str()),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(number: u64, state: Option<PullRequestState>) -> PullRequestRef {
        PullRequestRef {
            number,
            host: "github.com".into(),
            repository: "acme/app".into(),
            url: format!("https://github.com/acme/app/pull/{number}"),
            title: None,
            state,
            watching: false,
            snapshot: None,
        }
    }

    fn single(state: PullRequestState) -> ThreadPullRequests {
        ThreadPullRequests {
            links: vec![link(7, Some(state))],
            current: Some(0),
            badge: Some(PullRequestBadge {
                state,
                kind: BadgeKind::PullRequest { others: 0 },
            }),
            branch: None,
        }
    }

    #[test]
    fn one_pull_request_shows_its_number_state_and_link() {
        let prs = single(PullRequestState::Merged);
        assert_eq!(prs.badge_text().as_deref(), Some("7"));
        assert_eq!(prs.badge_tooltip().as_deref(), Some("PR #7 - Merged"));
        assert_eq!(prs.badge_url(), Some("https://github.com/acme/app/pull/7"));
        let (state, label, url) = prs.chip().unwrap();
        assert_eq!(
            (state, label.as_str()),
            (PullRequestState::Merged, "PR #7 · Merged")
        );
        assert_eq!(url, Some("https://github.com/acme/app/pull/7"));
    }

    #[test]
    fn several_pull_requests_show_a_count_and_say_where_the_state_is_overall() {
        let mut prs = single(PullRequestState::Open);
        prs.links.push(link(8, Some(PullRequestState::Merged)));
        prs.badge = Some(PullRequestBadge {
            state: PullRequestState::Open,
            kind: BadgeKind::PullRequest { others: 1 },
        });
        assert_eq!(prs.badge_text().as_deref(), Some("+2"));
        assert_eq!(
            prs.badge_tooltip().as_deref(),
            Some("PR #7 - Open, and 1 more linked; overall open")
        );
        assert_eq!(prs.badge_url(), None, "a list, not one pull request");
        assert_eq!(prs.chip().unwrap().1, "PR #7 · Open +1");
    }

    #[test]
    fn a_stack_shows_its_layers() {
        let mut prs = single(PullRequestState::Draft);
        prs.badge = Some(PullRequestBadge {
            state: PullRequestState::Draft,
            kind: BadgeKind::Stack { layers: 3 },
        });
        assert_eq!(prs.badge_text().as_deref(), Some("3"));
        assert_eq!(
            prs.badge_tooltip().as_deref(),
            Some("Stack of 3 pull requests, draft")
        );
    }

    #[test]
    fn a_watched_pull_request_says_so_in_the_chip_and_its_tooltip() {
        let mut prs = single(PullRequestState::Open);
        assert_eq!(prs.watching(), 0);
        assert_eq!(prs.watching_tooltip(), None);
        assert_eq!(
            prs.chip_accessible_name().as_deref(),
            Some("PR #7 · Open, open in browser")
        );
        prs.links[0].watching = true;
        assert_eq!(
            prs.watching_tooltip().as_deref(),
            Some(
                "Watching #7: the agent wakes when checks finish, someone comments, or the branch conflicts"
            )
        );
        assert_eq!(
            prs.chip_accessible_name().as_deref(),
            Some("PR #7 · Open, watching, open in browser")
        );
        prs.links.push(PullRequestRef {
            watching: true,
            ..link(8, None)
        });
        assert_eq!(prs.watching(), 2);
        assert_eq!(
            prs.chip_accessible_name().as_deref(),
            Some("PR #7 · Open +1, watching 2, open in browser")
        );
        assert!(
            prs.watching_tooltip()
                .unwrap()
                .starts_with("Watching #7, #8:")
        );
    }

    #[test]
    fn an_unread_link_shows_as_open_and_a_branch_only_pull_request_as_a_plain_number() {
        let mut prs = single(PullRequestState::Open);
        prs.links[0].state = None;
        assert_eq!(prs.links[0].tooltip(), "PR #7 - Open");
        let branch = ThreadPullRequests {
            branch: Some(BranchPullRequest {
                key: PullRequestKey {
                    host: "github.com".into(),
                    repository: "acme/app".into(),
                    number: 5,
                },
                url: "https://github.com/acme/app/pull/5".into(),
            }),
            ..ThreadPullRequests::default()
        };
        assert_eq!(branch.badge_text().as_deref(), Some("5"));
        assert_eq!(branch.badge_tooltip().as_deref(), Some("PR #5"));
        assert_eq!(
            branch.badge_url(),
            Some("https://github.com/acme/app/pull/5")
        );
        assert!(ThreadPullRequests::default().is_empty());
        assert_eq!(ThreadPullRequests::default().badge_text(), None);
    }
}
