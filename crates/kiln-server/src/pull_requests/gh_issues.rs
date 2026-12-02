//! Issues through the GitHub CLI (`gh issue view|list|create|comment|close|reopen`).
//!
//! T3 reads issues with GraphQL (`GitHubIssueTracker.ts`, `gitHubIssueJson.ts`); `gh issue
//! --json` yields the same fields minus avatars, issue statuses, a timeline and linked pull
//! request details. Issue states are therefore GitHub's own four (`ISSUE_STATES`): open, and
//! closed as completed, not planned or duplicate.

use kiln_protocol::issue::{
    IssueActor, IssueComment, IssueLabel, IssueListState, IssueState, IssueStateCategory,
    IssueSummary,
};
use serde::Deserialize;
use std::path::Path;

use super::gh::GhCli;
use super::source::{CreatedIssue, IssueQuery, IssueRead, IssueTarget, NewIssue, SourceError};

const VIEW_FIELDS: &str = "number,url,title,state,stateReason,body,author,assignees,labels,createdAt,updatedAt,closedAt,comments";
const LIST_FIELDS: &str = "number,url,title,state,stateReason,author,assignees,labels,createdAt,updatedAt,closedAt,comments";

#[derive(Deserialize)]
struct GhActor {
    login: Option<String>,
    name: Option<String>,
    #[serde(default)]
    is_bot: bool,
}

#[derive(Deserialize)]
struct GhLabel {
    name: String,
    color: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhComment {
    id: Option<String>,
    author: Option<GhActor>,
    #[serde(default)]
    body: String,
    created_at: String,
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhIssue {
    number: u64,
    url: String,
    title: String,
    state: String,
    state_reason: Option<String>,
    #[serde(default)]
    body: Option<String>,
    author: Option<GhActor>,
    #[serde(default)]
    assignees: Vec<GhActor>,
    #[serde(default)]
    labels: Vec<GhLabel>,
    created_at: String,
    updated_at: String,
    closed_at: Option<String>,
    #[serde(default)]
    comments: Vec<GhComment>,
}

fn actor(raw: &GhActor) -> Option<IssueActor> {
    let login = raw.login.as_deref()?.trim();
    (!login.is_empty()).then(|| IssueActor {
        is_bot: raw.is_bot.then_some(true),
        login: login.to_owned(),
        name: raw.name.clone().filter(|n| !n.trim().is_empty()),
        avatar_url: None,
    })
}

/// `toIssueState`: GitHub's close reason names the state; an open issue is `Open`.
pub fn state_of(state: &str, reason: Option<&str>) -> IssueState {
    if !state.trim().eq_ignore_ascii_case("closed") {
        return IssueState::open();
    }
    match reason.map(|r| r.trim().to_uppercase()).as_deref() {
        Some("COMPLETED") => IssueState::completed(),
        Some("NOT_PLANNED") => IssueState::not_planned(),
        Some("DUPLICATE") => IssueState::duplicate(),
        _ => IssueState {
            category: IssueStateCategory::Closed,
            name: "Closed".into(),
            close_reason: None,
        },
    }
}

fn summary(issue: &GhIssue, target_host: &str, scope: &str) -> IssueSummary {
    IssueSummary {
        tracker: "github".into(),
        host: target_host.to_owned(),
        scope: scope.to_owned(),
        key: issue.number.to_string(),
        display_key: format!("#{}", issue.number),
        title: issue.title.clone(),
        url: issue.url.clone(),
        author: issue.author.as_ref().and_then(actor),
        state: state_of(&issue.state, issue.state_reason.as_deref()),
        created_at: issue.created_at.clone(),
        updated_at: issue.updated_at.clone(),
        closed_at: issue.closed_at.clone().filter(|at| !at.is_empty()),
        assignees: issue.assignees.iter().filter_map(actor).collect(),
        labels: issue
            .labels
            .iter()
            .filter(|l| !l.name.trim().is_empty())
            .map(|l| IssueLabel {
                name: l.name.trim().to_owned(),
                color: l.color.clone().filter(|c| !c.is_empty()),
            })
            .collect(),
        comment_count: issue.comments.len() as u64,
    }
}

/// `gh issue view --json …` as an issue read.
pub fn parse_view(output: &str, target: &IssueTarget) -> Result<IssueRead, SourceError> {
    let issue: GhIssue = serde_json::from_str(output)
        .map_err(|error| SourceError::Failed(format!("unreadable issue: {error}")))?;
    let comments = issue
        .comments
        .iter()
        .enumerate()
        .map(|(index, comment)| IssueComment {
            id: comment
                .id
                .clone()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("comment-{index}")),
            author: comment.author.as_ref().and_then(actor),
            body: comment.body.clone(),
            created_at: comment.created_at.clone(),
            url: comment.url.clone().filter(|u| !u.is_empty()),
            reactions: None,
        })
        .collect();
    Ok(IssueRead {
        summary: summary(&issue, &target.host, &target.scope),
        body: issue.body.clone().unwrap_or_default(),
        comments,
    })
}

/// `gh issue list --json …` as summaries.
pub fn parse_list(output: &str, host: &str, scope: &str) -> Result<Vec<IssueSummary>, SourceError> {
    let issues: Vec<GhIssue> = serde_json::from_str(output)
        .map_err(|error| SourceError::Failed(format!("unreadable issue list: {error}")))?;
    Ok(issues
        .iter()
        .map(|issue| summary(issue, host, scope))
        .collect())
}

fn repo(host: &str, scope: &str) -> String {
    format!("{host}/{scope}")
}

/// The issue number a `gh issue create` URL ends in.
pub fn created_from(output: &str) -> Result<CreatedIssue, SourceError> {
    let url = output
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with("http"))
        .ok_or_else(|| SourceError::Failed("gh did not say which issue it filed".into()))?;
    let key = kiln_protocol::orchestration::parse_issue_url(url)
        .map(|key| key.key)
        .ok_or_else(|| SourceError::Failed(format!("gh answered {url}, not an issue URL")))?;
    Ok(CreatedIssue {
        display_key: format!("#{key}"),
        key,
        url: url.to_owned(),
    })
}

impl GhCli {
    pub(super) async fn read_issue(
        &self,
        cwd: &Path,
        target: &IssueTarget,
    ) -> Result<IssueRead, SourceError> {
        let repository = repo(&target.host, &target.scope);
        let output = self
            .run(
                cwd,
                &[
                    "issue",
                    "view",
                    &target.key,
                    "-R",
                    &repository,
                    "--json",
                    VIEW_FIELDS,
                ],
            )
            .await?;
        let read = parse_view(&output, target)?;
        // The number names the issue it asked for; a pull request or another issue is a miss.
        if read.summary.key != target.key {
            return Err(SourceError::NotFound);
        }
        Ok(read)
    }

    pub(super) async fn list_issues(
        &self,
        cwd: &Path,
        host: &str,
        scope: &str,
        query: &IssueQuery,
    ) -> Result<Vec<IssueSummary>, SourceError> {
        let repository = repo(host, scope);
        let state = match query.state {
            IssueListState::All => "all",
            IssueListState::Open => "open",
            IssueListState::Closed => "closed",
        };
        let limit = query.limit.to_string();
        let mut args = vec![
            "issue",
            "list",
            "-R",
            &repository,
            "--state",
            state,
            "--limit",
            &limit,
            "--json",
            LIST_FIELDS,
        ];
        if let Some(text) = query.query.as_deref().filter(|q| !q.trim().is_empty()) {
            args.extend(["--search", text]);
        }
        let output = self.run(cwd, &args).await?;
        parse_list(&output, host, scope)
    }

    pub(super) async fn file_issue(
        &self,
        cwd: &Path,
        host: &str,
        scope: &str,
        issue: &NewIssue,
    ) -> Result<CreatedIssue, SourceError> {
        let repository = repo(host, scope);
        let mut args: Vec<&str> = vec![
            "issue",
            "create",
            "-R",
            &repository,
            "--title",
            &issue.title,
            "--body",
            &issue.body,
        ];
        for label in &issue.labels {
            args.extend(["--label", label]);
        }
        for assignee in &issue.assignees {
            args.extend(["--assignee", assignee]);
        }
        created_from(&self.run(cwd, &args).await?)
    }

    pub(super) async fn comment(
        &self,
        cwd: &Path,
        target: &IssueTarget,
        body: &str,
    ) -> Result<(), SourceError> {
        let repository = repo(&target.host, &target.scope);
        self.run(
            cwd,
            &[
                "issue",
                "comment",
                &target.key,
                "-R",
                &repository,
                "--body",
                body,
            ],
        )
        .await
        .map(|_| ())
    }

    pub(super) async fn move_issue(
        &self,
        cwd: &Path,
        target: &IssueTarget,
        state: &IssueState,
    ) -> Result<(), SourceError> {
        let repository = repo(&target.host, &target.scope);
        let key = target.key.as_str();
        let args: Vec<&str> = match (state.category, state.close_reason.as_deref()) {
            (IssueStateCategory::Open, _) => {
                vec!["issue", "reopen", key, "-R", &repository]
            }
            (IssueStateCategory::Closed, Some("not-planned")) => {
                vec![
                    "issue",
                    "close",
                    key,
                    "-R",
                    &repository,
                    "--reason",
                    "not planned",
                ]
            }
            (IssueStateCategory::Closed, Some("duplicate")) => {
                vec![
                    "issue",
                    "close",
                    key,
                    "-R",
                    &repository,
                    "--reason",
                    "duplicate",
                ]
            }
            (IssueStateCategory::Closed, _) => {
                vec![
                    "issue",
                    "close",
                    key,
                    "-R",
                    &repository,
                    "--reason",
                    "completed",
                ]
            }
        };
        self.run(cwd, &args).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> IssueTarget {
        IssueTarget {
            host: "github.com".into(),
            scope: "acme/app".into(),
            key: "15".into(),
        }
    }

    // Shaped like `gh issue view 15135 -R pingdotgg/t3code --json …`.
    const VIEW: &str = r#"{"assignees":[{"login":"sam","name":"Sam","id":"x","is_bot":false}],
        "author":{"id":"A","is_bot":false,"login":"0pilatos0","name":"Paul"},
        "body":"What happened","closedAt":null,
        "comments":[{"id":"IC_1","author":{"login":"juliusmarminge"},"body":"Looking","createdAt":"2026-10-03T10:16:20Z",
          "url":"https://github.com/acme/app/issues/15#issuecomment-1","isMinimized":false}],
        "createdAt":"2026-10-03T10:10:22Z",
        "labels":[{"id":"L","name":"bug","description":"Broken","color":"d73a4a"}],
        "number":15,"state":"OPEN","stateReason":"","title":"Crash","updatedAt":"2026-12-01T14:41:03Z",
        "url":"https://github.com/acme/app/issues/15"}"#;

    #[test]
    fn a_view_becomes_an_issue_read() {
        let read = parse_view(VIEW, &target()).unwrap();
        assert_eq!(read.summary.display_key, "#15");
        assert_eq!(read.summary.state, IssueState::open());
        assert_eq!(read.summary.comment_count, 1);
        assert_eq!(read.summary.labels[0].color.as_deref(), Some("d73a4a"));
        assert_eq!(read.summary.assignees[0].login, "sam");
        assert_eq!(read.body, "What happened");
        assert_eq!(
            read.comments[0].author.as_ref().unwrap().login,
            "juliusmarminge"
        );
        assert_eq!(read.summary.closed_at, None);
    }

    #[test]
    fn a_closed_issue_names_why_it_closed() {
        let closed = VIEW
            .replace(r#""state":"OPEN""#, r#""state":"CLOSED""#)
            .replace(r#""stateReason":"""#, r#""stateReason":"NOT_PLANNED""#);
        let read = parse_view(&closed, &target()).unwrap();
        assert_eq!(read.summary.state, IssueState::not_planned());
        assert_eq!(
            state_of("CLOSED", Some("COMPLETED")),
            IssueState::completed()
        );
        assert_eq!(
            state_of("CLOSED", Some("DUPLICATE")),
            IssueState::duplicate()
        );
        assert_eq!(state_of("CLOSED", None).name, "Closed");
        assert_eq!(state_of("OPEN", Some("REOPENED")), IssueState::open());
    }

    #[test]
    fn a_list_reads_every_entry_and_rejects_garbage() {
        let list = format!("[{VIEW}]");
        let rows = parse_list(&list, "github.com", "acme/app").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].scope, "acme/app");
        assert!(matches!(
            parse_list("nope", "github.com", "acme/app"),
            Err(SourceError::Failed(_))
        ));
    }

    #[test]
    fn a_created_issue_is_named_by_the_url_gh_printed() {
        let created =
            created_from("\nCreating issue in acme/app\n\nhttps://github.com/acme/app/issues/77\n")
                .unwrap();
        assert_eq!(
            (created.key.as_str(), created.display_key.as_str()),
            ("77", "#77")
        );
        assert!(created_from("nothing useful").is_err());
        assert!(created_from("https://github.com/acme/app/pull/3").is_err());
    }
}
