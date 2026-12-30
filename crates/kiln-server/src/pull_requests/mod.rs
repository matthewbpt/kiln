//! Pull request tracking: what a thread's links say about their pull requests, kept fresh from
//! the code host. See `docs/reference/pull-requests.md`.
//!
//! - [`SourceControl`] is the seam to the host: [`GhCli`] in production, [`FakeSourceControl`]
//!   in tests.
//! - [`PullRequestSync`] reads linked pull requests on T3's cadences, finds each branch's pull
//!   request, links the ones an agent opens from a shell, and answers `pullRequests.*` RPCs.
//! - [`PullRequestWatcher`] reads watched pull requests and wakes their agents with the news.

mod created;
mod discovery;
pub mod fake;
mod gh;
mod gh_activity;
mod gh_facts;
mod gh_issues;
mod gh_watch;
mod reads;
mod rpc;
mod source;
mod sync;
mod watch;
mod watch_calls;

pub use created::{Closes, CreatedPullRequest, pull_requests_closed_by, pull_requests_created_by};
pub use fake::{
    FakeSourceControl, IssueWrite, activity as fake_activity, facts as fake_facts,
    issue_read as fake_issue_read, summary as fake_summary,
};
pub use gh::GhCli;
pub use gh_activity::parse_activity;
pub use reads::PullRequestReads;
pub(crate) use rpc::register;
pub use source::{
    ActivityRead, Availability, BranchPullRequest, CreatedIssue, IssueQuery, IssueRead,
    IssueTarget, NewIssue, NewPullRequest, OpenPullRequest, PullRequestSummary, SourceControl,
    SourceError, WatchDetail,
};
pub use sync::{
    PullRequestSync, QUIET_AFTER, QUIET_SYNC_INTERVAL, SLOW_SYNC_INTERVAL, Scope, SweepReport,
};
pub use watch::{PullRequestWatcher, WATCH_SWEEP_INTERVAL, WatchPassReport};
pub use watch_calls::{WatchCall, WatchCalls};
