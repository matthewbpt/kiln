use std::path::PathBuf;

/// Errors from kiln-git operations.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("failed to spawn git: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("`git {args}` in {cwd} exited with {code:?}: {stderr}")]
    Command {
        args: String,
        cwd: PathBuf,
        code: Option<i32>,
        stderr: String,
    },
    #[error("`wt {args}` in {cwd} exited with {code:?}: {stderr}")]
    Worktrunk {
        args: String,
        cwd: PathBuf,
        code: Option<i32>,
        stderr: String,
    },
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, GitError>;
