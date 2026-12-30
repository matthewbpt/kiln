//! The review comments still to be dealt with: unresolved threads, and verdicts that ask for
//! changes. GitHub has no resolved state for anything else said, so the rest is left out.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use kiln_protocol::orchestration::PullRequestActor;
use kiln_protocol::pull_request::{
    PullRequestActivity, PullRequestComment, PullRequestCommentKind, PullRequestDiffSide,
    PullRequestReviewThread, readable_body,
};

/// The review comments as the tab lists and counts them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommentSummary {
    /// Oldest first.
    pub outstanding: Vec<OutstandingComment>,
    /// Part of what was said could not be read, so there may be more.
    pub partial: bool,
}

/// A comment that needs an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutstandingComment {
    /// As the server sent it.
    pub kind: OutstandingKind,
    /// The first comment, then its replies.
    pub remarks: Vec<Remark>,
    /// Replies that were not read.
    pub unread: u64,
    /// Which one it is among those that would otherwise share its name.
    nth: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutstandingKind {
    /// A thread on the diff that GitHub doesn't report as resolved.
    Thread(PullRequestReviewThread),
    /// A reviewer's latest verdict, asking for changes.
    ChangesRequested(PullRequestComment),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remark {
    pub author: String,
    /// Without HTML comments. `None` when nothing else was said.
    pub text: Option<String>,
}

impl Remark {
    fn new(author: Option<&PullRequestActor>, body: &str) -> Self {
        Remark {
            author: login(author),
            text: readable_body(body),
        }
    }
}

/// GitHub shows a deleted account as "ghost".
fn login(author: Option<&PullRequestActor>) -> String {
    author.map_or_else(|| "ghost".to_owned(), |author| author.login.clone())
}

impl OutstandingComment {
    fn thread(thread: &PullRequestReviewThread) -> Self {
        let read = thread.comments.len() as u64;
        OutstandingComment {
            remarks: thread
                .comments
                .iter()
                .map(|comment| Remark::new(comment.author.as_ref(), &comment.body))
                .collect(),
            unread: thread.comment_count.unwrap_or(read).saturating_sub(read),
            kind: OutstandingKind::Thread(thread.clone()),
            nth: None,
        }
    }

    /// Whether a reader sees any text in it.
    pub fn has_text(&self) -> bool {
        self.remarks.iter().any(|remark| remark.text.is_some())
    }

    fn created_at(&self) -> Option<DateTime<Utc>> {
        instant(match &self.kind {
            OutstandingKind::Thread(thread) => &thread.comments.first()?.created_at,
            OutstandingKind::ChangesRequested(review) => &review.created_at,
        })
    }

    pub fn author(&self) -> &str {
        self.remarks.first().map_or("ghost", |first| &first.author)
    }

    /// The file and line it is about, such as `src/lib.rs line 12`. The line is the old file's
    /// when marked "(before)", as T3 marks it.
    pub fn place(&self) -> Option<String> {
        let OutstandingKind::Thread(thread) = &self.kind else {
            return None;
        };
        let before = match thread.side {
            PullRequestDiffSide::Left => " (before)",
            PullRequestDiffSide::Right => "",
        };
        Some(match thread.line {
            Some(line) => format!("{} line {line}{before}", thread.path),
            None => thread.path.clone(),
        })
    }

    pub fn status(&self) -> &'static str {
        match &self.kind {
            OutstandingKind::Thread(_) => "Unresolved",
            OutstandingKind::ChangesRequested(_) => "Changes requested",
        }
    }

    /// The code it is about has changed since.
    pub fn is_outdated(&self) -> bool {
        matches!(&self.kind, OutstandingKind::Thread(thread) if thread.is_outdated)
    }

    /// Its page on GitHub, as GitHub gave it: check it before it is opened.
    pub fn url(&self) -> Option<&str> {
        match &self.kind {
            OutstandingKind::Thread(thread) => thread.comments.first()?.url.as_deref(),
            OutstandingKind::ChangesRequested(review) => review.url.as_deref(),
        }
    }

    /// The item as a control names it: "comment by octo on src/lib.rs line 12".
    pub fn name(&self) -> String {
        let mut name = self.shared_name();
        if let Some(nth) = self.nth {
            name.push_str(&format!(", number {nth}"));
        }
        name
    }

    fn shared_name(&self) -> String {
        match self.place() {
            Some(place) => format!("comment by {} on {place}", self.author()),
            None => format!("review by {}", self.author()),
        }
    }
}

impl CommentSummary {
    pub(super) fn of(activity: &PullRequestActivity) -> Self {
        let mut outstanding: Vec<_> = activity
            .review_threads
            .iter()
            .filter(|thread| !thread.is_resolved && !thread.comments.is_empty())
            .map(OutstandingComment::thread)
            .chain(changes_requested(&activity.comments))
            .collect();
        outstanding.sort_by_key(OutstandingComment::created_at);
        number_namesakes(&mut outstanding);
        CommentSummary {
            partial: activity.comments_truncated
                || activity.review_threads_truncated == Some(true)
                || outstanding.iter().any(|comment| comment.unread > 0),
            outstanding,
        }
    }
}

/// Two comments on one line by one person need names that tell them apart.
fn number_namesakes(outstanding: &mut [OutstandingComment]) {
    let mut total: HashMap<String, usize> = HashMap::new();
    for comment in &*outstanding {
        *total.entry(comment.shared_name()).or_default() += 1;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for comment in outstanding {
        let name = comment.shared_name();
        if total[&name] > 1 {
            let nth = seen.entry(name).or_default();
            *nth += 1;
            comment.nth = Some(*nth);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Approved,
    ChangesRequested,
    Dismissed,
}

/// `pullRequestReviewOutcome`: hosts spell verdicts differently; a plain comment is none.
fn verdict(state: &str) -> Option<Verdict> {
    match state.trim().to_lowercase().replace('_', "-").as_str() {
        "approved" => Some(Verdict::Approved),
        "changes-requested" => Some(Verdict::ChangesRequested),
        "dismissed" => Some(Verdict::Dismissed),
        _ => None,
    }
}

/// The latest verdict of each reviewer (`latestPullRequestReviewOutcomes`), where it asks for
/// changes and says something.
fn changes_requested(comments: &[PullRequestComment]) -> Vec<OutstandingComment> {
    let mut latest: BTreeMap<String, (Verdict, &PullRequestComment)> = BTreeMap::new();
    for review in comments {
        if review.kind != PullRequestCommentKind::Review {
            continue;
        }
        let Some(verdict) = review.review_state.as_deref().and_then(verdict) else {
            continue;
        };
        let reviewer = match &review.author {
            Some(author) => author.login.clone(),
            // Deleted accounts can't be told apart.
            None => format!("ghost:{}", review.id),
        };
        // Hosts can return reviews out of order.
        let older = latest.get(&reviewer).is_some_and(|(_, current)| {
            instant(&current.created_at)
                .zip(instant(&review.created_at))
                .is_some_and(|(current, new)| current > new)
        });
        if !older {
            latest.insert(reviewer, (verdict, review));
        }
    }
    latest
        .into_values()
        .filter(|(verdict, _)| *verdict == Verdict::ChangesRequested)
        .filter_map(|(_, review)| {
            let remark = Remark::new(review.author.as_ref(), &review.body);
            remark.text.is_some().then(|| OutstandingComment {
                kind: OutstandingKind::ChangesRequested(review.clone()),
                remarks: vec![remark],
                unread: 0,
                nth: None,
            })
        })
        .collect()
}

/// Times may carry any UTC offset, so they are compared as instants, not as text.
fn instant(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}
