//! [`SourceControl`] through the GitHub CLI.
//!
//! T3 reads GitHub with its own HTTP client, using a token it gets from `gh auth token`
//! (`GitHubCredentials.ts`). Here `gh` makes the request itself (`gh pr view <url> --json …`,
//! `gh pr list --head <branch> --json …`), which yields the same fields. Every run shares one
//! concurrency limit (T3's `GH_PROCESS_CONCURRENCY`, 4) and a timeout, never prompts, and never
//! prints a token. A missing `gh`, no login, a missing pull request and a rate limit each come
//! back as their own [`SourceError`] so callers can degrade quietly.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kiln_protocol::orchestration::{
    ChecksState, Mergeability, PullRequestActor, PullRequestKey, PullRequestState, ReviewDecision,
    parse_pull_request_url,
};
use kiln_protocol::pull_request::PullRequestFacts;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;

use super::source::{
    ActivityRead, Availability, BranchPullRequest, CreatedIssue, IssueQuery, IssueRead,
    IssueTarget, NewIssue, NewPullRequest, OpenPullRequest, PullRequestSummary, SourceControl,
    SourceError,
};
use kiln_protocol::issue::{IssueState, IssueSummary};

const CONCURRENCY: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(30);
const VIEW_FIELDS: &str = "number,url,state,title,headRefName,baseRefName,isDraft,createdAt,updatedAt,closedAt,mergedAt,author,additions,deletions,changedFiles,reviewDecision,statusCheckRollup,mergeable,latestReviews";
const LIST_FIELDS: &str = "number,url,state,updatedAt,closedAt,mergedAt";

#[derive(Debug)]
pub struct GhCli {
    program: String,
    limit: Arc<Semaphore>,
}

impl Default for GhCli {
    fn default() -> Self {
        Self::new("gh")
    }
}

impl GhCli {
    pub fn new(program: impl Into<String>) -> Self {
        GhCli {
            program: program.into(),
            limit: Arc::new(Semaphore::new(CONCURRENCY)),
        }
    }

    pub(crate) async fn run(&self, cwd: &Path, args: &[&str]) -> Result<String, SourceError> {
        self.run_for_output(cwd, args).await?.into_result()
    }

    /// Runs `gh` and returns what it printed, also when it says it failed.
    pub(super) async fn run_for_output(
        &self,
        cwd: &Path,
        args: &[&str],
    ) -> Result<Output, SourceError> {
        let _permit = self.limit.acquire().await.expect("never closed");
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .current_dir(cwd)
            // Never prompt, never page, never print a token into a debug log.
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_PAGER", "cat")
            .env("NO_COLOR", "1")
            .env("GH_DEBUG", "")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            // A missing folder fails the same way as a missing program.
            if error.kind() == std::io::ErrorKind::NotFound && cwd.is_dir() {
                SourceError::CliMissing
            } else {
                SourceError::Failed(format!("could not run {}: {error}", self.program))
            }
        })?;
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let finished = tokio::time::timeout(TIMEOUT, async {
            let (mut out, mut err) = (String::new(), String::new());
            let (read_out, read_err) = tokio::join!(
                stdout.read_to_string(&mut out),
                stderr.read_to_string(&mut err)
            );
            read_out.and(read_err).map_err(|e| e.to_string())?;
            let status = child.wait().await.map_err(|e| e.to_string())?;
            Ok::<_, String>((status, out, err))
        })
        .await;
        match finished {
            Err(_) => Err(SourceError::Failed(format!(
                "the GitHub CLI did not answer within {} seconds",
                TIMEOUT.as_secs()
            ))),
            Ok(Err(error)) => Err(SourceError::Failed(error)),
            Ok(Ok((status, stdout, stderr))) => Ok(Output {
                success: status.success(),
                stdout,
                stderr,
            }),
        }
    }
}

/// What a finished `gh` run printed.
pub(super) struct Output {
    pub(super) success: bool,
    pub(super) stdout: String,
    stderr: String,
}

impl Output {
    /// What it printed, or why it failed.
    pub(super) fn into_result(self) -> Result<String, SourceError> {
        if self.success {
            Ok(self.stdout)
        } else {
            Err(classify_failure(&self.stderr))
        }
    }
}

/// What a failed `gh` run's message says went wrong.
pub fn classify_failure(stderr: &str) -> SourceError {
    let text = stderr.trim();
    let lower = text.to_lowercase();
    if lower.contains(
        "none of the git remotes configured for this repository point to a known github host",
    ) || lower.contains("no git remotes found")
    {
        return SourceError::UnknownProvider;
    }
    if lower.contains("rate limit") || lower.contains("abuse detection") {
        return SourceError::RateLimited { retry_at: None };
    }
    if lower.contains("gh auth login")
        || lower.contains("not logged in")
        || lower.contains("http 401")
        || lower.contains("bad credentials")
        || lower.contains("authentication")
    {
        return SourceError::NotSignedIn {
            host: host_in(text).unwrap_or_else(|| "github.com".into()),
        };
    }
    if lower.contains("could not resolve to a pullrequest")
        || lower.contains("could not resolve to a repository")
        || lower.contains("http 404")
        || lower.contains("not found")
        || lower.contains("no pull requests found")
    {
        return SourceError::NotFound;
    }
    SourceError::Failed(
        text.lines()
            .next()
            .unwrap_or("gh failed")
            .trim_end()
            .to_owned(),
    )
}

fn host_in(text: &str) -> Option<String> {
    let after = text.split("--hostname ").nth(1)?;
    after
        .split(|c: char| c.is_whitespace() || c == '`' || c == '\'' || c == '"')
        .next()
        .filter(|host| !host.is_empty())
        .map(str::to_lowercase)
}

#[async_trait]
impl SourceControl for GhCli {
    async fn summary(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
        url: &str,
    ) -> Result<PullRequestSummary, SourceError> {
        let output = self
            .run(cwd, &["pr", "view", url, "--json", VIEW_FIELDS])
            .await?;
        let summary = parse_view(&output)?;
        // The URL names the pull request it asked for; a host that redirected somewhere else
        // would be a different one.
        match parse_pull_request_url(&summary.url) {
            Some(found) if found.same_as(key) => Ok(summary),
            _ => Err(SourceError::NotFound),
        }
    }

    async fn watch_detail(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
        _url: &str,
    ) -> Result<super::source::WatchDetail, SourceError> {
        self.read_for_watch(cwd, key).await
    }

    async fn pull_request_facts(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<PullRequestFacts, SourceError> {
        self.read_facts(cwd, key).await
    }

    async fn pull_request_activity(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<ActivityRead, SourceError> {
        self.read_activity(cwd, key).await
    }

    async fn branch_pull_request(
        &self,
        cwd: &Path,
        branch: &str,
    ) -> Result<Option<BranchPullRequest>, SourceError> {
        let output = self
            .run(
                cwd,
                &[
                    "pr",
                    "list",
                    "--head",
                    branch,
                    "--state",
                    "all",
                    "--limit",
                    "30",
                    "--json",
                    LIST_FIELDS,
                ],
            )
            .await?;
        parse_list(&output)
    }

    async fn open_pull_request(
        &self,
        cwd: &Path,
        branch: &str,
    ) -> Result<Option<OpenPullRequest>, SourceError> {
        let output = self
            .run(
                cwd,
                &[
                    "pr",
                    "list",
                    "--head",
                    branch,
                    "--state",
                    "open",
                    "--limit",
                    "1",
                    "--json",
                    "number,url,title,baseRefName,headRefName",
                ],
            )
            .await?;
        parse_open(&output)
    }

    async fn create_pull_request(
        &self,
        cwd: &Path,
        request: &NewPullRequest,
    ) -> Result<String, SourceError> {
        // The body goes through a file, so no argument carries user text past the shell's limits.
        let body = tempfile::NamedTempFile::new().map_err(|e| {
            SourceError::Failed(format!("could not write the pull request body: {e}"))
        })?;
        std::fs::write(body.path(), &request.body).map_err(|e| {
            SourceError::Failed(format!("could not write the pull request body: {e}"))
        })?;
        let body_path = body.path().display().to_string();
        let mut args = vec![
            "pr",
            "create",
            "--base",
            &request.base_branch,
            "--head",
            &request.head_branch,
            "--title",
            &request.title,
            "--body-file",
            &body_path,
        ];
        if request.draft {
            args.push("--draft");
        }
        let output = self.run(cwd, &args).await?;
        // `gh pr create` prints the new pull request's URL, last.
        output
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| parse_pull_request_url(l).is_some())
            .map(str::to_owned)
            .ok_or_else(|| {
                SourceError::Failed("the GitHub CLI did not say where the pull request is".into())
            })
    }

    async fn issue(&self, cwd: &Path, target: &IssueTarget) -> Result<IssueRead, SourceError> {
        self.read_issue(cwd, target).await
    }

    async fn issues(
        &self,
        cwd: &Path,
        host: &str,
        scope: &str,
        query: &IssueQuery,
    ) -> Result<Vec<IssueSummary>, SourceError> {
        self.list_issues(cwd, host, scope, query).await
    }

    async fn create_issue(
        &self,
        cwd: &Path,
        host: &str,
        scope: &str,
        issue: &NewIssue,
    ) -> Result<CreatedIssue, SourceError> {
        self.file_issue(cwd, host, scope, issue).await
    }

    async fn comment_on_issue(
        &self,
        cwd: &Path,
        target: &IssueTarget,
        body: &str,
    ) -> Result<(), SourceError> {
        self.comment(cwd, target, body).await
    }

    async fn set_issue_state(
        &self,
        cwd: &Path,
        target: &IssueTarget,
        state: &IssueState,
    ) -> Result<(), SourceError> {
        self.move_issue(cwd, target, state).await
    }

    async fn availability(&self, host: &str) -> Availability {
        let cwd = std::env::temp_dir();
        if let Err(SourceError::CliMissing) = self.run(&cwd, &["--version"]).await {
            return Availability::CliMissing;
        }
        match self
            .run(
                &cwd,
                &["auth", "status", "--hostname", host, "--json", "hosts"],
            )
            .await
        {
            Ok(output) => parse_auth(&output, host),
            Err(SourceError::NotSignedIn { .. } | SourceError::NotFound) => Availability::SignedOut,
            Err(_) => Availability::Unknown,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenEntry {
    number: u64,
    url: String,
    title: String,
    base_ref_name: String,
    head_ref_name: String,
}

/// `gh pr list --state open --json …`: the first entry.
pub fn parse_open(output: &str) -> Result<Option<OpenPullRequest>, SourceError> {
    let entries: Vec<OpenEntry> = serde_json::from_str(output)
        .map_err(|e| SourceError::Failed(format!("unreadable pull request list: {e}")))?;
    Ok(entries.into_iter().next().map(|e| OpenPullRequest {
        number: e.number,
        url: e.url,
        title: e.title,
        base_branch: e.base_ref_name,
        head_branch: e.head_ref_name,
    }))
}

/// `gh auth status --json hosts`: ready when some account on the host is active and working.
pub fn parse_auth(output: &str, host: &str) -> Availability {
    let Ok(value) = serde_json::from_str::<Value>(output) else {
        return Availability::Unknown;
    };
    let accounts = value["hosts"][host].as_array().cloned().unwrap_or_default();
    if accounts
        .iter()
        .any(|account| account["state"] == "success" && account["active"] != false)
    {
        Availability::Ready
    } else {
        Availability::SignedOut
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ViewActor {
    login: Option<String>,
    name: Option<String>,
    #[serde(default)]
    is_bot: bool,
    #[serde(default, rename = "is_bot")]
    is_bot_snake: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct View {
    url: String,
    state: String,
    title: String,
    head_ref_name: String,
    base_ref_name: String,
    #[serde(default)]
    is_draft: bool,
    created_at: Option<String>,
    updated_at: String,
    closed_at: Option<String>,
    merged_at: Option<String>,
    author: Option<ViewActor>,
    additions: Option<u64>,
    deletions: Option<u64>,
    changed_files: Option<u64>,
    review_decision: Option<String>,
    #[serde(default)]
    status_check_rollup: Vec<Check>,
    mergeable: Option<String>,
    #[serde(default)]
    latest_reviews: Vec<Review>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Review {
    state: Option<String>,
    #[serde(default)]
    is_minimized: bool,
}

/// A `CheckRun` (`name`, `status`, `conclusion`) or a `StatusContext` (`context`, `state`), as
/// `gh pr view` or GraphQL spells it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Check {
    name: Option<String>,
    context: Option<String>,
    workflow_name: Option<String>,
    pub(super) description: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    state: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
    pub(super) details_url: Option<String>,
    pub(super) target_url: Option<String>,
    pub(super) is_required: Option<bool>,
    /// GraphQL's `checkSuite { workflowRun { workflow { name } } }`.
    check_suite: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CheckStatus {
    Pending,
    Success,
    ActionRequired,
    Failure,
    Cancelled,
    Skipped,
    Neutral,
}

impl Check {
    pub(super) fn status(&self) -> CheckStatus {
        let status = self.status.as_deref().map(|s| s.trim().to_uppercase());
        if status
            .as_deref()
            .is_some_and(|s| !s.is_empty() && s != "COMPLETED")
        {
            return CheckStatus::Pending;
        }
        let outcome = self
            .conclusion
            .as_deref()
            .filter(|c| !c.is_empty())
            .or(self.state.as_deref())
            .map(|s| s.trim().to_uppercase());
        match outcome.as_deref() {
            Some("SUCCESS") => CheckStatus::Success,
            Some("ACTION_REQUIRED") => CheckStatus::ActionRequired,
            Some("FAILURE" | "ERROR" | "TIMED_OUT" | "STARTUP_FAILURE") => CheckStatus::Failure,
            Some("CANCELLED") => CheckStatus::Cancelled,
            Some("SKIPPED") => CheckStatus::Skipped,
            Some("PENDING" | "EXPECTED") => CheckStatus::Pending,
            _ => CheckStatus::Neutral,
        }
    }

    pub(super) fn label(&self) -> Option<&str> {
        self.name
            .as_deref()
            .or(self.context.as_deref())
            .map(str::trim)
            .filter(|n| !n.is_empty())
    }

    /// When it last changed, for picking the newest of a re-run check.
    fn at(&self) -> &str {
        match self.status() {
            // An unfinished run outranks any finished one of the same check.
            CheckStatus::Pending => "9999-12-31T23:59:59Z",
            _ => self
                .completed_at
                .as_deref()
                .filter(|at| !at.starts_with("0001"))
                .or(self.started_at.as_deref())
                .unwrap_or(""),
        }
    }

    /// GraphQL's `checkSuite { workflowRun { event runNumber workflow { id } } }`: the workflow
    /// and event it runs for, and which run it is.
    pub(super) fn run(&self) -> Option<(&str, &str, u64)> {
        let run = self.check_suite.as_ref()?.get("workflowRun")?;
        Some((
            run.pointer("/workflow/id")?.as_str()?,
            run.get("event")?.as_str()?,
            run.get("runNumber")?.as_u64()?,
        ))
    }

    pub(super) fn workflow(&self) -> &str {
        self.workflow_name
            .as_deref()
            .or_else(|| {
                self.check_suite
                    .as_ref()?
                    .pointer("/workflowRun/workflow/name")?
                    .as_str()
            })
            .unwrap_or("")
    }
}

/// Re-runs repeat a check, so only the newest of each workflow + name counts (`dedupeChecks`).
pub(super) fn newest_checks<'a>(checks: impl IntoIterator<Item = &'a Check>) -> Vec<&'a Check> {
    let mut newest: Vec<(&str, &str, &Check)> = vec![];
    for check in checks {
        let Some(name) = check.label() else { continue };
        let workflow = check.workflow();
        match newest
            .iter_mut()
            .find(|(w, n, _)| *w == workflow && *n == name)
        {
            Some(kept) if check.at() >= kept.2.at() => kept.2 = check,
            Some(_) => {}
            None => newest.push((workflow, name, check)),
        }
    }
    newest.into_iter().map(|(_, _, check)| check).collect()
}

/// `rollupCheckStatuses`: one state for a pull request's checks.
fn rollup(checks: &[Check]) -> Option<ChecksState> {
    let statuses: Vec<CheckStatus> = newest_checks(checks).iter().map(|c| c.status()).collect();
    if statuses.is_empty() {
        return None;
    }
    if statuses
        .iter()
        .any(|s| matches!(s, CheckStatus::Failure | CheckStatus::Cancelled))
    {
        return Some(ChecksState::Failing);
    }
    if statuses
        .iter()
        .any(|s| matches!(s, CheckStatus::Pending | CheckStatus::ActionRequired))
    {
        return Some(ChecksState::Pending);
    }
    statuses
        .contains(&CheckStatus::Success)
        .then_some(ChecksState::Passing)
}

pub(super) fn state_of(text: &str) -> Option<PullRequestState> {
    match text.trim().to_uppercase().as_str() {
        "OPEN" => Some(PullRequestState::Open),
        "CLOSED" => Some(PullRequestState::Closed),
        "MERGED" => Some(PullRequestState::Merged),
        _ => None,
    }
}

fn review_decision(summarized: Option<&str>, reviews: &[Review]) -> Option<ReviewDecision> {
    let summary = match summarized.map(|s| s.trim().to_uppercase()).as_deref() {
        Some("APPROVED") => Some(ReviewDecision::Approved),
        Some("CHANGES_REQUESTED") => Some(ReviewDecision::ChangesRequested),
        Some("REVIEW_REQUIRED") => Some(ReviewDecision::ReviewRequired),
        _ => None,
    };
    if matches!(
        summary,
        Some(ReviewDecision::Approved | ReviewDecision::ChangesRequested)
    ) {
        return summary;
    }
    // GitHub's summary can lag bot approvals; the latest reviews fill the gap.
    let states: Vec<String> = reviews
        .iter()
        .filter(|r| !r.is_minimized)
        .map(|r| r.state.as_deref().unwrap_or("").trim().to_uppercase())
        .collect();
    if states.iter().any(|s| s == "CHANGES_REQUESTED") {
        return Some(ReviewDecision::ChangesRequested);
    }
    if summary.is_none() && states.iter().any(|s| s == "APPROVED") {
        return Some(ReviewDecision::Approved);
    }
    summary
}

/// `gh pr view --json …` as a summary.
pub fn parse_view(output: &str) -> Result<PullRequestSummary, SourceError> {
    let view: View = serde_json::from_str(output)
        .map_err(|error| SourceError::Failed(format!("unreadable pull request: {error}")))?;
    let state = state_of(&view.state)
        .ok_or_else(|| SourceError::Failed(format!("unknown pull request state {}", view.state)))?;
    let author = view.author.and_then(|a| {
        let bot = a.is_bot || a.is_bot_snake;
        a.login
            .filter(|l| !l.is_empty())
            .map(|login| PullRequestActor {
                is_bot: bot.then_some(true),
                name: a.name.filter(|n| !n.is_empty()),
                avatar_url: None,
                login,
            })
    });
    Ok(PullRequestSummary {
        url: view.url,
        state,
        title: view.title,
        head_branch: view.head_ref_name,
        base_branch: view.base_ref_name,
        is_draft: view.is_draft,
        created_at: view.created_at.unwrap_or_else(|| view.updated_at.clone()),
        updated_at: view.updated_at,
        closed_at: view.closed_at.filter(|at| !at.is_empty()),
        merged_at: view.merged_at.filter(|at| !at.is_empty()),
        author,
        additions: view.additions,
        deletions: view.deletions,
        changed_files: view.changed_files,
        review_decision: review_decision(view.review_decision.as_deref(), &view.latest_reviews),
        checks_state: rollup(&view.status_check_rollup),
        mergeability: match view.mergeable.as_deref().map(str::to_uppercase).as_deref() {
            Some("MERGEABLE") => Mergeability::Mergeable,
            Some("CONFLICTING") => Mergeability::Conflicting,
            _ => Mergeability::Unknown,
        },
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListEntry {
    number: u64,
    url: String,
    state: String,
    updated_at: String,
    closed_at: Option<String>,
    merged_at: Option<String>,
}

/// `gh pr list --head … --json …` as the branch's pull request: the open one, else the most
/// recently updated.
pub fn parse_list(output: &str) -> Result<Option<BranchPullRequest>, SourceError> {
    let entries: Vec<ListEntry> = serde_json::from_str(output)
        .map_err(|error| SourceError::Failed(format!("unreadable pull request list: {error}")))?;
    let mut found: Vec<BranchPullRequest> = entries
        .into_iter()
        .filter_map(|entry| {
            Some(BranchPullRequest {
                number: entry.number,
                url: entry.url,
                state: state_of(&entry.state)?,
                updated_at: entry.updated_at,
                closed_at: entry.closed_at.filter(|at| !at.is_empty()),
                merged_at: entry.merged_at.filter(|at| !at.is_empty()),
            })
        })
        .collect();
    // Open first, then newest update; ISO timestamps order as text.
    found.sort_by(|a, b| {
        let open = |p: &BranchPullRequest| p.state == PullRequestState::Open;
        open(b)
            .cmp(&open(a))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    Ok(found.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real `gh pr view` answer, trimmed (cli/cli#15005, closed unmerged).
    const VIEW: &str = r#"{
      "additions": 51, "author": {"id": "U_1", "is_bot": false, "login": "someone", "name": "Some One"},
      "baseRefName": "trunk", "changedFiles": 2, "closedAt": "2026-11-10T04:11:48Z", "deletions": 0,
      "headRefName": "feature", "isDraft": false,
      "latestReviews": [{"author": {"login": "bot"}, "state": "COMMENTED"}],
      "mergeable": "MERGEABLE", "mergedAt": null, "number": 15005, "reviewDecision": "REVIEW_REQUIRED",
      "state": "CLOSED",
      "statusCheckRollup": [
        {"__typename": "CheckRun", "completedAt": "2026-11-10T03:25:17Z", "conclusion": "SUCCESS",
         "name": "label", "startedAt": "2026-11-10T03:25:13Z", "status": "COMPLETED", "workflowName": "Triage"},
        {"__typename": "CheckRun", "completedAt": "2026-11-10T03:25:10Z", "conclusion": "SKIPPED",
         "name": "close", "startedAt": "2026-11-10T03:25:10Z", "status": "COMPLETED", "workflowName": "Triage"}
      ],
      "title": "fix: nil values", "updatedAt": "2026-11-10T04:11:48Z",
      "url": "https://github.com/cli/cli/pull/15005"
    }"#;

    #[test]
    fn a_real_view_becomes_a_summary() {
        let summary = parse_view(VIEW).unwrap();
        assert_eq!(summary.state, PullRequestState::Closed);
        assert_eq!(summary.title, "fix: nil values");
        assert_eq!(summary.head_branch, "feature");
        assert_eq!(summary.base_branch, "trunk");
        assert_eq!(summary.closed_at.as_deref(), Some("2026-11-10T04:11:48Z"));
        assert_eq!(summary.merged_at, None);
        assert_eq!(
            summary.review_decision,
            Some(ReviewDecision::ReviewRequired)
        );
        assert_eq!(summary.checks_state, Some(ChecksState::Passing));
        assert_eq!(summary.mergeability, Mergeability::Mergeable);
        let author = summary.author.unwrap();
        assert_eq!(
            (author.login.as_str(), author.name.as_deref()),
            ("someone", Some("Some One"))
        );
        assert_eq!(author.is_bot, None);
        assert_eq!(summary.additions, Some(51));
    }

    fn check(name: &str, status: &str, conclusion: &str, at: &str) -> Check {
        Check {
            name: Some(name.into()),
            context: None,
            workflow_name: Some("CI".into()),
            description: None,
            status: Some(status.into()),
            conclusion: Some(conclusion.into()),
            state: None,
            started_at: Some(at.into()),
            completed_at: Some(at.into()),
            details_url: None,
            target_url: None,
            is_required: None,
            check_suite: None,
        }
    }

    #[test]
    fn checks_roll_up_the_way_t3_does() {
        assert_eq!(rollup(&[]), None);
        // Skipped and neutral checks alone say nothing.
        assert_eq!(rollup(&[check("a", "COMPLETED", "SKIPPED", "t1")]), None);
        assert_eq!(
            rollup(&[
                check("a", "COMPLETED", "SUCCESS", "t1"),
                check("b", "COMPLETED", "NEUTRAL", "t1")
            ]),
            Some(ChecksState::Passing)
        );
        assert_eq!(
            rollup(&[
                check("a", "COMPLETED", "SUCCESS", "t1"),
                check("b", "IN_PROGRESS", "", "t1")
            ]),
            Some(ChecksState::Pending)
        );
        // A failure outranks a pending check.
        assert_eq!(
            rollup(&[
                check("a", "COMPLETED", "FAILURE", "t1"),
                check("b", "QUEUED", "", "t1")
            ]),
            Some(ChecksState::Failing)
        );
        assert_eq!(
            rollup(&[check("a", "COMPLETED", "ACTION_REQUIRED", "t1")]),
            Some(ChecksState::Pending)
        );
    }

    #[test]
    fn a_rerun_replaces_the_failure_it_repeats() {
        let rerun = [
            check("test", "COMPLETED", "FAILURE", "2026-01-01T00:00:00Z"),
            check("test", "COMPLETED", "SUCCESS", "2026-01-01T00:10:00Z"),
        ];
        assert_eq!(rollup(&rerun), Some(ChecksState::Passing));
        // A status context carries `context` and `state`.
        let context = Check {
            name: None,
            context: Some("ci/legacy".into()),
            workflow_name: None,
            description: None,
            status: None,
            conclusion: None,
            state: Some("FAILURE".into()),
            started_at: None,
            completed_at: None,
            details_url: None,
            target_url: None,
            is_required: None,
            check_suite: None,
        };
        assert_eq!(rollup(&[context]), Some(ChecksState::Failing));
    }

    #[test]
    fn the_review_decision_falls_back_to_the_latest_reviews() {
        let review = |state: &str| Review {
            state: Some(state.into()),
            is_minimized: false,
        };
        assert_eq!(
            review_decision(Some("APPROVED"), &[]),
            Some(ReviewDecision::Approved)
        );
        assert_eq!(
            review_decision(Some(""), &[review("APPROVED")]),
            Some(ReviewDecision::Approved)
        );
        assert_eq!(
            review_decision(Some("REVIEW_REQUIRED"), &[review("APPROVED")]),
            Some(ReviewDecision::ReviewRequired),
            "a summary that says review is required is not overruled by an approval"
        );
        assert_eq!(
            review_decision(Some("REVIEW_REQUIRED"), &[review("CHANGES_REQUESTED")]),
            Some(ReviewDecision::ChangesRequested)
        );
        let hidden = Review {
            state: Some("CHANGES_REQUESTED".into()),
            is_minimized: true,
        };
        assert_eq!(review_decision(None, &[hidden]), None);
    }

    #[test]
    fn a_branch_resolves_to_its_open_pull_request_else_the_newest() {
        let list = r#"[
          {"number": 1, "url": "https://github.com/a/b/pull/1", "state": "MERGED", "updatedAt": "2026-03-01T00:00:00Z", "closedAt": "2026-03-01T00:00:00Z", "mergedAt": "2026-03-01T00:00:00Z"},
          {"number": 2, "url": "https://github.com/a/b/pull/2", "state": "CLOSED", "updatedAt": "2026-04-01T00:00:00Z", "closedAt": "2026-04-01T00:00:00Z", "mergedAt": null},
          {"number": 3, "url": "https://github.com/a/b/pull/3", "state": "OPEN", "updatedAt": "2026-02-01T00:00:00Z", "closedAt": null, "mergedAt": null}
        ]"#;
        assert_eq!(
            parse_list(list).unwrap().unwrap().number,
            3,
            "open beats newer closed ones"
        );
        let ended = r#"[
          {"number": 1, "url": "https://github.com/a/b/pull/1", "state": "MERGED", "updatedAt": "2026-03-01T00:00:00Z", "closedAt": "2026-03-01T00:00:00Z", "mergedAt": "2026-03-01T00:00:00Z"},
          {"number": 2, "url": "https://github.com/a/b/pull/2", "state": "CLOSED", "updatedAt": "2026-04-01T00:00:00Z", "closedAt": "2026-04-01T00:00:00Z", "mergedAt": null}
        ]"#;
        assert_eq!(parse_list(ended).unwrap().unwrap().number, 2);
        assert_eq!(parse_list("[]").unwrap(), None);
        assert!(matches!(parse_list("nope"), Err(SourceError::Failed(_))));
    }

    #[test]
    fn failures_are_told_apart_by_what_gh_says() {
        let host = |e: SourceError| match e {
            SourceError::NotSignedIn { host } => host,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            classify_failure("To get started with GitHub CLI, please run:  gh auth login"),
            SourceError::NotSignedIn {
                host: "github.com".into()
            }
        );
        assert_eq!(
            host(classify_failure(
                "You are not logged in to any GitHub hosts. To log in, run: gh auth login --hostname ghe.example.com"
            )),
            "ghe.example.com"
        );
        assert_eq!(
            classify_failure(
                "GraphQL: Could not resolve to a PullRequest with the number of 9. (repository.pullRequest)"
            ),
            SourceError::NotFound
        );
        assert_eq!(
            classify_failure("GraphQL: API rate limit already exceeded for user ID 1."),
            SourceError::RateLimited { retry_at: None }
        );
        assert_eq!(
            classify_failure("something odd\nmore"),
            SourceError::Failed("something odd".into())
        );
    }

    #[test]
    fn the_auth_status_says_whether_an_account_is_active_on_the_host() {
        let ready = r#"{"hosts":{"github.com":[{"state":"success","active":true,"login":"me"}]}}"#;
        assert_eq!(parse_auth(ready, "github.com"), Availability::Ready);
        assert_eq!(
            parse_auth(ready, "ghe.example.com"),
            Availability::SignedOut
        );
        let failed = r#"{"hosts":{"github.com":[{"state":"error","active":true}]}}"#;
        assert_eq!(parse_auth(failed, "github.com"), Availability::SignedOut);
        assert_eq!(parse_auth("not json", "github.com"), Availability::Unknown);
    }

    #[tokio::test]
    async fn a_missing_cli_is_reported_as_missing_not_as_a_failure() {
        let gh = GhCli::new("/nonexistent/definitely-not-gh");
        let key = PullRequestKey {
            host: "github.com".into(),
            repository: "a/b".into(),
            number: 1,
        };
        let error = gh
            .summary(&std::env::temp_dir(), &key, "https://github.com/a/b/pull/1")
            .await
            .unwrap_err();
        assert_eq!(error, SourceError::CliMissing);
        assert_eq!(
            gh.availability("github.com").await,
            Availability::CliMissing
        );
    }
}
