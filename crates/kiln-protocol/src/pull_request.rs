//! A pull request's details, checks and conversation as `pullRequests.detail`,
//! `pullRequests.checks` and `pullRequests.activity` answer them
//! (`packages/contracts/src/pullRequest.ts`).
//!
//! Lists T3 may extend (actions, merge methods, verdicts) are plain strings, so a newer server's
//! answer still decodes.

mod readable;

pub use readable::readable_body;

use serde::{Deserialize, Serialize};

use crate::ids::ProjectId;
use crate::orchestration::{Mergeability, PullRequestActor, PullRequestState};

/// Who GitHub shows as the author when the account was deleted.
pub const DELETED_ACCOUNT: &str = "ghost";

/// The author's login, as GitHub shows it.
pub fn author_login(author: Option<&PullRequestActor>) -> &str {
    author.map_or(DELETED_ACCOUNT, |author| &author.login)
}

/// `PullRequestRef`: names one pull request, read through a project's server.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestRef {
    pub project_id: ProjectId,
    /// Absent means the project's own host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub repository: String,
    pub number: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PullRequestCheckStatus {
    Pending,
    ActionRequired,
    Success,
    Failure,
    Skipped,
    Neutral,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCheck {
    pub name: String,
    pub status: PullRequestCheckStatus,
    pub description: Option<String>,
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// Not a check: it stands for ones the host could not list, so the list is incomplete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestLabel {
    pub name: String,
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `PullRequestReviewCapabilities`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestReviewCapabilities {
    pub inline_comment: bool,
    #[serde(default)]
    pub range_comment: bool,
    pub reply: bool,
    pub resolve: bool,
    pub verdicts: Vec<String>,
}

/// `PullRequestReviewerCapabilities`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestReviewerCapabilities {
    pub request: bool,
    pub list_candidates: bool,
    #[serde(default)]
    pub search_candidates: bool,
}

/// `PullRequestEditCapabilities`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestEditCapabilities {
    pub change_request: bool,
    pub comment: bool,
    #[serde(default)]
    pub maintainer_edits: bool,
}

/// `PullRequestCapabilities`: what the server can do on this host. The default is nothing. A
/// flag T3 may leave out means "cannot", as `false` does.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCapabilities {
    pub diff: bool,
    pub comment: bool,
    pub actions: Vec<String>,
    pub merge_methods: Vec<String>,
    #[serde(default)]
    pub delete_branch: bool,
    #[serde(default)]
    pub update_methods: Vec<String>,
    pub search: bool,
    #[serde(default)]
    pub reactions: bool,
    pub review: PullRequestReviewCapabilities,
    pub reviewers: PullRequestReviewerCapabilities,
    #[serde(default)]
    pub edit: PullRequestEditCapabilities,
    #[serde(default)]
    pub stacks: bool,
    #[serde(default)]
    pub stack_actions: bool,
    #[serde(default)]
    pub stack_auto_merge: bool,
    #[serde(default)]
    pub labels: bool,
    #[serde(default)]
    pub mentions: bool,
    #[serde(default)]
    pub reference_sigils: Vec<String>,
    /// An empty list a while after a push means no check reported.
    #[serde(default)]
    pub checks_always_report: bool,
    #[serde(default)]
    pub withheld_file_diff: bool,
}

/// `PullRequestViewerPermissions`. T3 reads a permission nobody reported as granted, so an
/// absent one stays `None` here and a server that refuses it must say `false`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestViewerPermissions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_rebase: Option<bool>,
    pub actions: Vec<String>,
    pub comment: bool,
    pub resolve: bool,
    pub verdicts: Vec<String>,
    pub request_reviewers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_methods: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_change_request: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintainer_edits: Option<bool>,
}

impl PullRequestViewerPermissions {
    /// Every permission refused by name.
    pub fn none() -> Self {
        PullRequestViewerPermissions {
            stack_rebase: Some(false),
            actions: vec![],
            comment: false,
            resolve: false,
            verdicts: vec![],
            request_reviewers: false,
            update_methods: Some(vec![]),
            labels: Some(false),
            edit_change_request: Some(false),
            maintainer_edits: Some(false),
        }
    }
}

/// `PullRequestMergeCapabilities`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PullRequestMergeCapabilities {
    pub merge: bool,
    pub squash: bool,
    pub rebase: bool,
    #[serde(default)]
    pub fast_forward: bool,
}

/// `PullRequestMergeQueueRemoval`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestMergeQueueRemoval {
    pub id: String,
    pub removed_at: String,
    pub reason: Option<String>,
}

/// What the host says of a pull request: the part of `PullRequestDetail` that doesn't depend on
/// the project it is read through.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestFacts {
    pub title: String,
    pub body: String,
    pub url: String,
    pub author: Option<PullRequestActor>,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub mergeability: Mergeability,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub head_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_repository_name_with_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub base_branch: String,
    pub created_at: String,
    pub updated_at: String,
    pub merged_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_by: Option<PullRequestActor>,
    pub closed_at: Option<String>,
    pub reviewers: Vec<PullRequestActor>,
    pub labels: Vec<PullRequestLabel>,
    /// Failing checks first.
    pub checks: Vec<PullRequestCheck>,
    /// The login the server reads the host as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<String>,
    /// `up-to-date`, `behind` or `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_comparison: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_by: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_merge_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_merge_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_removal: Option<PullRequestMergeQueueRemoval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintainer_can_modify: Option<bool>,
}

/// `PullRequestDetail`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDetail {
    pub provider: String,
    pub capabilities: PullRequestCapabilities,
    pub viewer_permissions: PullRequestViewerPermissions,
    pub merge_capabilities: PullRequestMergeCapabilities,
    pub project_id: ProjectId,
    pub project_title: String,
    pub workspace_root: String,
    pub repository: String,
    pub number: u64,
    /// When the read of the host began, in epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_approvals_required: Option<u64>,
    #[serde(flatten)]
    pub facts: PullRequestFacts,
}

/// `PullRequestChecks`. T3 answers `null` for a host whose checks can't be read alone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestChecks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<i64>,
    pub state: PullRequestState,
    pub checks: Vec<PullRequestCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_approvals_required: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PullRequestCommentKind {
    /// On the conversation.
    IssueComment,
    /// In a review thread, which [`PullRequestActivity::review_threads`] holds too.
    ReviewComment,
    /// A review's verdict and summary.
    Review,
}

/// `PullRequestComment`: anything said on a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestComment {
    pub id: String,
    pub kind: PullRequestCommentKind,
    pub author: Option<PullRequestActor>,
    pub body: String,
    pub created_at: String,
    #[serde(default)]
    pub edited_at: Option<String>,
    pub url: Option<String>,
    /// The file of a review comment.
    pub path: Option<String>,
    /// A review's verdict as the host spells it, such as `CHANGES_REQUESTED`.
    pub review_state: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestDiffSide {
    Left,
    Right,
}

/// `PullRequestThreadComment`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestThreadComment {
    pub id: String,
    pub author: Option<PullRequestActor>,
    pub body: String,
    pub created_at: String,
    #[serde(default)]
    pub edited_at: Option<String>,
    pub url: Option<String>,
    /// The review that posted the comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_url: Option<String>,
}

/// `PullRequestReviewThread`: a comment on the diff, and its replies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestReviewThread {
    pub id: String,
    pub path: String,
    /// `None` when the diff no longer has the line, or the comment is on the whole file.
    pub line: Option<u64>,
    pub side: PullRequestDiffSide,
    pub is_resolved: bool,
    pub is_outdated: bool,
    /// Oldest first.
    pub comments: Vec<PullRequestThreadComment>,
    /// More than `comments` holds when not all of them were read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_count: Option<u64>,
}

/// `PullRequestCommit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCommit {
    pub oid: String,
    pub message_headline: String,
    pub committed_date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authors: Option<Vec<PullRequestActor>>,
}

/// `PullRequestActivity`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestActivity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<PullRequestActor>,
    /// Those asked to review, then those who did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewers: Option<Vec<PullRequestActor>>,
    /// Oldest first, with those of every review thread.
    pub comments: Vec<PullRequestComment>,
    pub comment_count: u64,
    /// Some comments, reviews or thread comments were not read.
    pub comments_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_threads_truncated: Option<bool>,
    pub review_threads: Vec<PullRequestReviewThread>,
    pub commits: Vec<PullRequestCommit>,
}
