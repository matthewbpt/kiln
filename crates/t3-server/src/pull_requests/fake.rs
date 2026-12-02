//! A scripted [`SourceControl`] for tests: no network, no `gh`. Answers what it was told to and
//! records what it was asked.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use t3_protocol::orchestration::{PullRequestKey, PullRequestState};

use super::source::{
    Availability, BranchPullRequest, NewPullRequest, OpenPullRequest, PullRequestSummary,
    SourceControl, SourceError,
};

#[derive(Debug, Default)]
struct State {
    summaries: HashMap<String, Result<PullRequestSummary, SourceError>>,
    branches: HashMap<String, Result<Option<BranchPullRequest>, SourceError>>,
    availability: Option<Availability>,
    summary_calls: Vec<String>,
    branch_calls: Vec<String>,
    open: HashMap<String, OpenPullRequest>,
    /// What creating a pull request answers: a URL, or why it failed.
    create_answer: Option<Result<String, SourceError>>,
    created: Vec<(String, NewPullRequest)>,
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

    /// The `host/repository#number` of every summary read, in order.
    pub fn summary_calls(&self) -> Vec<String> {
        self.state().summary_calls.clone()
    }

    pub fn branch_calls(&self) -> Vec<String> {
        self.state().branch_calls.clone()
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
        mergeability: t3_protocol::orchestration::Mergeability::Mergeable,
    }
}
