//! Git operations for T3: worktrees, `t3.json`, project scripts, checkpoints and repository
//! identity. Everything shells out to the `git` CLI.

pub mod error;
mod git;
pub mod identity;
pub mod worktree;

pub use error::{GitError, Result};
