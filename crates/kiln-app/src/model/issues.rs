//! A thread's linked issues as the sidebar badge, the header chip and the thread menu show them
//! (T3's `SidebarThreadRow.tsx`, `ThreadDetailsIssueRows.tsx`, `IssueLinkPreview.tsx`).
//!
//! A link keeps the key, title and URL it was made with; what the issue looks like now (open,
//! completed, not planned, its author and comments) is read through `issues.detail` and kept
//! here, one read per issue, for as long as the app runs.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::types::ProjectId;

/// How long a read answers before opening the thread reads it again.
pub const STALE_AFTER: Duration = Duration::from_secs(60);

/// One linked issue (`ThreadIssueLink`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueRef {
    /// Identifies the issue across threads and projects (`threadIssueKeyOf`).
    pub id: String,
    pub tracker: String,
    pub host: String,
    pub scope: String,
    pub key: String,
    pub project_id: ProjectId,
    pub url: String,
    /// As the tracker named it when it was linked: `#123`.
    pub display_key: String,
    pub title: String,
}

/// `threadIssueKeyOf`: host and scope without case.
pub fn issue_id(tracker: &str, host: &str, scope: &str, key: &str) -> String {
    format!(
        "{tracker}\u{0}{}\u{0}{}\u{0}{}",
        host.trim().to_lowercase(),
        scope.trim().to_lowercase(),
        key.trim()
    )
}

/// How an issue's state is coloured (`issueStatePresentation`): open borrows the open pull
/// request's green, completed its merged violet, and work that stopped any other way is grey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueTone {
    Open,
    Completed,
    Stopped,
}

/// What reading an issue said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueStatus {
    /// The tracker's name for the state: `Open`, `Completed`, `Not planned`.
    pub state: String,
    pub tone: IssueTone,
    pub title: String,
    pub author: Option<String>,
    pub comment_count: u64,
    /// When it was opened, as the host wrote it.
    pub created_at: String,
    pub scope: String,
}

/// A thread's linked issues, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadIssues {
    pub links: Vec<IssueRef>,
}

impl ThreadIssues {
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// The badge's text: the issue's number, or how many issues the thread links.
    pub fn badge_text(&self) -> Option<String> {
        match self.links.as_slice() {
            [] => None,
            [only] => Some(only.display_key.trim_start_matches('#').to_owned()),
            many => Some(many.len().to_string()),
        }
    }

    /// Where clicking the badge goes: the issue itself when there is just one.
    pub fn badge_url(&self) -> Option<&str> {
        match self.links.as_slice() {
            [only] => Some(&only.url),
            _ => None,
        }
    }
}

/// What the thread's issues look like together (`useSidebarLinkedIssueState`): an open one
/// shows open; else, with every state known, one that stopped without completing; else the first.
/// Unknown while any issue has not been read.
pub fn aggregate<'a>(statuses: &[Option<&'a IssueStatus>]) -> Option<&'a IssueStatus> {
    if let Some(open) = statuses
        .iter()
        .copied()
        .flatten()
        .find(|status| status.tone == IssueTone::Open)
    {
        return Some(open);
    }
    if statuses.iter().any(Option::is_none) {
        return None;
    }
    statuses
        .iter()
        .copied()
        .flatten()
        .find(|status| status.tone == IssueTone::Stopped)
        .or_else(|| statuses.first().copied().flatten())
}

/// `Issue #12: Crash on start, Open`, as the badge is labelled and tooltipped.
pub fn badge_label(links: &ThreadIssues, aggregate: Option<&IssueStatus>) -> Option<String> {
    match links.links.as_slice() {
        [] => None,
        [only] => Some(match aggregate {
            Some(status) => format!(
                "Issue {}: {}, {}",
                only.display_key, only.title, status.state
            ),
            None => format!("Issue {}: {}", only.display_key, only.title),
        }),
        many => Some(format!("{} linked issues", many.len())),
    }
}

/// What reading each of the app's issues has found.
#[derive(Debug, Default)]
pub struct IssueStates {
    live: HashMap<String, Live>,
}

#[derive(Debug)]
enum Live {
    Loading,
    Ready {
        status: IssueStatus,
        at: DateTime<Utc>,
    },
    Failed {
        at: DateTime<Utc>,
    },
}

impl IssueStates {
    pub fn status(&self, link: &IssueRef) -> Option<&IssueStatus> {
        match self.live.get(&link.id) {
            Some(Live::Ready { status, .. }) => Some(status),
            _ => None,
        }
    }

    /// Whether `link` should be read now: never read, or read longer ago than `STALE_AFTER`
    /// (a failed read counts from when it failed). Marks it as being read.
    pub fn want(&mut self, link: &IssueRef, now: DateTime<Utc>) -> bool {
        let due = match self.live.get(&link.id) {
            None => true,
            Some(Live::Loading) => false,
            Some(Live::Ready { at, .. } | Live::Failed { at }) => {
                // A clock set back reads as not yet stale.
                (now - *at).to_std().is_ok_and(|age| age >= STALE_AFTER)
            }
        };
        if due {
            // A refresh keeps showing the last answer until the new one comes.
            let keeps = matches!(self.live.get(&link.id), Some(Live::Ready { .. }));
            if !keeps {
                self.live.insert(link.id.clone(), Live::Loading);
            } else if let Some(Live::Ready { at, .. }) = self.live.get_mut(&link.id) {
                // Not asked again while this read is in flight.
                *at = now;
            }
        }
        due
    }

    pub fn finish(&mut self, id: &str, result: Result<IssueStatus, String>, now: DateTime<Utc>) {
        let live = match result {
            Ok(status) => Live::Ready { status, at: now },
            Err(_) => match self.live.get(id) {
                // A refresh that failed keeps the last answer.
                Some(Live::Ready { status, at }) => Live::Ready {
                    status: status.clone(),
                    at: *at,
                },
                _ => Live::Failed { at: now },
            },
        };
        self.live.insert(id.to_owned(), live);
    }

    pub fn failed(&self, link: &IssueRef) -> bool {
        matches!(self.live.get(&link.id), Some(Live::Failed { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(key: &str) -> IssueRef {
        IssueRef {
            id: issue_id("github", "github.com", "acme/app", key),
            tracker: "github".into(),
            host: "github.com".into(),
            scope: "acme/app".into(),
            key: key.into(),
            project_id: ProjectId::new("p"),
            url: format!("https://github.com/acme/app/issues/{key}"),
            display_key: format!("#{key}"),
            title: format!("Issue {key}"),
        }
    }

    fn status(state: &str, tone: IssueTone) -> IssueStatus {
        IssueStatus {
            state: state.into(),
            tone,
            title: "t".into(),
            author: None,
            comment_count: 0,
            created_at: "2026-12-01T10:00:00Z".into(),
            scope: "acme/app".into(),
        }
    }

    #[test]
    fn the_badge_names_the_number_or_the_count() {
        let one = ThreadIssues {
            links: vec![link("12")],
        };
        assert_eq!(one.badge_text().as_deref(), Some("12"));
        assert_eq!(
            one.badge_url(),
            Some("https://github.com/acme/app/issues/12")
        );
        let two = ThreadIssues {
            links: vec![link("12"), link("13")],
        };
        assert_eq!(two.badge_text().as_deref(), Some("2"));
        assert_eq!(two.badge_url(), None);
        assert_eq!(ThreadIssues::default().badge_text(), None);
    }

    #[test]
    fn labels_say_the_state_once_it_is_known() {
        let one = ThreadIssues {
            links: vec![link("12")],
        };
        assert_eq!(
            badge_label(&one, None).as_deref(),
            Some("Issue #12: Issue 12")
        );
        let open = status("Open", IssueTone::Open);
        assert_eq!(
            badge_label(&one, Some(&open)).as_deref(),
            Some("Issue #12: Issue 12, Open")
        );
        let two = ThreadIssues {
            links: vec![link("12"), link("13")],
        };
        assert_eq!(badge_label(&two, None).as_deref(), Some("2 linked issues"));
    }

    #[test]
    fn the_aggregate_follows_t3s_sidebar_rule() {
        let open = status("Open", IssueTone::Open);
        let done = status("Completed", IssueTone::Completed);
        let dropped = status("Not planned", IssueTone::Stopped);
        // An open issue wins even while another is unread.
        assert_eq!(aggregate(&[None, Some(&open)]), Some(&open));
        // Nothing open and one unread: unknown.
        assert_eq!(aggregate(&[Some(&done), None]), None);
        // All read: work that stopped shows over work that finished.
        assert_eq!(aggregate(&[Some(&done), Some(&dropped)]), Some(&dropped));
        assert_eq!(aggregate(&[Some(&done)]), Some(&done));
        assert_eq!(aggregate(&[]), None);
    }

    #[test]
    fn an_issue_is_read_once_then_again_when_stale() {
        let mut states = IssueStates::default();
        let a = link("12");
        let start = Utc::now();
        assert!(states.want(&a, start));
        assert!(
            !states.want(&a, start),
            "a read in flight is not asked again"
        );
        states.finish(&a.id, Ok(status("Open", IssueTone::Open)), start);
        assert_eq!(states.status(&a).unwrap().state, "Open");
        assert!(!states.want(&a, start + Duration::from_secs(10)));
        assert!(states.want(&a, start + STALE_AFTER));
        // While it refreshes the old answer still shows, and a failed refresh keeps it.
        assert!(states.status(&a).is_some());
        states.finish(
            &a.id,
            Err("rate limited".into()),
            start + STALE_AFTER + Duration::from_secs(1),
        );
        assert_eq!(states.status(&a).unwrap().state, "Open");
    }

    #[test]
    fn a_failed_first_read_shows_nothing_and_is_retried_when_stale() {
        let mut states = IssueStates::default();
        let a = link("12");
        let start = Utc::now();
        assert!(states.want(&a, start));
        states.finish(&a.id, Err("no gh".into()), start);
        assert!(states.status(&a).is_none());
        assert!(states.failed(&a));
        assert!(!states.want(&a, start + Duration::from_secs(5)));
        assert!(states.want(&a, start + STALE_AFTER));
    }

    #[test]
    fn ids_ignore_the_case_of_host_and_scope() {
        assert_eq!(
            issue_id("github", "GitHub.com", "Acme/App", "7"),
            issue_id("github", "github.com", "acme/app", "7")
        );
    }
}
