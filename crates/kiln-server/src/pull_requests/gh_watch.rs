//! What a pull request watch reads through `gh`: one GraphQL query (`gh api graphql`) for the
//! pull request's state, head, mergeability, merge queue removals, every check on the head with
//! its required flag, its comments, reviews and review-thread comments, and the viewer.
//!
//! T3 reads the same fields over its own GraphQL client (`pullRequestReads.graphql.ts`); the
//! mapping follows `gitHubPullRequestJson.ts`. Not read here: workflow runs awaiting approval
//! that have no check yet (T3 asks the Actions REST API), so those show only once GitHub lists a
//! check for them.

use std::path::Path;

use kiln_domain::pull_request_watch::{
    Check as WatchCheck, CheckStatus as WatchStatus, MergeQueueRemoval, Remark, WatchRead,
};
use kiln_protocol::orchestration::{Mergeability, PullRequestKey, PullRequestState};
use serde::Deserialize;

use super::gh::{Check, CheckStatus, GhCli, newest_checks};
use super::source::{SourceError, WatchDetail};

const QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){viewer{login}repository(owner:$owner,name:$name){pullRequest(number:$number){url state baseRefName headRefOid mergeable mergeCommit{oid}mergedBy{login}author{login}mergeQueueRemovals:timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename...on RemovedFromMergeQueueEvent{id createdAt reason}}}commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){pageInfo{hasNextPage}nodes{__typename...on CheckRun{name status conclusion detailsUrl isRequired(pullRequestNumber:$number)startedAt completedAt checkSuite{workflowRun{workflow{name}}}}...on StatusContext{context state targetUrl isRequired(pullRequestNumber:$number)createdAt}}}}}}}comments(last:100){totalCount nodes{id author{login}body createdAt lastEditedAt url isMinimized}}reviews(last:100){totalCount nodes{id author{login}body state submittedAt lastEditedAt url isMinimized}}reviewThreads(last:100){totalCount nodes{path comments(last:100){totalCount nodes{id author{login}body createdAt lastEditedAt url isMinimized}}}}}}}";

impl GhCli {
    pub(super) async fn read_for_watch(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<WatchDetail, SourceError> {
        let key = key.normalized();
        let (owner, name) = key
            .repository
            .split_once('/')
            .ok_or(SourceError::NotFound)?;
        let query = format!("query={QUERY}");
        let owner = format!("owner={owner}");
        let name = format!("name={name}");
        let number = format!("number={}", key.number);
        let mut args = vec!["api"];
        if key.host != "github.com" {
            args.extend(["--hostname", key.host.as_str()]);
        }
        args.extend([
            "graphql", "-f", &query, "-F", &owner, "-F", &name, "-F", &number,
        ]);
        parse_watch(&self.run(cwd, &args).await?)
    }
}

#[derive(Deserialize)]
struct Response {
    data: Option<Data>,
}

#[derive(Deserialize)]
struct Data {
    viewer: Option<Login>,
    repository: Option<Repository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    pull_request: Option<PullRequest>,
}

#[derive(Deserialize)]
struct Login {
    login: Option<String>,
}

#[derive(Deserialize)]
struct Nodes<T> {
    #[serde(default = "Vec::new")]
    nodes: Vec<Option<T>>,
}

impl<T> Nodes<T> {
    fn iter(&self) -> impl Iterator<Item = &T> {
        self.nodes.iter().flatten()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    state: String,
    base_ref_name: String,
    head_ref_oid: Option<String>,
    mergeable: Option<String>,
    merge_commit: Option<Oid>,
    merged_by: Option<Login>,
    author: Option<Login>,
    merge_queue_removals: Option<Nodes<Removal>>,
    commits: Option<Nodes<CommitNode>>,
    comments: Option<Nodes<Comment>>,
    reviews: Option<Nodes<Review>>,
    review_threads: Option<Nodes<ReviewThread>>,
}

#[derive(Deserialize)]
struct Oid {
    oid: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Removal {
    id: Option<String>,
    created_at: Option<String>,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: Commit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize)]
struct Rollup {
    contexts: Nodes<Check>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    id: String,
    author: Option<Login>,
    #[serde(default)]
    body: String,
    created_at: String,
    last_edited_at: Option<String>,
    url: Option<String>,
    #[serde(default)]
    is_minimized: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Review {
    id: String,
    author: Option<Login>,
    #[serde(default)]
    body: String,
    state: Option<String>,
    submitted_at: Option<String>,
    last_edited_at: Option<String>,
    url: Option<String>,
    #[serde(default)]
    is_minimized: bool,
}

#[derive(Deserialize)]
struct ReviewThread {
    path: Option<String>,
    comments: Option<Nodes<Comment>>,
}

fn login(actor: &Option<Login>) -> Option<String> {
    actor
        .as_ref()
        .and_then(|a| a.login.clone())
        .filter(|l| !l.is_empty())
}

fn trimmed(text: &Option<String>) -> Option<String> {
    text.as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

fn watch_status(status: CheckStatus) -> WatchStatus {
    match status {
        CheckStatus::Pending => WatchStatus::Pending,
        CheckStatus::Success => WatchStatus::Success,
        CheckStatus::ActionRequired => WatchStatus::ActionRequired,
        CheckStatus::Failure => WatchStatus::Failure,
        CheckStatus::Cancelled => WatchStatus::Cancelled,
        CheckStatus::Skipped => WatchStatus::Skipped,
        CheckStatus::Neutral => WatchStatus::Neutral,
    }
}

/// A review's verdict counts even without text (`isReviewVerdict`).
pub(super) fn is_verdict(state: Option<&str>) -> bool {
    matches!(
        state.map(str::to_uppercase).as_deref(),
        Some("APPROVED" | "CHANGES_REQUESTED" | "DISMISSED")
    )
}

fn remark(comment: &Comment, path: Option<String>) -> Option<Remark> {
    // Hidden remarks were marked spam, off-topic or outdated: not for agents.
    (!comment.is_minimized).then(|| Remark {
        id: comment.id.clone(),
        author: login(&comment.author),
        body: comment.body.clone(),
        created_at: comment.created_at.clone(),
        edited_at: comment.last_edited_at.clone(),
        url: trimmed(&comment.url),
        path,
        review_state: None,
    })
}

/// The GraphQL answer as what a watch reads.
pub fn parse_watch(output: &str) -> Result<WatchDetail, SourceError> {
    let response: Response = serde_json::from_str(output)
        .map_err(|error| SourceError::Failed(format!("unreadable pull request: {error}")))?;
    let data = response.data.ok_or(SourceError::NotFound)?;
    let pr = data
        .repository
        .and_then(|r| r.pull_request)
        .ok_or(SourceError::NotFound)?;
    let state = match pr.state.trim().to_uppercase().as_str() {
        "OPEN" => PullRequestState::Open,
        "CLOSED" => PullRequestState::Closed,
        "MERGED" => PullRequestState::Merged,
        other => {
            return Err(SourceError::Failed(format!(
                "unknown pull request state {other}"
            )));
        }
    };
    let contexts: Vec<Check> = pr
        .commits
        .map(|commits| {
            commits
                .nodes
                .into_iter()
                .flatten()
                .flat_map(|node| {
                    node.commit
                        .status_check_rollup
                        .map(|rollup| rollup.contexts.nodes.into_iter().flatten().collect())
                        .unwrap_or_else(Vec::new)
                })
                .collect()
        })
        .unwrap_or_default();
    let checks: Vec<WatchCheck> = newest_checks(&contexts)
        .into_iter()
        .filter_map(|check| {
            Some(WatchCheck {
                name: check.label()?.to_owned(),
                status: watch_status(check.status()),
                url: trimmed(&check.details_url).or_else(|| trimmed(&check.target_url)),
                required: check.is_required,
                placeholder: false,
            })
        })
        .collect();
    let removal = pr
        .merge_queue_removals
        .as_ref()
        .and_then(|removals| removals.iter().filter(|r| r.id.is_some()).last())
        .map(|removal| MergeQueueRemoval {
            id: removal.id.clone().unwrap_or_default(),
            removed_at: removal.created_at.clone().unwrap_or_default(),
            reason: trimmed(&removal.reason),
        });

    let mut remarks: Vec<Remark> = vec![];
    if let Some(comments) = &pr.comments {
        remarks.extend(comments.iter().filter_map(|c| remark(c, None)));
    }
    if let Some(reviews) = &pr.reviews {
        // Bodiless COMMENTED reviews only hold line comments, read with their threads.
        remarks.extend(reviews.iter().filter_map(|review| {
            let submitted_at = trimmed(&review.submitted_at)?;
            if review.is_minimized
                || (review.body.trim().is_empty() && !is_verdict(review.state.as_deref()))
            {
                return None;
            }
            Some(Remark {
                id: review.id.clone(),
                author: login(&review.author),
                body: review.body.clone(),
                created_at: submitted_at,
                edited_at: review.last_edited_at.clone(),
                url: trimmed(&review.url),
                path: None,
                review_state: trimmed(&review.state),
            })
        }));
    }
    if let Some(threads) = &pr.review_threads {
        for thread in threads.iter() {
            let path = trimmed(&thread.path);
            if let Some(comments) = &thread.comments {
                remarks.extend(comments.iter().filter_map(|c| remark(c, path.clone())));
            }
        }
    }
    remarks.sort_by(|a, b| a.created_at.cmp(&b.created_at));

    Ok(WatchDetail {
        state,
        base_branch: pr.base_ref_name,
        merge_commit_sha: pr.merge_commit.and_then(|c| c.oid),
        merged_by: login(&pr.merged_by),
        read: WatchRead {
            // GitHub lists every check a head runs, so a long silence means none will come.
            checks_always_report: true,
            head_sha: pr.head_ref_oid.filter(|sha| !sha.is_empty()),
            checks,
            mergeability: match pr.mergeable.as_deref().map(str::to_uppercase).as_deref() {
                Some("MERGEABLE") => Mergeability::Mergeable,
                Some("CONFLICTING") => Mergeability::Conflicting,
                _ => Mergeability::Unknown,
            },
            viewer: data.viewer.as_ref().and_then(|v| v.login.clone()),
            author: login(&pr.author),
            // GitHub has no rebase-required answer (GitLab does).
            rebase_required: None,
            merge_queue_removal: removal,
        },
        remarks: Some(remarks),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_real_answer_becomes_what_the_watch_reads() {
        let detail = parse_watch(include_str!("fixtures/watch-read.json")).unwrap();
        assert_eq!(detail.state, PullRequestState::Open);
        assert_eq!(detail.base_branch, "main");
        let read = &detail.read;
        assert_eq!(
            read.head_sha.as_deref(),
            Some("c875dd69e1387455a0b0d1d6856a862995536bc1")
        );
        assert_eq!(read.mergeability, Mergeability::Conflicting);
        assert_eq!(read.viewer.as_deref(), Some("octo"));
        let checks: Vec<(&str, WatchStatus, Option<bool>)> = read
            .checks
            .iter()
            .map(|c| (c.name.as_str(), c.status, c.required))
            .collect();
        // The re-run's newest Linux result replaces the older failure.
        assert_eq!(
            checks,
            vec![
                ("Linux", WatchStatus::Success, Some(true)),
                ("Linux packages", WatchStatus::Skipped, Some(false)),
                ("macOS", WatchStatus::Skipped, Some(false)),
                ("ci/deploy", WatchStatus::Pending, Some(false)),
                ("Approve me", WatchStatus::ActionRequired, Some(false)),
            ]
        );
        assert_eq!(
            read.checks[0].url.as_deref(),
            Some("https://github.com/acme/app/actions/runs/49766415743/job/153313879228")
        );
        assert_eq!(
            read.checks[3].url.as_deref(),
            Some("https://deploy.example/5")
        );
        assert_eq!(
            read.merge_queue_removal,
            Some(MergeQueueRemoval {
                id: "RFMQE_1".into(),
                removed_at: "2026-12-16T11:00:00Z".into(),
                reason: Some("Merge conflict".into()),
            })
        );
        let remarks = detail.remarks.unwrap();
        let ids: Vec<&str> = remarks.iter().map(|r| r.id.as_str()).collect();
        // Hidden comments, bodiless COMMENTED reviews and unsubmitted reviews are left out.
        assert_eq!(ids, vec!["IC_1", "PRR_1", "PRRC_1"]);
        assert_eq!(
            remarks[1].review_state.as_deref(),
            Some("CHANGES_REQUESTED")
        );
        assert_eq!(remarks[2].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(
            remarks[2].edited_at.as_deref(),
            Some("2026-12-16T10:40:00Z")
        );
    }

    #[test]
    fn a_merged_answer_names_its_merge() {
        let output = include_str!("fixtures/watch-read.json")
            .replace("\"state\": \"OPEN\"", "\"state\": \"MERGED\"")
            .replace(
                "\"mergeCommit\": null",
                "\"mergeCommit\": {\"oid\": \"e3882a0e1288\"}",
            )
            .replace("\"mergedBy\": null", "\"mergedBy\": {\"login\": \"octo\"}");
        let detail = parse_watch(&output).unwrap();
        assert_eq!(detail.state, PullRequestState::Merged);
        assert_eq!(detail.merge_commit_sha.as_deref(), Some("e3882a0e1288"));
        assert_eq!(detail.merged_by.as_deref(), Some("octo"));
    }

    #[test]
    fn a_missing_pull_request_is_not_found() {
        let output = r#"{"data":{"viewer":{"login":"octo"},"repository":{"pullRequest":null}}}"#;
        assert_eq!(parse_watch(output), Err(SourceError::NotFound));
    }
}
