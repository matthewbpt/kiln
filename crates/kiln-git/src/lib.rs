//! Git operations for T3: worktrees, `t3.json`, project scripts, checkpoints and repository
//! identity. Everything shells out to the `git` CLI.

pub mod actions;
pub mod checkpoint;
pub mod clone;
pub mod error;
mod git;
pub mod identity;
pub mod project_file;
pub mod repo;
pub mod scripts;
pub mod worktree;
mod worktrunk;

pub use error::{GitError, Result};
