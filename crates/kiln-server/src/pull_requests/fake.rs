//! A scripted [`SourceControl`] for tests: no network, no `gh`. Answers what it was told to and
//! records what it was asked.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use kiln_protocol::issue::{IssueComment, IssueState, IssueSummary};
use kiln_protocol::orchestration::{Mergeability, PullRequestKey, PullRequestState};
use kiln_protocol::pull_request::{PullRequestActivity, PullRequestFacts};

use super::source::{
    ActivityRead, Availability, BranchPullRequest, CreatedIssue, IssueQuery, IssueRead,
    IssueTarget, NewIssue, NewPullRequest, OpenPullRequest, PullRequestSummary, SourceControl,
    SourceError, WatchDetail,
};

/// What a test did to the issues through the fake, in order. Nothing leaves the process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueWrite {
    Created { scope: String, issue: NewIssue },
    Commented { id: String, body: String },
    StateSet { id: String, state: IssueState },
}

#[derive(Debug, Default)]
struct State {
    summaries: HashMap<String, Result<PullRequestSummary, SourceError>>,
    branches: HashMap<String, Result<Option<BranchPullRequest>, SourceError>>,
    availability: Option<Availability>,
    summary_calls: Vec<String>,
    watch_details: HashMap<String, Result<WatchDetail, SourceError>>,
    watch_calls: Vec<String>,
    facts: HashMap<String, Result<PullRequestFacts, SourceError>>,
    facts_calls: Vec<String>,
    facts_delay: Duration,
    activities: HashMap<String, Result<ActivityRead, SourceError>>,
    activity_calls: Vec<String>,
    activity_delay: Duration,
    branch_calls: Vec<String>,
    open: HashMap<String, OpenPullRequest>,
    /// What creating a pull request answers: a URL, or why it failed.
    create_answer: Option<Result<String, SourceError>>,
    created: Vec<(String, NewPullRequest)>,
    issues: HashMap<String, Result<IssueRead, SourceError>>,
    issue_reads: Vec<String>,
    issue_list_calls: Vec<String>,
    issue_writes: Vec<IssueWrite>,
    next_issue_number: u64,
}

#[derive(Debug, Default)]
pub struct FakeSourceControl(Mutex<State>);

impl FakeSourceControl {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What reading `host/repository#number` answers from now on.
    pub fn set_summary(&self, key_id: &str, answer: Result<PullRequestSummary, SourceError>) {
        self.state().summaries.insert(key_id.to_owned(), answer);
    }

    /// What `branch` answers from now on.
    pub fn set_branch(&self, branch: &str, answer: Result<Option<BranchPullRequest>, SourceError>) {
        self.state().branches.insert(branch.to_owned(), answer);
    }

    pub fn set_availability(&self, availability: Availability) {
        self.state().availability = Some(availability);
    }

    /// The open pull request `branch` has from now on.
    pub fn set_open(&self, branch: &str, pull_request: OpenPullRequest) {
        self.state().open.insert(branch.to_owned(), pull_request);
    }

    /// What opening a pull request answers from now on (default: `https://github.com/acme/app/pull/1`).
    pub fn set_create_answer(&self, answer: Result<String, SourceError>) {
        self.state().create_answer = Some(answer);
    }

    /// Every pull request opened, with the folder it was asked from.
    pub fn created(&self) -> Vec<(String, NewPullRequest)> {
        self.state().created.clone()
    }

    /// What a watch reading `host/repository#number` answers from now on.
    pub fn set_watch_detail(&self, key_id: &str, answer: Result<WatchDetail, SourceError>) {
        self.state().watch_details.insert(key_id.to_owned(), answer);
    }

    /// The `host/repository#number` of every watch read, in order.
    pub fn watch_calls(&self) -> Vec<String> {
        self.state().watch_calls.clone()
    }

    /// What reading the details and checks of `host/repository#number` answers from now on.
    pub fn set_facts(&self, key_id: &str, answer: Result<PullRequestFacts, SourceError>) {
        self.state().facts.insert(key_id.to_owned(), answer);
    }

    /// How long the host takes to answer a read of details and checks from now on.
    pub fn set_facts_delay(&self, delay: Duration) {
        self.state().facts_delay = delay;
    }

    /// The `host/repository#number` of every read of details and checks, in order.
    pub fn facts_calls(&self) -> Vec<String> {
        self.state().facts_calls.clone()
    }

    /// What reading the conversation of `host/repository#number` answers from now on.
    pub fn set_activity(&self, key_id: &str, answer: Result<ActivityRead, SourceError>) {
        self.state().activities.insert(key_id.to_owned(), answer);
    }

    /// How long the host takes to answer a read of a conversation from now on.
    pub fn set_activity_delay(&self, delay: Duration) {
        self.state().activity_delay = delay;
    }

    /// The `host/repository#number` of every read of a conversation, in order.
    pub fn activity_calls(&self) -> Vec<String> {
        self.state().activity_calls.clone()
    }

    /// The `host/repository#number` of every summary read, in order.
    pub fn summary_calls(&self) -> Vec<String> {
        self.state().summary_calls.clone()
    }

    pub fn branch_calls(&self) -> Vec<String> {
        self.state().branch_calls.clone()
    }

    /// What reading `host/scope#key` answers from now on.
    pub fn set_issue(&self, id: &str, answer: Result<IssueRead, SourceError>) {
        self.state().issues.insert(id.to_owned(), answer);
    }

    /// The `host/scope#key` of every issue read, in order.
    pub fn issue_reads(&self) -> Vec<String> {
        self.state().issue_reads.clone()
    }

    /// The `host/scope` of every listing asked for.
    pub fn issue_list_calls(&self) -> Vec<String> {
        self.state().issue_list_calls.clone()
    }

    /// Every create, comment and state change asked of the fake.
    pub fn issue_writes(&self) -> Vec<IssueWrite> {
        self.state().issue_writes.clone()
    }
}

#[async_trait]
impl SourceControl for FakeSourceControl {
    async fn summary(
        &self,
        _cwd: &Path,
        key: &PullRequestKey,
        _url: &str,
    ) -> Result<PullRequestSummary, SourceError> {
        let id = key.id();
        let mut state = self.state();
        state.summary_calls.push(id.clone());
        state
            .summaries
            .get(&id)
            .cloned()
            .unwrap_or(Err(SourceError::NotFound))
    }

    async fn watch_detail(
        &self,
        _cwd: &Path,
        key: &PullRequestKey,
        _url: &str,
    ) -> Result<WatchDetail, SourceError> {
        let id = key.id();
        let mut state = self.state();
        state.watch_calls.push(id.clone());
        state
            .watch_details
            .get(&id)
            .cloned()
            .unwrap_or(Err(SourceError::NotFound))
    }

    async fn pull_request_facts(
        &self,
        _cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<PullRequestFacts, SourceError> {
        let id = key.id();
        // What the host knew when it was asked, however long it takes to say so.
        let (answer, delay) = {
            let mut state = self.state();
            state.facts_calls.push(id.clone());
            let answer = state.facts.get(&id).cloned();
            (answer, state.facts_delay)
        };
        tokio::time::sleep(delay).await;
        answer.unwrap_or(Err(SourceError::NotFound))
    }

    async fn pull_request_activity(
        &self,
        _cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<ActivityRead, SourceError> {
        let id = key.id();
        let (answer, delay) = {
            let mut state = self.state();
            state.activity_calls.push(id.clone());
            let answer = state.activities.get(&id).cloned();
            (answer, state.activity_delay)
        };
        tokio::time::sleep(delay).await;
        answer.unwrap_or(Err(SourceError::NotFound))
    }

    async fn branch_pull_request(
        &self,
        _cwd: &Path,
        branch: &str,
    ) -> Result<Option<BranchPullRequest>, SourceError> {
        let mut state = self.state();
        state.branch_calls.push(branch.to_owned());
        state.branches.get(branch).cloned().unwrap_or(Ok(None))
    }

    async fn open_pull_request(
        &self,
        _cwd: &Path,
        branch: &str,
    ) -> Result<Option<OpenPullRequest>, SourceError> {
        Ok(self.state().open.get(branch).cloned())
    }

    async fn create_pull_request(
        &self,
        cwd: &Path,
        request: &NewPullRequest,
    ) -> Result<String, SourceError> {
        let mut state = self.state();
        state
            .created
            .push((cwd.display().to_string(), request.clone()));
        let answer = state
            .create_answer
            .clone()
            .unwrap_or_else(|| Ok("https://github.com/acme/app/pull/1".to_owned()));
        if answer.is_ok() {
            // The host now has it open.
            let number = parse_number(answer.as_deref().unwrap_or_default());
            state.open.insert(
                request.head_branch.clone(),
                OpenPullRequest {
                    number,
                    url: answer.clone().unwrap_or_default(),
                    title: request.title.clone(),
                    base_branch: request.base_branch.clone(),
                    head_branch: request.head_branch.clone(),
                },
            );
        }
        answer
    }

    async fn issue(&self, _cwd: &Path, target: &IssueTarget) -> Result<IssueRead, SourceError> {
        let id = target.id();
        let mut state = self.state();
        state.issue_reads.push(id.clone());
        state
            .issues
            .get(&id)
            .cloned()
            .unwrap_or(Err(SourceError::NotFound))
    }

    async fn issues(
        &self,
        _cwd: &Path,
        host: &str,
        scope: &str,
        query: &IssueQuery,
    ) -> Result<Vec<IssueSummary>, SourceError> {
        let mut state = self.state();
        state.issue_list_calls.push(format!("{host}/{scope}"));
        let prefix = format!("{host}/{scope}#");
        let mut found: Vec<IssueSummary> = state
            .issues
            .iter()
            .filter(|(id, _)| id.starts_with(&prefix))
            .filter_map(|(_, read)| read.as_ref().ok().map(|r| r.summary.clone()))
            .filter(|summary| match query.state {
                kiln_protocol::issue::IssueListState::All => true,
                kiln_protocol::issue::IssueListState::Open => summary.state.is_open(),
                kiln_protocol::issue::IssueListState::Closed => !summary.state.is_open(),
            })
            .filter(|summary| {
                query
                    .query
                    .as_deref()
                    .is_none_or(|text| summary.title.to_lowercase().contains(&text.to_lowercase()))
            })
            .collect();
        found.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.key.cmp(&b.key)));
        found.truncate(query.limit);
        Ok(found)
    }

    async fn create_issue(
        &self,
        _cwd: &Path,
        host: &str,
        scope: &str,
        issue: &NewIssue,
    ) -> Result<CreatedIssue, SourceError> {
        let mut state = self.state();
        state.next_issue_number += 1;
        let key = (1000 + state.next_issue_number).to_string();
        let url = format!("https://{host}/{scope}/issues/{key}");
        state.issue_writes.push(IssueWrite::Created {
            scope: scope.to_owned(),
            issue: issue.clone(),
        });
        let read = issue_read(host, scope, &key, &issue.title, IssueState::open());
        state
            .issues
            .insert(format!("{host}/{scope}#{key}"), Ok(read));
        Ok(CreatedIssue {
            display_key: format!("#{key}"),
            key,
            url,
        })
    }

    async fn comment_on_issue(
        &self,
        _cwd: &Path,
        target: &IssueTarget,
        body: &str,
    ) -> Result<(), SourceError> {
        let id = target.id();
        let mut state = self.state();
        if !matches!(state.issues.get(&id), Some(Ok(_))) {
            return Err(SourceError::NotFound);
        }
        state.issue_writes.push(IssueWrite::Commented {
            id: id.clone(),
            body: body.to_owned(),
        });
        if let Some(Ok(read)) = state.issues.get_mut(&id) {
            read.comments.push(IssueComment {
                id: format!("comment-{}", read.comments.len() + 1),
                author: None,
                body: body.to_owned(),
                created_at: "2026-12-01T12:00:00Z".into(),
                url: None,
                reactions: None,
            });
            read.summary.comment_count += 1;
        }
        Ok(())
    }

    async fn set_issue_state(
        &self,
        _cwd: &Path,
        target: &IssueTarget,
        new_state: &IssueState,
    ) -> Result<(), SourceError> {
        let id = target.id();
        let mut state = self.state();
        if !matches!(state.issues.get(&id), Some(Ok(_))) {
            return Err(SourceError::NotFound);
        }
        state.issue_writes.push(IssueWrite::StateSet {
            id: id.clone(),
            state: new_state.clone(),
        });
        if let Some(Ok(read)) = state.issues.get_mut(&id) {
            read.summary.state = new_state.clone();
        }
        Ok(())
    }

    async fn availability(&self, _host: &str) -> Availability {
        self.state()
            .availability
            .clone()
            .unwrap_or(Availability::Ready)
    }
}

fn parse_number(url: &str) -> u64 {
    url.rsplit('/')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1)
}

/// A summary with sensible defaults, for tests.
pub fn summary(number: u64, state: PullRequestState) -> PullRequestSummary {
    PullRequestSummary {
        url: format!("https://github.com/acme/app/pull/{number}"),
        state,
        title: format!("PR {number}"),
        head_branch: format!("feature-{number}"),
        base_branch: "main".into(),
        is_draft: false,
        created_at: "2026-11-27T20:00:00Z".into(),
        updated_at: "2026-11-27T22:00:00Z".into(),
        closed_at: (state != PullRequestState::Open).then(|| "2026-11-27T22:00:00Z".into()),
        merged_at: (state == PullRequestState::Merged).then(|| "2026-11-27T22:00:00Z".into()),
        author: None,
        additions: Some(10),
        deletions: Some(2),
        changed_files: Some(3),
        review_decision: None,
        checks_state: None,
        mergeability: Mergeability::Mergeable,
    }
}

/// Details with sensible defaults and no checks, for tests.
pub fn facts(number: u64, state: PullRequestState) -> PullRequestFacts {
    let summary = summary(number, state);
    PullRequestFacts {
        title: summary.title,
        body: format!("Body of PR {number}"),
        url: summary.url,
        author: None,
        state,
        is_draft: false,
        mergeability: summary.mergeability,
        additions: 10,
        deletions: 2,
        changed_files: 3,
        head_branch: summary.head_branch,
        head_repository_name_with_owner: Some("acme/app".into()),
        head_sha: Some("c875dd69e1387455a0b0d1d6856a862995536bc1".into()),
        base_branch: summary.base_branch,
        created_at: summary.created_at,
        updated_at: summary.updated_at,
        merged_at: summary.merged_at,
        merge_commit_sha: None,
        merged_by: None,
        closed_at: summary.closed_at,
        reviewers: vec![],
        labels: vec![],
        checks: vec![],
        viewer: Some("octo".into()),
        base_comparison: None,
        behind_by: None,
        auto_merge_enabled: Some(false),
        auto_merge_method: None,
        merge_queue_removal: None,
        maintainer_can_modify: Some(true),
    }
}

/// A conversation nobody has said anything in, for tests.
pub fn activity(state: PullRequestState) -> ActivityRead {
    ActivityRead {
        state,
        activity: PullRequestActivity {
            author: None,
            reviewers: Some(vec![]),
            comments: vec![],
            comment_count: 0,
            comments_truncated: false,
            review_threads_truncated: Some(false),
            review_threads: vec![],
            commits: vec![],
        },
    }
}

/// An issue read with sensible defaults, for tests.
pub fn issue_read(host: &str, scope: &str, key: &str, title: &str, state: IssueState) -> IssueRead {
    IssueRead {
        summary: IssueSummary {
            tracker: "github".into(),
            host: host.into(),
            scope: scope.into(),
            key: key.into(),
            display_key: format!("#{key}"),
            title: title.into(),
            url: format!("https://{host}/{scope}/issues/{key}"),
            author: None,
            closed_at: (!state.is_open()).then(|| "2026-11-27T22:00:00Z".into()),
            state,
            created_at: "2026-11-27T20:00:00Z".into(),
            updated_at: "2026-11-27T22:00:00Z".into(),
            assignees: vec![],
            labels: vec![],
            comment_count: 0,
        },
        body: format!("Body of {title}"),
        comments: vec![],
    }
}
