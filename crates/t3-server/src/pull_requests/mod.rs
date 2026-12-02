//! Pull request tracking: what a thread's links say about their pull requests, kept fresh from
//! the code host. See `docs/reference/pull-requests.md`.
//!
//! - [`SourceControl`] is the seam to the host: [`GhCli`] in production, [`FakeSourceControl`]
//!   in tests.
//! - [`PullRequestSync`] reads linked pull requests on T3's cadences, finds each branch's pull
//!   request, links the ones an agent opens from a shell, and answers `pullRequests.*` RPCs.

mod created;
mod discovery;
pub mod fake;
mod gh;
mod rpc;
mod source;
mod sync;

pub use created::{CreatedPullRequest, pull_requests_created_by};
pub use fake::{FakeSourceControl, summary as fake_summary};
pub use gh::GhCli;
pub(crate) use rpc::register;
pub use source::{
    Availability, BranchPullRequest, NewPullRequest, OpenPullRequest, PullRequestSummary,
    SourceControl, SourceError,
};
pub use sync::{
    PullRequestSync, QUIET_AFTER, QUIET_SYNC_INTERVAL, SLOW_SYNC_INTERVAL, Scope, SweepReport,
};
