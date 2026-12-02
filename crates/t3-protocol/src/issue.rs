//! Issue reads and writes as `issues.*` answers them (`packages/contracts/src/issue.ts`).
//!
//! Only what GitHub issues need: one tracker per host, no accounts, no reactions. Field names
//! and order follow the TypeScript schemas so a T3 client decodes ours and we decode theirs.

use serde::{Deserialize, Serialize};

use crate::ids::ProjectId;
use crate::orchestration::{PullRequestActor, PullRequestState};

/// `IssueActor` is `PullRequestActor`.
pub type IssueActor = PullRequestActor;

/// `IssueLabel` is `PullRequestLabel`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLabel {
    pub name: String,
    pub color: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueStateCategory {
    Open,
    Closed,
}

/// `IssueState`: the tracker's own name for the state, and the category filters key off.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueState {
    pub category: IssueStateCategory,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,
}

impl IssueState {
    pub fn open() -> IssueState {
        IssueState {
            category: IssueStateCategory::Open,
            name: "Open".into(),
            close_reason: None,
        }
    }

    fn closed(name: &str, reason: &str) -> IssueState {
        IssueState {
            category: IssueStateCategory::Closed,
            name: name.into(),
            close_reason: Some(reason.into()),
        }
    }

    pub fn completed() -> IssueState {
        Self::closed("Completed", "completed")
    }

    pub fn not_planned() -> IssueState {
        Self::closed("Not planned", "not-planned")
    }

    pub fn duplicate() -> IssueState {
        Self::closed("Duplicate", "duplicate")
    }

    /// `ISSUE_STATES`: what an issue in a repository without issue statuses can be moved to.
    pub fn github_states() -> Vec<IssueState> {
        vec![
            Self::open(),
            Self::completed(),
            Self::not_planned(),
            Self::duplicate(),
        ]
    }

    pub fn is_open(&self) -> bool {
        self.category == IssueStateCategory::Open
    }
}

/// What a listing asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueListState {
    All,
    #[default]
    Open,
    Closed,
}

/// `IssueSummary`: one row of a listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSummary {
    pub tracker: String,
    pub host: String,
    pub scope: String,
    pub key: String,
    pub display_key: String,
    pub title: String,
    pub url: String,
    pub author: Option<IssueActor>,
    pub state: IssueState,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub assignees: Vec<IssueActor>,
    pub labels: Vec<IssueLabel>,
    pub comment_count: u64,
}

/// `IssueListEntry`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueListEntry {
    #[serde(flatten)]
    pub summary: IssueSummary,
    pub project_id: ProjectId,
    pub project_title: String,
}

/// `IssueComment`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueComment {
    pub id: String,
    pub author: Option<IssueActor>,
    pub body: String,
    pub created_at: String,
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reactions: Option<Vec<serde_json::Value>>,
}

/// `IssueLinkedPullRequest`: a change request the tracker says closes or mentions the issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueLinkedPullRequest {
    pub repository: String,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub closes_issue: bool,
}

/// `IssueCapabilities`: what the tracker can do at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueCapabilities {
    pub create: bool,
    pub edit: bool,
    pub comment: bool,
    pub labels: bool,
    pub assignees: bool,
    pub reactions: bool,
    pub templates: bool,
    pub linked_pull_requests: bool,
    pub events: bool,
    pub search: bool,
}

impl IssueCapabilities {
    /// What the `gh`-backed GitHub tracker offers. T3's own offers more (edits, labels,
    /// reactions, templates, a timeline); those need GraphQL reads `gh issue` has no shape for.
    pub const GITHUB: IssueCapabilities = IssueCapabilities {
        create: true,
        edit: false,
        comment: true,
        labels: false,
        assignees: false,
        reactions: false,
        templates: false,
        linked_pull_requests: false,
        events: false,
        search: true,
    };
}

/// `IssueViewerPermissions`: what the signed-in account may do with this issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueViewerPermissions {
    pub set_state: bool,
    pub comment: bool,
    pub edit: bool,
    pub labels: bool,
    pub assignees: bool,
}

/// `IssueDetail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueDetail {
    #[serde(flatten)]
    pub summary: IssueSummary,
    pub project_id: ProjectId,
    pub project_title: String,
    /// False for an issue outside every project's scope, which is read-only through this server.
    pub writable: bool,
    pub capabilities: IssueCapabilities,
    pub viewer_permissions: IssueViewerPermissions,
    /// Every state the issue can be in, its current one included.
    pub states: Vec<IssueState>,
    pub viewer: Option<String>,
    pub body: String,
    /// Absent from a tracker with no reactions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reactions: Option<Vec<serde_json::Value>>,
    pub comments: Vec<IssueComment>,
    /// Where older comments carry on; null once the conversation is whole.
    pub comments_cursor: Option<String>,
    pub events: Vec<serde_json::Value>,
    pub linked_pull_requests: Vec<IssueLinkedPullRequest>,
}

/// `IssueTrackerSummary`: one tracker account the workspace has projects on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueTrackerSummary {
    pub tracker: String,
    pub host: String,
    pub project_count: u64,
    pub capabilities: Option<IssueCapabilities>,
    pub configured: bool,
    pub detail: Option<String>,
}

/// `IssueListProjectError`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueListProjectError {
    pub project_id: ProjectId,
    pub project_title: String,
    pub message: String,
}

/// `IssueScopeRef`: a scope a listing covers, with one project that reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueScopeRef {
    pub project_id: ProjectId,
    pub tracker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub scope: String,
}

/// `IssueListResult`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueListResult {
    pub viewers: std::collections::BTreeMap<String, String>,
    pub trackers: Vec<IssueTrackerSummary>,
    pub entries: Vec<IssueListEntry>,
    pub errors: Vec<IssueListProjectError>,
    pub next_cursors: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<IssueScopeRef>>,
}

/// `IssueCommentsPage`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueCommentsPage {
    pub comments: Vec<IssueComment>,
    pub next_cursor: Option<String>,
}

/// One thread of `IssueLinkedThreadsResult`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueLinkedThread {
    pub id: crate::ids::ThreadId,
    pub project_id: ProjectId,
    pub title: String,
    pub archived_at: Option<String>,
    pub settled: bool,
}

/// `IssueLinkedThreadsResult`: the threads an issue is linked to, most recently active first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLinkedThreadsResult {
    pub threads: Vec<IssueLinkedThread>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_closed_state_names_its_reason_and_an_open_one_has_none() {
        assert_eq!(
            serde_json::to_value(IssueState::open()).unwrap(),
            json!({"category": "open", "name": "Open"})
        );
        assert_eq!(
            serde_json::to_value(IssueState::not_planned()).unwrap(),
            json!({"category": "closed", "name": "Not planned", "closeReason": "not-planned"})
        );
    }

    #[test]
    fn a_list_entry_flattens_the_summary_in_t3s_order() {
        let entry = IssueListEntry {
            summary: IssueSummary {
                tracker: "github".into(),
                host: "github.com".into(),
                scope: "acme/app".into(),
                key: "3".into(),
                display_key: "#3".into(),
                title: "t".into(),
                url: "https://github.com/acme/app/issues/3".into(),
                author: None,
                state: IssueState::open(),
                created_at: "2026-12-01T10:00:00Z".into(),
                updated_at: "2026-12-01T11:00:00Z".into(),
                closed_at: None,
                assignees: vec![],
                labels: vec![],
                comment_count: 2,
            },
            project_id: ProjectId::new("p"),
            project_title: "App".into(),
        };
        let keys: Vec<String> = serde_json::to_value(&entry)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            keys,
            [
                "tracker",
                "host",
                "scope",
                "key",
                "displayKey",
                "title",
                "url",
                "author",
                "state",
                "createdAt",
                "updatedAt",
                "closedAt",
                "assignees",
                "labels",
                "commentCount",
                "projectId",
                "projectTitle"
            ]
        );
    }
}
