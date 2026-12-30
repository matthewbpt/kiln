//! What was said on a pull request, through `gh`: one GraphQL query for its conversation, reviews,
//! review threads and commits. It joins T3's `PullRequestActivity` and `ReviewThreads`
//! (`pullRequestReads.graphql`, `pullRequestReviews.graphql`); the mapping follows
//! `gitHubPullRequestJson.ts` and `getChangeRequestActivity`.
//!
//! T3 pages from the oldest, up to a thousand of each. Here one page is read: the newest hundred
//! comments, reviews and threads, so that the latest verdicts are among them, and the oldest
//! hundred comments of each thread, so that what the replies answer is. Not read: reactions, and
//! how many lines each commit changed.

use std::collections::HashMap;
use std::path::Path;

use kiln_protocol::orchestration::{PullRequestActor, PullRequestKey};
use kiln_protocol::pull_request::{
    PullRequestActivity, PullRequestComment, PullRequestCommentKind, PullRequestCommit,
    PullRequestDiffSide, PullRequestReviewThread, PullRequestThreadComment,
};
use serde::Deserialize;

use super::gh::{GhCli, state_of};
use super::gh_facts::{Actor, Nodes, ReviewRequest, actor, nodes_of, trimmed};
use super::gh_watch::is_verdict;
use super::source::{ActivityRead, SourceError};

const QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){state author{...Person}reviewRequests(first:100){nodes{requestedReviewer{__typename...on User{login name avatarUrl}...on Bot{login avatarUrl}...on Team{combinedSlug teamName:name teamAvatarUrl:avatarUrl}}}}latestReviews(first:50){nodes{isMinimized author{...Person}}}comments(last:100){pageInfo{hasPreviousPage}nodes{id body createdAt lastEditedAt url isMinimized author{...Person}}}reviews(last:100){pageInfo{hasPreviousPage}nodes{id body state submittedAt lastEditedAt url isMinimized author{...Person}}}reviewDismissals:timelineItems(last:100,itemTypes:[REVIEW_DISMISSED_EVENT]){nodes{...on ReviewDismissedEvent{dismissalMessage review{id}}}}reviewThreads(last:100){pageInfo{hasPreviousPage}nodes{id isResolved isOutdated path line diffSide comments(first:100){totalCount pageInfo{hasNextPage}nodes{id body createdAt lastEditedAt url isMinimized author{...Person}pullRequestReview{url}}}}}commits(last:100){nodes{commit{oid messageHeadline committedDate authors(first:3){nodes{name avatarUrl user{login}}}}}}}}}fragment Person on Actor{__typename login avatarUrl...on User{name}}";

impl GhCli {
    pub(super) async fn read_activity(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<ActivityRead, SourceError> {
        parse_activity(&self.query_pull_request(cwd, key, QUERY, &[]).await?)
    }
}

#[derive(Deserialize)]
struct Response {
    data: Option<Data>,
}

#[derive(Deserialize)]
struct Data {
    repository: Option<Repository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    pull_request: Option<PullRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    state: String,
    author: Option<Actor>,
    review_requests: Option<Nodes<ReviewRequest>>,
    latest_reviews: Option<Nodes<LatestReview>>,
    comments: Page<Comment>,
    reviews: Page<Review>,
    review_dismissals: Option<Nodes<Dismissal>>,
    review_threads: Page<Thread>,
    commits: Option<Nodes<CommitNode>>,
}

/// A connection of which one page is read, and whether it has another.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    #[serde(default = "Vec::new")]
    nodes: Vec<Option<T>>,
    page_info: PageInfo,
    /// Asked for only where a count is reported.
    total_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    #[serde(default)]
    has_next_page: bool,
    #[serde(default)]
    has_previous_page: bool,
}

impl<T> Page<T> {
    fn is_partial(&self) -> bool {
        self.page_info.has_next_page || self.page_info.has_previous_page
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LatestReview {
    #[serde(default)]
    is_minimized: bool,
    author: Option<Actor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    id: String,
    #[serde(default)]
    body: String,
    created_at: String,
    last_edited_at: Option<String>,
    url: Option<String>,
    #[serde(default)]
    is_minimized: bool,
    author: Option<Actor>,
    /// Of a comment in a review thread.
    pull_request_review: Option<ReviewLink>,
}

#[derive(Deserialize)]
struct ReviewLink {
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Review {
    id: String,
    #[serde(default)]
    body: String,
    state: Option<String>,
    submitted_at: Option<String>,
    last_edited_at: Option<String>,
    url: Option<String>,
    #[serde(default)]
    is_minimized: bool,
    author: Option<Actor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Dismissal {
    dismissal_message: Option<String>,
    review: Option<ReviewId>,
}

#[derive(Deserialize)]
struct ReviewId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    id: String,
    is_resolved: bool,
    is_outdated: bool,
    path: String,
    line: Option<u64>,
    diff_side: Option<String>,
    comments: Page<Comment>,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: Commit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    oid: String,
    #[serde(default)]
    message_headline: String,
    committed_date: String,
    authors: Option<Nodes<CommitAuthor>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitAuthor {
    name: Option<String>,
    avatar_url: Option<String>,
    /// Absent when the address belongs to no account.
    user: Option<Actor>,
}

/// Whether a body shows nothing once its HTML comments are gone (`rendersEmpty`).
fn renders_empty(body: &str) -> bool {
    let mut rest = body;
    while let Some(start) = rest.find("<!--") {
        let after = &rest[start + 4..];
        let Some(end) = after.find("-->") else {
            break;
        };
        if !rest[..start].trim().is_empty() {
            return false;
        }
        rest = &after[end + 3..];
    }
    rest.trim().is_empty()
}

fn issue_comment(comment: Comment) -> Option<PullRequestComment> {
    // Hidden remarks were marked spam, off-topic or outdated: not for readers or agents.
    (!comment.is_minimized).then(|| PullRequestComment {
        id: comment.id,
        kind: PullRequestCommentKind::IssueComment,
        author: actor(comment.author),
        body: comment.body,
        created_at: comment.created_at,
        edited_at: comment.last_edited_at,
        url: trimmed(comment.url.as_deref()),
        path: None,
        review_state: None,
    })
}

/// `dismissals` holds the reason each dismissed review was dismissed for, by its id.
fn review(raw: Review, dismissals: &HashMap<String, String>) -> Option<PullRequestComment> {
    let submitted_at = trimmed(raw.submitted_at.as_deref())?;
    let state = trimmed(raw.state.as_deref());
    // Bodiless COMMENTED reviews only hold line comments, read with their threads.
    if raw.is_minimized || (raw.body.trim().is_empty() && !is_verdict(state.as_deref())) {
        return None;
    }
    let dismissed_for = dismissals
        .get(&raw.id)
        .filter(|_| state.as_deref() == Some("DISMISSED") && renders_empty(&raw.body));
    Some(PullRequestComment {
        kind: PullRequestCommentKind::Review,
        author: actor(raw.author),
        body: dismissed_for.cloned().unwrap_or(raw.body),
        id: raw.id,
        created_at: submitted_at,
        edited_at: raw.last_edited_at,
        url: trimmed(raw.url.as_deref()),
        path: None,
        review_state: state,
    })
}

fn thread_comment(comment: Comment) -> PullRequestThreadComment {
    PullRequestThreadComment {
        id: comment.id,
        author: actor(comment.author),
        body: comment.body,
        created_at: comment.created_at,
        edited_at: comment.last_edited_at,
        url: trimmed(comment.url.as_deref()),
        review_url: comment
            .pull_request_review
            .and_then(|review| trimmed(review.url.as_deref())),
    }
}

/// `None` for a thread with nothing left to show (`toReviewThreadEntries`).
fn review_thread(thread: Thread) -> Option<PullRequestReviewThread> {
    let total = thread.comments.total_count;
    let loaded: Vec<Comment> = thread.comments.nodes.into_iter().flatten().collect();
    let read = loaded.len() as u64;
    let comments: Vec<PullRequestThreadComment> = loaded
        .into_iter()
        .filter(|comment| !comment.is_minimized)
        .map(thread_comment)
        .collect();
    if thread.path.is_empty() || comments.is_empty() {
        return None;
    }
    let hidden = read - comments.len() as u64;
    Some(PullRequestReviewThread {
        id: thread.id,
        path: thread.path,
        line: thread.line.filter(|line| *line > 0),
        side: match thread.diff_side.as_deref() {
            Some("LEFT") => PullRequestDiffSide::Left,
            _ => PullRequestDiffSide::Right,
        },
        is_resolved: thread.is_resolved,
        is_outdated: thread.is_outdated,
        comment_count: Some(total.unwrap_or(read).max(read) - hidden),
        comments,
    })
}

/// A thread's comments as part of the conversation (`reviewThreadConversation`).
fn conversation_of(
    thread: &PullRequestReviewThread,
) -> impl Iterator<Item = PullRequestComment> + '_ {
    thread.comments.iter().map(|comment| PullRequestComment {
        id: comment.id.clone(),
        kind: PullRequestCommentKind::ReviewComment,
        author: comment.author.clone(),
        body: comment.body.clone(),
        created_at: comment.created_at.clone(),
        edited_at: comment.edited_at.clone(),
        url: comment.url.clone(),
        path: Some(thread.path.clone()),
        review_state: None,
    })
}

fn commit(raw: Commit) -> PullRequestCommit {
    PullRequestCommit {
        oid: raw.oid,
        message_headline: raw.message_headline,
        committed_date: raw.committed_date,
        authors: Some(
            nodes_of(raw.authors)
                .filter_map(|author| {
                    let name = trimmed(author.name.as_deref());
                    let login = author.user.and_then(|user| trimmed(user.login.as_deref()));
                    Some(PullRequestActor {
                        login: login.or_else(|| name.clone())?,
                        name,
                        avatar_url: trimmed(author.avatar_url.as_deref()),
                        is_bot: None,
                    })
                })
                .collect(),
        ),
    }
}

/// The GraphQL answer as a pull request's conversation.
pub fn parse_activity(output: &str) -> Result<ActivityRead, SourceError> {
    let response: Response = serde_json::from_str(output)
        .map_err(|error| SourceError::Failed(format!("unreadable pull request: {error}")))?;
    let pr = response
        .data
        .and_then(|data| data.repository)
        .and_then(|repository| repository.pull_request)
        .ok_or(SourceError::NotFound)?;
    let state = state_of(&pr.state)
        .ok_or_else(|| SourceError::Failed(format!("unknown pull request state {}", pr.state)))?;

    let review_threads_truncated = pr.review_threads.is_partial();
    let comments_truncated = pr.comments.is_partial()
        || pr.reviews.is_partial()
        || review_threads_truncated
        || (pr.review_threads.nodes.iter().flatten()).any(|thread| thread.comments.is_partial());

    // Someone whose review was hidden is not listed as a reviewer.
    let reviewed = nodes_of(pr.latest_reviews)
        .filter(|review| !review.is_minimized)
        .map(|review| review.author);
    let mut reviewers: Vec<PullRequestActor> = vec![];
    for person in nodes_of(pr.review_requests)
        .map(|request| request.requested_reviewer)
        .chain(reviewed)
        .filter_map(actor)
    {
        if !reviewers.iter().any(|known| known.login == person.login) {
            reviewers.push(person);
        }
    }

    let dismissals: HashMap<String, String> = nodes_of(pr.review_dismissals)
        .filter_map(|event| {
            let reason = trimmed(event.dismissal_message.as_deref())?;
            Some((event.review?.id, reason))
        })
        .collect();
    let mut comments: Vec<PullRequestComment> = (pr.comments.nodes.into_iter().flatten())
        .filter_map(issue_comment)
        .chain((pr.reviews.nodes.into_iter().flatten()).filter_map(|raw| review(raw, &dismissals)))
        .collect();
    let review_threads: Vec<PullRequestReviewThread> = (pr.review_threads.nodes.into_iter())
        .flatten()
        .filter_map(review_thread)
        .collect();
    let comment_count = comments.len() as u64
        + (review_threads.iter())
            .filter_map(|thread| thread.comment_count)
            .sum::<u64>();
    comments.extend(review_threads.iter().flat_map(conversation_of));
    comments.sort_by(|a, b| a.created_at.cmp(&b.created_at));

    Ok(ActivityRead {
        state,
        activity: PullRequestActivity {
            author: actor(pr.author),
            reviewers: Some(reviewers),
            comments,
            comment_count,
            comments_truncated,
            review_threads_truncated: Some(review_threads_truncated),
            review_threads,
            commits: nodes_of(pr.commits)
                .map(|node| commit(node.commit))
                .collect(),
        },
    })
}
