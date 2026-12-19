//! Issue tracking: reads and writes of a project's GitHub issues, and the `issues.*` RPCs and
//! MCP tools over them. See `fa800c2:docs/reference/pull-requests.md` §9.
//!
//! - [`IssueService`] answers through the [`crate::pull_requests::SourceControl`] seam (`gh` in
//!   production, [`crate::pull_requests::FakeSourceControl`] in tests), keeps a read for 30 s
//!   (T3's `DETAIL_CACHE_TTL`), and backs off a failing read the way pull request refresh does.
//! - Thread links never refresh: a link keeps the title it was made with, and whatever shows
//!   its live state (the sidebar badge, the hover card) reads `issues.detail`.

mod rpc;
mod service;

pub(crate) use rpc::register;
pub use service::{
    IssueError, IssueRef, IssueService, ListInput, ProjectScope, Resolved, SLOW_READ_BACKOFF,
};
