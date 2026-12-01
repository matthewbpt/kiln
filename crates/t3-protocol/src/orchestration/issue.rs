//! A thread's linked issues (`ThreadIssueLink` in `packages/contracts/src/issue.ts`), and the
//! URL reading T3's GitHub tracker does for them (`parseIssuePath`).
//!
//! A link records how the tracker named the issue when it was made; nothing refreshes it, and
//! opening the issue reads its live state (`ThreadIssueService.ts`).

use serde::{Deserialize, Serialize};

use crate::ids::ProjectId;

/// Who created a thread ↔ issue link (`ThreadIssueLinkSource`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueLinkSource {
    Manual,
    Agent,
}

/// `ThreadIssueKey`: an issue's identity as a thread link sees it. Tracker-level, so the same
/// issue linked through two projects compares equal. `host` is always written, because a link
/// outlives the project whose binding supplied the default.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadIssueKey {
    pub tracker: String,
    pub host: String,
    pub scope: String,
    pub key: String,
}

impl ThreadIssueKey {
    /// `threadIssueKeyOf`: host and scope are compared lower-cased, the key as written.
    pub fn identity(&self) -> (String, String, String, String) {
        (
            self.tracker.clone(),
            self.host.trim().to_lowercase(),
            self.scope.trim().to_lowercase(),
            self.key.trim().to_owned(),
        )
    }

    /// `threadIssueKeysEqual`.
    pub fn same_as(&self, other: &ThreadIssueKey) -> bool {
        self.identity() == other.identity()
    }
}

/// `ThreadIssueLink`: an issue linked to a thread. `project_id` is the project the issue is read
/// through (which need not own it); `url` is what the agent or user handed over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadIssueLink {
    pub tracker: String,
    pub host: String,
    pub scope: String,
    pub key: String,
    pub project_id: ProjectId,
    pub url: String,
    pub source: IssueLinkSource,
    pub linked_at: String,
    /// As the tracker named the issue when it was linked (`#123`).
    pub display_key: String,
    pub title: String,
}

impl ThreadIssueLink {
    pub fn issue_key(&self) -> ThreadIssueKey {
        ThreadIssueKey {
            tracker: self.tracker.clone(),
            host: self.host.clone(),
            scope: self.scope.clone(),
            key: self.key.clone(),
        }
    }
}

/// The tracker kind of GitHub issues.
pub const GITHUB_TRACKER: &str = "github";

/// An issue URL read the way T3's `parseIssueUrl` reads GitHub's: `https://<host>/<owner>/<repo>/
/// issues/<n>`, ignoring a trailing path, query and fragment. Host and scope come back
/// lower-cased and `key` is the number. Any host is accepted here; the caller decides whether a
/// project vouches for it.
pub fn parse_issue_url(url: &str) -> Option<ThreadIssueKey> {
    let url = url::Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = url.host_str()?.to_lowercase();
    let segments: Vec<&str> = url.path_segments()?.collect();
    let [owner, repo, "issues", number, ..] = segments.as_slice() else {
        return None;
    };
    if owner.is_empty() || repo.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: u64 = number.parse().ok().filter(|n| *n >= 1)?;
    Some(ThreadIssueKey {
        tracker: GITHUB_TRACKER.to_owned(),
        host,
        scope: format!("{owner}/{repo}").to_lowercase(),
        key: number.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_link_round_trips_in_t3s_field_order() {
        let wire = json!({
            "tracker": "github", "host": "github.com", "scope": "acme/app", "key": "12",
            "projectId": "p1", "url": "https://github.com/acme/app/issues/12",
            "source": "agent", "linkedAt": "2026-12-01T10:00:00.000Z",
            "displayKey": "#12", "title": "Crash on start"
        });
        let link: ThreadIssueLink = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(link.source, IssueLinkSource::Agent);
        let encoded = serde_json::to_string(&link).unwrap();
        assert_eq!(encoded, serde_json::to_string(&wire).unwrap());
    }

    #[test]
    fn keys_compare_host_and_scope_without_case_but_not_the_key() {
        let key = |host: &str, scope: &str, number: &str| ThreadIssueKey {
            tracker: "github".into(),
            host: host.into(),
            scope: scope.into(),
            key: number.into(),
        };
        assert!(key("GitHub.com", "Acme/App", "7").same_as(&key("github.com", "acme/app", "7")));
        assert!(!key("github.com", "acme/app", "7").same_as(&key("github.com", "acme/app", "8")));
    }

    #[test]
    fn parses_github_issue_urls_and_nothing_else() {
        let parsed =
            parse_issue_url("https://GitHub.com/Acme/App/issues/42#issuecomment-1").unwrap();
        assert_eq!(
            (
                parsed.host.as_str(),
                parsed.scope.as_str(),
                parsed.key.as_str()
            ),
            ("github.com", "acme/app", "42")
        );
        assert!(parse_issue_url("https://github.com/acme/app/pull/42").is_none());
        assert!(parse_issue_url("https://github.com/acme/app/issues/0").is_none());
        assert!(parse_issue_url("https://github.com/acme/app/issues/abc").is_none());
        assert!(parse_issue_url("ftp://github.com/acme/app/issues/1").is_none());
        assert!(parse_issue_url("not a url").is_none());
    }
}
