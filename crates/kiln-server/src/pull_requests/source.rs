//! The seam to a code host: what pull request tracking needs to ask, and how it can fail.
//!
//! [`crate::pull_requests::GhCli`] answers through the GitHub CLI; tests answer with
//! [`crate::pull_requests::FakeSourceControl`]. Nothing else in the server talks to a host.

use std::fmt::Debug;
use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kiln_protocol::issue::{IssueComment, IssueListState, IssueState, IssueSummary};
use kiln_protocol::orchestration::{
    ChecksState, Mergeability, PullRequestActor, PullRequestKey, PullRequestSnapshot,
    PullRequestState, ReviewDecision,
};
use kiln_protocol::pull_request::{PullRequestActivity, PullRequestFacts};

/// What the host said about one pull request (T3's `PullRequestSummary`, minus what threads do
/// not keep).
#[derive(Clone, Debug, PartialEq)]
pub struct PullRequestSummary {
    pub url: String,
    pub state: PullRequestState,
    pub title: String,
    pub head_branch: String,
    pub base_branch: String,
    pub is_draft: bool,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub merged_at: Option<String>,
    pub author: Option<PullRequestActor>,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub changed_files: Option<u64>,
    pub review_decision: Option<ReviewDecision>,
    pub checks_state: Option<ChecksState>,
    pub mergeability: Mergeability,
}

impl PullRequestSummary {
    /// The snapshot a link keeps (`snapshotFieldsOf`), stamped with when it was read.
    pub fn snapshot(&self, synced_at: &str) -> PullRequestSnapshot {
        PullRequestSnapshot {
            state: self.state,
            title: self.title.clone(),
            head_branch: self.head_branch.clone(),
            base_branch: self.base_branch.clone(),
            is_draft: self.is_draft,
            updated_at: Some(self.updated_at.clone()),
            synced_at: synced_at.to_owned(),
            closed_at: Some(self.closed_at.clone()),
            merged_at: Some(self.merged_at.clone()),
            author: self.author.clone().map(Some),
            additions: self.additions,
            deletions: self.deletions,
            changed_files: self.changed_files,
            review_decision: Some(self.review_decision),
            checks_state: Some(self.checks_state),
            mergeability: Some(self.mergeability),
            rebase_required: None,
        }
    }
}

/// The pull request a branch has on the host (`GitBranchPullRequest`).
#[derive(Clone, Debug, PartialEq)]
pub struct BranchPullRequest {
    pub number: u64,
    pub url: String,
    pub state: PullRequestState,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub merged_at: Option<String>,
}

impl BranchPullRequest {
    /// `host/owner/repo`, from the pull request's URL.
    pub fn repository_key(&self) -> Option<String> {
        let key = kiln_protocol::orchestration::parse_pull_request_url(&self.url)?;
        Some(format!("{}/{}", key.host, key.repository))
    }
}

/// A branch's open pull request, as the stacked git action reports it (`findOpenPr`).
#[derive(Clone, Debug, PartialEq)]
pub struct OpenPullRequest {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub base_branch: String,
    pub head_branch: String,
}

/// A pull request to open (`createChangeRequest`).
#[derive(Clone, Debug, PartialEq)]
pub struct NewPullRequest {
    pub base_branch: String,
    pub head_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// An issue named on a host: `scope` is `owner/repo`, `key` the issue number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueTarget {
    pub host: String,
    pub scope: String,
    pub key: String,
}

impl IssueTarget {
    /// `host/scope#key` without case, as a cache and a fake name it.
    pub fn id(&self) -> String {
        format!(
            "{}/{}#{}",
            self.host.to_lowercase(),
            self.scope.to_lowercase(),
            self.key
        )
    }
}

/// An issue as the host answered it: the summary a list shows, its body and every comment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueRead {
    pub summary: IssueSummary,
    pub body: String,
    /// Oldest first.
    pub comments: Vec<IssueComment>,
}

/// What a listing asks of one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueQuery {
    pub state: IssueListState,
    pub query: Option<String>,
    pub limit: usize,
}

/// An issue to file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewIssue {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
}

/// `IssueCreateResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedIssue {
    pub key: String,
    pub display_key: String,
    pub url: String,
}

/// What a watch reads of a pull request: its state, how it ended, and (while open) what the
/// watch rules judge ([`kiln_domain::pull_request_watch::WatchRead`]).
#[derive(Clone, Debug, PartialEq)]
pub struct WatchDetail {
    pub state: PullRequestState,
    pub base_branch: String,
    pub merge_commit_sha: Option<String>,
    /// The login of whoever merged it.
    pub merged_by: Option<String>,
    pub read: kiln_domain::pull_request_watch::WatchRead,
    /// Every comment and review on the pull request, oldest first; `None` when the host could
    /// not list them, so the watch keeps its watermark.
    pub remarks: Option<Vec<kiln_domain::pull_request_watch::Remark>>,
}

/// A pull request's conversation, and its state when that was read.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivityRead {
    pub state: PullRequestState,
    pub activity: PullRequestActivity,
}

/// Why the host could not answer.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum SourceError {
    /// The CLI is not installed.
    #[error(
        "No GitHub credential: install the GitHub CLI (https://cli.github.com) and run `gh auth login`."
    )]
    CliMissing,
    #[error("No GitHub credential for {host}: run `gh auth login --hostname {host}`.")]
    NotSignedIn { host: String },
    /// The host has no such pull request, or the credential cannot see it.
    #[error("GitHub could not find the pull request, or the credential cannot see it.")]
    NotFound,
    /// `retry_at` is the host's reset time when it gave one.
    #[error("GitHub API rate limit exceeded.")]
    RateLimited { retry_at: Option<DateTime<Utc>> },
    /// The folder's remotes are not on a host this server can talk to.
    #[error("No source control provider is registered for this repository's remotes.")]
    UnknownProvider,
    #[error("{0}")]
    Failed(String),
}

impl SourceError {
    /// Asking again will not help until someone installs or signs in, or the host changes its mind.
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            SourceError::CliMissing | SourceError::NotSignedIn { .. } | SourceError::NotFound
        )
    }
}

/// Whether the CLI for a host is there and signed in (`gh --version`, `gh auth status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    Ready,
    CliMissing,
    SignedOut,
    Unknown,
}

#[async_trait]
pub trait SourceControl: Debug + Send + Sync + 'static {
    /// Reads one pull request. `cwd` is a checkout of the project the link belongs to.
    async fn summary(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
        url: &str,
    ) -> Result<PullRequestSummary, SourceError>;

    /// The pull request `branch` has on the host: the open one, else the most recently updated.
    async fn branch_pull_request(
        &self,
        cwd: &Path,
        branch: &str,
    ) -> Result<Option<BranchPullRequest>, SourceError>;

    /// The open pull request whose head is `branch`, if any.
    async fn open_pull_request(
        &self,
        cwd: &Path,
        branch: &str,
    ) -> Result<Option<OpenPullRequest>, SourceError>;

    /// Opens a pull request on the host (the branch must already be pushed) and returns its URL.
    async fn create_pull_request(
        &self,
        cwd: &Path,
        request: &NewPullRequest,
    ) -> Result<String, SourceError>;

    async fn availability(&self, host: &str) -> Availability;

    /// Reads what a watch needs of one pull request: checks with their required flags, comments
    /// and reviews, mergeability, the merge queue, and who the server reads as.
    async fn watch_detail(
        &self,
        _cwd: &Path,
        _key: &PullRequestKey,
        _url: &str,
    ) -> Result<WatchDetail, SourceError> {
        Err(SourceError::UnknownProvider)
    }

    /// Reads a pull request's details and the newest result of each check on its head.
    async fn pull_request_facts(
        &self,
        _cwd: &Path,
        _key: &PullRequestKey,
    ) -> Result<PullRequestFacts, SourceError> {
        Err(SourceError::UnknownProvider)
    }

    /// Reads a pull request's comments, reviews and review threads, without hidden ones.
    async fn pull_request_activity(
        &self,
        _cwd: &Path,
        _key: &PullRequestKey,
    ) -> Result<ActivityRead, SourceError> {
        Err(SourceError::UnknownProvider)
    }

    /// Reads one issue and its comments. `cwd` is a checkout of the project that serves it.
    async fn issue(&self, cwd: &Path, target: &IssueTarget) -> Result<IssueRead, SourceError>;

    /// The repository's issues, newest updated first.
    async fn issues(
        &self,
        cwd: &Path,
        host: &str,
        scope: &str,
        query: &IssueQuery,
    ) -> Result<Vec<IssueSummary>, SourceError>;

    async fn create_issue(
        &self,
        cwd: &Path,
        host: &str,
        scope: &str,
        issue: &NewIssue,
    ) -> Result<CreatedIssue, SourceError>;

    async fn comment_on_issue(
        &self,
        cwd: &Path,
        target: &IssueTarget,
        body: &str,
    ) -> Result<(), SourceError>;

    /// Moves the issue to one of [`IssueState::github_states`].
    async fn set_issue_state(
        &self,
        cwd: &Path,
        target: &IssueTarget,
        state: &IssueState,
    ) -> Result<(), SourceError>;
}
