//! What clients read of a pull request through `gh`: one GraphQL query for its details and the
//! checks on its head. The query is T3's `PullRequestCore` (`pullRequestReads.graphql`) without
//! what only its write actions need; the mapping follows `gitHubPullRequestJson.ts`.
//!
//! Not read here: workflow runs that have no check yet (T3 asks the Actions REST API for those
//! waiting for approval or not finished), and checks after the first hundred, which a
//! placeholder stands for.

use std::collections::HashMap;
use std::path::Path;

use kiln_protocol::orchestration::{Mergeability, PullRequestActor, PullRequestKey};
use kiln_protocol::pull_request::{
    PullRequestCheck, PullRequestCheckStatus, PullRequestFacts, PullRequestLabel,
    PullRequestMergeQueueRemoval,
};
use serde::Deserialize;

use super::gh::{Check, CheckStatus, GhCli, newest_checks, state_of};
use super::source::SourceError;

const QUERY: &str = "query($owner:String!,$name:String!,$number:Int!,$headRef:String!){viewer{login}repository(owner:$owner,name:$name){pullRequest(number:$number){title url body state isDraft mergeable additions deletions changedFiles createdAt updatedAt mergedAt closedAt mergeCommit{oid}mergedBy{__typename login avatarUrl...on User{name}}headRefName baseRefName headRefOid maintainerCanModify headRepository{nameWithOwner}author{__typename login avatarUrl...on User{name}}autoMergeRequest{mergeMethod}mergeQueueRemovals:timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{...on RemovedFromMergeQueueEvent{id createdAt reason}}}baseRef{compare(headRef:$headRef){behindBy}}reviewRequests(first:100){nodes{requestedReviewer{__typename...on User{login name avatarUrl}...on Bot{login avatarUrl}...on Team{combinedSlug teamName:name teamAvatarUrl:avatarUrl}}}}labels(first:100){nodes{name color description}}commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){pageInfo{hasNextPage}nodes{__typename...on CheckRun{name status conclusion detailsUrl isRequired(pullRequestNumber:$number)startedAt completedAt checkSuite{workflowRun{event runNumber workflow{id name}}}}...on StatusContext{context state targetUrl description isRequired(pullRequestNumber:$number)createdAt}}}}}}}}}}";

/// Parts an older Enterprise server may not know, where an unknown field fails the whole read.
const GITHUB_COM_ONLY: [&str; 2] = [
    "isRequired(pullRequestNumber:$number)",
    "mergeQueueRemovals:timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{...on RemovedFromMergeQueueEvent{id createdAt reason}}}",
];

fn query_for(host: &str) -> String {
    if host == "github.com" {
        return QUERY.to_owned();
    }
    GITHUB_COM_ONLY
        .iter()
        .fold(QUERY.to_owned(), |query, part| query.replace(part, " "))
}

impl GhCli {
    pub(super) async fn read_facts(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<PullRequestFacts, SourceError> {
        let head = format!("headRef=refs/pull/{}/head", key.number);
        let query = query_for(&key.normalized().host);
        parse_facts(&self.query_pull_request(cwd, key, &query, &[&head]).await?)
    }

    /// Runs a GraphQL query about one pull request. It gets `$owner`, `$name` and `$number`, and
    /// the text `variables`, each as `name=value`.
    pub(super) async fn query_pull_request(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
        query: &str,
        variables: &[&str],
    ) -> Result<String, SourceError> {
        let key = key.normalized();
        let (owner, name) = key
            .repository
            .split_once('/')
            .ok_or(SourceError::NotFound)?;
        let query = format!("query={query}");
        let owner = format!("owner={owner}");
        let name = format!("name={name}");
        let number = format!("number={}", key.number);
        let mut args = vec!["api", "graphql", "--hostname", &key.host];
        // `-f` sends text as it is; `-F` would read a file for a value that starts with `@`.
        for text in [query.as_str(), &owner, &name].iter().chain(variables) {
            args.extend(["-f", text]);
        }
        args.extend(["-F", &number]);
        let output = self.run_for_output(cwd, &args).await?;
        // `gh` fails when any part of the answer did, but prints the rest.
        if !output.success && only_optional_parts_failed(&output.stdout) {
            return Ok(output.stdout);
        }
        output.into_result()
    }
}

/// Whether GitHub answered all but what a reader can do without: the comparison with a pull ref
/// it has not made yet, and a requested team the viewer may not see.
fn only_optional_parts_failed(output: &str) -> bool {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        errors: Vec<Failure>,
    }
    #[derive(Deserialize)]
    struct Failure {
        #[serde(rename = "type")]
        kind: Option<String>,
        #[serde(default)]
        path: Vec<serde_json::Value>,
    }
    let Ok(answer) = serde_json::from_str::<Answer>(output) else {
        return false;
    };
    !answer.errors.is_empty()
        && answer.errors.iter().all(|failure| {
            let path: Vec<&str> = failure.path.iter().filter_map(|p| p.as_str()).collect();
            matches!(
                (failure.kind.as_deref(), path.as_slice()),
                (
                    Some("NOT_FOUND"),
                    ["repository", "pullRequest", "baseRef", "compare"]
                ) | (
                    Some("FORBIDDEN"),
                    [
                        "repository",
                        "pullRequest",
                        "reviewRequests",
                        "nodes",
                        "requestedReviewer"
                    ]
                )
            )
        })
}

#[derive(Deserialize)]
struct Response {
    data: Option<Data>,
}

#[derive(Deserialize)]
struct Data {
    viewer: Option<Actor>,
    repository: Option<Repository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    pull_request: Option<PullRequest>,
}

#[derive(Deserialize)]
pub(super) struct Nodes<T> {
    #[serde(default = "Vec::new")]
    nodes: Vec<Option<T>>,
}

pub(super) fn nodes_of<T>(connection: Option<Nodes<T>>) -> impl Iterator<Item = T> {
    connection
        .into_iter()
        .flat_map(|connection| connection.nodes)
        .flatten()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    title: String,
    url: String,
    body: Option<String>,
    state: String,
    #[serde(default)]
    is_draft: bool,
    mergeable: Option<String>,
    additions: Option<u64>,
    deletions: Option<u64>,
    changed_files: Option<u64>,
    created_at: String,
    updated_at: String,
    merged_at: Option<String>,
    closed_at: Option<String>,
    merge_commit: Option<Oid>,
    merged_by: Option<Actor>,
    head_ref_name: String,
    base_ref_name: String,
    head_ref_oid: Option<String>,
    maintainer_can_modify: Option<bool>,
    head_repository: Option<HeadRepository>,
    author: Option<Actor>,
    auto_merge_request: Option<AutoMerge>,
    merge_queue_removals: Option<Nodes<Removal>>,
    base_ref: Option<BaseRef>,
    review_requests: Option<Nodes<ReviewRequest>>,
    labels: Option<Nodes<Label>>,
    commits: Option<Nodes<CommitNode>>,
}

#[derive(Deserialize)]
struct Oid {
    oid: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeadRepository {
    name_with_owner: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutoMerge {
    merge_method: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Removal {
    id: Option<String>,
    created_at: Option<String>,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct BaseRef {
    compare: Option<Comparison>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comparison {
    behind_by: Option<u64>,
}

/// A user, a bot, or (as a requested reviewer) a team.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Actor {
    #[serde(rename = "__typename")]
    kind: Option<String>,
    /// `org/slug`, which can't be mistaken for a user's login.
    #[serde(alias = "combinedSlug")]
    pub(super) login: Option<String>,
    #[serde(alias = "teamName")]
    name: Option<String>,
    #[serde(alias = "teamAvatarUrl")]
    avatar_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReviewRequest {
    pub(super) requested_reviewer: Option<Actor>,
}

#[derive(Deserialize)]
struct Label {
    name: Option<String>,
    color: Option<String>,
    description: Option<String>,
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
    contexts: Contexts,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contexts {
    #[serde(default)]
    nodes: Vec<Option<Check>>,
    page_info: Option<PageInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    #[serde(default)]
    has_next_page: bool,
}

pub(super) fn trimmed(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

pub(super) fn actor(raw: Option<Actor>) -> Option<PullRequestActor> {
    let raw = raw?;
    Some(PullRequestActor {
        login: trimmed(raw.login.as_deref())?,
        name: trimmed(raw.name.as_deref()),
        avatar_url: trimmed(raw.avatar_url.as_deref()),
        is_bot: (raw.kind.as_deref() == Some("Bot")).then_some(true),
    })
}

fn wire_status(status: CheckStatus) -> PullRequestCheckStatus {
    match status {
        CheckStatus::Pending => PullRequestCheckStatus::Pending,
        CheckStatus::Success => PullRequestCheckStatus::Success,
        CheckStatus::ActionRequired => PullRequestCheckStatus::ActionRequired,
        CheckStatus::Failure => PullRequestCheckStatus::Failure,
        CheckStatus::Cancelled => PullRequestCheckStatus::Cancelled,
        CheckStatus::Skipped => PullRequestCheckStatus::Skipped,
        CheckStatus::Neutral => PullRequestCheckStatus::Neutral,
    }
}

/// Whether a newer run of the same workflow replaced this cancelled check (`toCheckEntries`).
/// Only pull request events: others can run one commit for different reasons. A required check
/// is replaced only by one of its own name, since branch protection asks for it by name.
fn superseded(check: &Check, all: &[Check]) -> bool {
    let Some((workflow, event, number)) = check.run() else {
        return false;
    };
    check.status() == CheckStatus::Cancelled
        && matches!(event, "pull_request" | "pull_request_target")
        && all.iter().any(|other| {
            other.run().is_some_and(|(w, e, n)| {
                w == workflow
                    && e == event
                    && n > number
                    && (check.is_required != Some(true) || other.label() == check.label())
            })
        })
}

/// The newest result of each check, failing ones first (`dedupeChecks`, `sortChecks`). Jobs of
/// the same name in different workflows are told apart by the workflow's.
fn checks_of(contexts: &[Check], truncated: bool) -> Vec<PullRequestCheck> {
    let newest = newest_checks(contexts.iter().filter(|check| !superseded(check, contexts)));
    let mut uses: HashMap<&str, usize> = HashMap::new();
    for name in newest.iter().filter_map(|check| check.label()) {
        *uses.entry(name).or_default() += 1;
    }
    let mut checks: Vec<PullRequestCheck> = newest
        .iter()
        .filter_map(|check| {
            let name = check.label()?;
            let workflow = check.workflow().trim();
            Some(PullRequestCheck {
                name: if uses[name] > 1 && !workflow.is_empty() {
                    format!("{workflow} / {name}")
                } else {
                    name.to_owned()
                },
                status: wire_status(check.status()),
                description: trimmed(check.description.as_deref()),
                url: trimmed(check.details_url.as_deref())
                    .or_else(|| trimmed(check.target_url.as_deref())),
                required: check.is_required,
                placeholder: None,
            })
        })
        .collect();
    checks.sort_by_key(|check| {
        !matches!(
            check.status,
            PullRequestCheckStatus::Failure | PullRequestCheckStatus::Cancelled
        )
    });
    if truncated {
        // T3's checks have no truncation flag. Its placeholder says the list is incomplete, and
        // this status keeps the rest from reading as passed.
        checks.push(PullRequestCheck {
            name: "More checks".into(),
            status: PullRequestCheckStatus::ActionRequired,
            description: Some(
                "This pull request has more than 100 checks. The rest are on GitHub.".into(),
            ),
            url: None,
            required: None,
            placeholder: Some(true),
        });
    }
    checks
}

/// The GraphQL answer as a pull request's details and checks.
pub fn parse_facts(output: &str) -> Result<PullRequestFacts, SourceError> {
    let response: Response = serde_json::from_str(output)
        .map_err(|error| SourceError::Failed(format!("unreadable pull request: {error}")))?;
    let data = response.data.ok_or(SourceError::NotFound)?;
    let pr = data
        .repository
        .and_then(|r| r.pull_request)
        .ok_or(SourceError::NotFound)?;
    let state = state_of(&pr.state)
        .ok_or_else(|| SourceError::Failed(format!("unknown pull request state {}", pr.state)))?;
    let contexts = nodes_of(pr.commits)
        .next()
        .and_then(|node| node.commit.status_check_rollup)
        .map(|rollup| rollup.contexts);
    let truncated = contexts
        .as_ref()
        .and_then(|contexts| contexts.page_info.as_ref())
        .is_some_and(|page| page.has_next_page);
    let contexts: Vec<Check> = contexts
        .into_iter()
        .flat_map(|contexts| contexts.nodes)
        .flatten()
        .collect();
    let behind_by = pr
        .base_ref
        .filter(|_| state == kiln_protocol::orchestration::PullRequestState::Open)
        .and_then(|base| base.compare)
        .and_then(|comparison| comparison.behind_by);
    Ok(PullRequestFacts {
        title: pr.title.trim().to_owned(),
        body: pr.body.unwrap_or_default(),
        url: pr.url,
        author: actor(pr.author),
        state,
        is_draft: pr.is_draft,
        mergeability: match pr.mergeable.as_deref() {
            Some("MERGEABLE") => Mergeability::Mergeable,
            Some("CONFLICTING") => Mergeability::Conflicting,
            _ => Mergeability::Unknown,
        },
        additions: pr.additions.unwrap_or_default(),
        deletions: pr.deletions.unwrap_or_default(),
        changed_files: pr.changed_files.unwrap_or_default(),
        head_branch: pr.head_ref_name,
        head_repository_name_with_owner: pr
            .head_repository
            .and_then(|repository| trimmed(repository.name_with_owner.as_deref())),
        head_sha: trimmed(pr.head_ref_oid.as_deref()),
        base_branch: pr.base_ref_name,
        created_at: pr.created_at,
        updated_at: pr.updated_at,
        merged_at: trimmed(pr.merged_at.as_deref()),
        merge_commit_sha: pr
            .merge_commit
            .and_then(|commit| trimmed(commit.oid.as_deref())),
        merged_by: actor(pr.merged_by),
        closed_at: trimmed(pr.closed_at.as_deref()),
        reviewers: nodes_of(pr.review_requests)
            .filter_map(|request| actor(request.requested_reviewer))
            .collect(),
        labels: nodes_of(pr.labels)
            .filter_map(|label| {
                Some(PullRequestLabel {
                    name: trimmed(label.name.as_deref())?,
                    color: trimmed(label.color.as_deref()),
                    description: trimmed(label.description.as_deref()),
                })
            })
            .collect(),
        checks: checks_of(&contexts, truncated),
        viewer: data.viewer.and_then(|v| trimmed(v.login.as_deref())),
        base_comparison: Some(
            match behind_by {
                None => "unknown",
                Some(0) => "up-to-date",
                Some(_) => "behind",
            }
            .to_owned(),
        ),
        behind_by,
        auto_merge_enabled: Some(pr.auto_merge_request.is_some()),
        auto_merge_method: pr
            .auto_merge_request
            .and_then(|request| request.merge_method)
            .map(|method| method.to_lowercase())
            .filter(|method| matches!(method.as_str(), "merge" | "squash" | "rebase")),
        merge_queue_removal: nodes_of(pr.merge_queue_removals)
            .last()
            .and_then(|removal| {
                Some(PullRequestMergeQueueRemoval {
                    id: removal.id?,
                    removed_at: removal.created_at?,
                    reason: trimmed(removal.reason.as_deref()),
                })
            }),
        maintainer_can_modify: pr.maintainer_can_modify,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_protocol::orchestration::PullRequestState;
    use serde_json::{Value, json};

    /// A real `gh api graphql` answer (cli/cli#15005), its names and checks replaced.
    const RECORDED: &str = include_str!("fixtures/facts-read.json");

    fn recorded(change: impl FnOnce(&mut Value)) -> PullRequestFacts {
        let mut answer: Value = serde_json::from_str(RECORDED).unwrap();
        change(&mut answer["data"]["repository"]["pullRequest"]);
        parse_facts(&answer.to_string()).unwrap()
    }

    fn contexts(pr: &mut Value) -> &mut Value {
        &mut pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]
    }

    #[test]
    fn a_recorded_answer_becomes_the_details() {
        let mut facts = serde_json::to_value(parse_facts(RECORDED).unwrap()).unwrap();
        facts.as_object_mut().unwrap().remove("checks");
        assert_eq!(
            facts,
            json!({
                "title": "Handle nil values",
                "body": "Fixes #4\n\nThe field parser panicked.",
                "url": "https://github.com/acme/app/pull/5",
                "author": {"login": "contributor", "name": "Con Tributor",
                           "avatarUrl": "https://avatars.example/1"},
                "state": "open", "isDraft": true, "mergeability": "conflicting",
                "additions": 51, "deletions": 0, "changedFiles": 2,
                "headBranch": "nil-values", "headRepositoryNameWithOwner": "contributor/app",
                "headSha": "c4151a57d34034840748fb15977aea63e60be0af", "baseBranch": "main",
                "createdAt": "2026-11-10T03:25:05Z", "updatedAt": "2026-11-10T04:11:48Z",
                "mergedAt": null, "closedAt": null,
                "reviewers": [
                    {"login": "reviewer", "name": null, "avatarUrl": "https://avatars.example/2"},
                    {"login": "acme/core", "name": "Core", "avatarUrl": "https://avatars.example/3"},
                ],
                "labels": [
                    {"name": "external", "color": "2700AF",
                     "description": "pull request originating outside of the CLI core team"},
                    {"name": "unmet-requirements", "color": "ee2329"},
                ],
                "viewer": "octo", "baseComparison": "behind", "behindBy": 294,
                "autoMergeEnabled": true, "autoMergeMethod": "squash",
                "mergeQueueRemoval": {"id": "RFMQE_1", "removedAt": "2026-11-10T04:00:00Z",
                                      "reason": "Merge conflict"},
                "maintainerCanModify": true,
            })
        );
    }

    #[test]
    fn checks_keep_their_newest_result_with_failing_ones_first() {
        use PullRequestCheckStatus::*;
        let checks = parse_facts(RECORDED).unwrap().checks;
        let listed: Vec<(&str, PullRequestCheckStatus)> = checks
            .iter()
            .map(|check| (check.name.as_str(), check.status))
            .collect();
        // Linux passed when it ran again, and the cancelled matrix job went with the older run.
        assert_eq!(
            listed,
            [
                ("Windows", Cancelled),
                ("Release / build", Failure),
                ("Linux", Success),
                ("macOS", Pending),
                ("CI / build", Skipped),
                ("Approve me", ActionRequired),
                ("ci/deploy", Pending),
            ]
        );
        assert_eq!(
            serde_json::to_value(&checks[2]).unwrap(),
            json!({"name": "Linux", "status": "success", "description": null, "required": true,
                   "url": "https://github.com/acme/app/actions/runs/1012/job/2"})
        );
        assert_eq!(
            serde_json::to_value(&checks[6]).unwrap(),
            json!({"name": "ci/deploy", "status": "pending", "required": false,
                   "description": "Waiting for a slot", "url": "https://deploy.example/5"})
        );
    }

    #[test]
    fn a_cancelled_required_check_stays_until_one_of_its_name_replaces_it() {
        let facts = recorded(|pr| contexts(pr)["nodes"][2]["isRequired"] = json!(true));
        assert!(facts.checks.iter().any(|c| c.name == "${{ matrix.os }}"));
    }

    #[test]
    fn checks_past_the_first_hundred_leave_a_placeholder() {
        let facts = recorded(|pr| contexts(pr)["pageInfo"]["hasNextPage"] = json!(true));
        assert_eq!(facts.checks.len(), 8);
        let last = facts.checks.last().unwrap();
        assert_eq!(last.placeholder, Some(true));
        assert_eq!(last.status, PullRequestCheckStatus::ActionRequired);
    }

    #[test]
    fn a_merged_pull_request_names_its_merge_and_no_comparison() {
        let facts = recorded(|pr| {
            pr["state"] = json!("MERGED");
            pr["mergedAt"] = json!("2026-11-10T05:00:00Z");
            pr["mergeCommit"] = json!({"oid": "e3882a0e1288"});
            pr["mergedBy"] = json!({"__typename": "Bot", "login": "merger", "avatarUrl": null});
            contexts(pr)["nodes"] = json!([]);
        });
        assert_eq!(facts.state, PullRequestState::Merged);
        assert_eq!(facts.merge_commit_sha.as_deref(), Some("e3882a0e1288"));
        assert_eq!(facts.merged_by.unwrap().is_bot, Some(true));
        assert_eq!(facts.behind_by, None);
        assert_eq!(facts.base_comparison.as_deref(), Some("unknown"));
        assert_eq!(facts.checks, vec![]);
    }

    #[test]
    fn a_pull_request_github_does_not_have_is_not_found() {
        // Recorded for a number no pull request has.
        let output = r#"{"data":{"viewer":{"login":"octo"},"repository":{"pullRequest":null}},"errors":[{"type":"NOT_FOUND","path":["repository","pullRequest"],"locations":[{"line":1,"column":116}],"message":"Could not resolve to a PullRequest with the number of 99999999."}]}"#;
        assert_eq!(parse_facts(output), Err(SourceError::NotFound));
        assert!(!only_optional_parts_failed(output));
    }

    #[test]
    fn a_missing_pull_ref_or_a_hidden_team_does_not_fail_the_read() {
        // The first is recorded; the second is T3's `isRefusedRequestedReviewersOnly`.
        let failed =
            |errors: &str| only_optional_parts_failed(&format!(r#"{{"errors":[{errors}]}}"#));
        let missing_ref = r#"{"type":"NOT_FOUND","path":["repository","pullRequest","baseRef","compare"],"message":"Could not resolve head ref 'refs/pull/9999999/head'."}"#;
        let hidden_team = r#"{"type":"FORBIDDEN","path":["repository","pullRequest","reviewRequests","nodes",0,"requestedReviewer"],"message":"Resource not accessible"}"#;
        assert!(failed(missing_ref));
        assert!(failed(&format!("{missing_ref},{hidden_team}")));
        assert!(!failed(&format!(
            r#"{missing_ref},{{"type":"RATE_LIMITED"}}"#
        )));
        assert!(!only_optional_parts_failed("no json"));
    }

    #[test]
    fn enterprise_servers_are_not_asked_for_what_they_may_not_know() {
        assert!(GITHUB_COM_ONLY.iter().all(|part| QUERY.contains(part)));
        let query = query_for("ghe.example.com");
        assert!(!query.contains("isRequired") && !query.contains("MERGE_QUEUE"));
        assert_eq!(query_for("github.com"), QUERY);
    }
}
