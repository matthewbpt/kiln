//! Worktrees made and removed by worktrunk (`wt`, <https://worktrunk.dev>), so that its
//! worktree-path template and the repository's and user's worktrunk hooks apply.
//!
//! Hooks worktrunk has not been told to trust fail the command with worktrunk's own message
//! (`wt config approvals add`); we never pass `--yes`.
//!
//! Hooks often need what the user's interactive shell sets up (`nvm`, a registry token), which a
//! server started from a GUI does not have; a [`WorktrunkShell`] runs `wt` somewhere that has it.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;

use serde::Deserialize;
use tokio::process::Command;

use crate::error::{GitError, Result};
use crate::git::{Git, INHERITED_REPO_ENV};

/// How to run worktrunk.
#[derive(Clone)]
pub struct Worktrunk {
    /// The `wt` binary.
    pub program: PathBuf,
    /// A user config to use instead of worktrunk's own (`wt --config`); `None` in normal use.
    pub user_config: Option<PathBuf>,
    /// Where `wt` runs; `None` runs it as a child of this process, with its environment.
    pub shell: Option<Arc<dyn WorktrunkShell>>,
}

impl Default for Worktrunk {
    fn default() -> Self {
        Self {
            program: PathBuf::from("wt"),
            user_config: None,
            shell: None,
        }
    }
}

impl std::fmt::Debug for Worktrunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worktrunk")
            .field("program", &self.program)
            .field("user_config", &self.user_config)
            .field("shell", &self.shell.is_some())
            .finish()
    }
}

impl PartialEq for Worktrunk {
    fn eq(&self, other: &Self) -> bool {
        self.program == other.program
            && self.user_config == other.user_config
            && match (&self.shell, &other.shell) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Eq for Worktrunk {}

/// Runs a `wt` command line (`argv[0]` is the program) in `cwd` somewhere other than this
/// process: the server's runs it in the thread's terminal, so the user's shell sets up its
/// environment. `stdout` must be what `wt` printed there alone; `stderr` is what explains a
/// failure.
pub trait WorktrunkShell: Send + Sync {
    fn run<'a>(
        &'a self,
        cwd: &'a Path,
        argv: &'a [OsString],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<WorktrunkRun>> + Send + 'a>>;
}

/// How a `wt` command went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktrunkRun {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

/// `wt switch --format json`.
#[derive(Debug, Deserialize)]
struct Switched {
    path: PathBuf,
    #[serde(default)]
    created_branch: bool,
}

impl Worktrunk {
    async fn run(&self, repo: &Path, args: &[&str]) -> Result<WorktrunkRun> {
        let mut argv: Vec<OsString> = vec![self.program.clone().into()];
        if let Some(config) = &self.user_config {
            argv.extend(["--config".into(), config.into()]);
        }
        argv.extend(["-C".into(), repo.into()]);
        argv.extend(args.iter().map(OsString::from));
        if let Some(shell) = &self.shell {
            return shell.run(repo, &argv).await.map_err(|e| {
                GitError::Invalid(format!(
                    "could not run worktrunk ({}): {e}",
                    self.program.display()
                ))
            });
        }
        let mut cmd = Command::new(&self.program);
        cmd.args(&argv[1..])
            .current_dir(repo)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // A shell's `wt` wrapper would otherwise have us write it a directory to change to.
            .env_remove("WORKTRUNK_DIRECTIVE_CD_FILE")
            .env("GIT_TERMINAL_PROMPT", "0");
        for key in INHERITED_REPO_ENV {
            cmd.env_remove(key);
        }
        let out = cmd.output().await.map_err(|e| {
            GitError::Invalid(format!(
                "could not run worktrunk ({}): {e}",
                self.program.display()
            ))
        })?;
        Ok(WorktrunkRun {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            code: out.status.code(),
        })
    }

    fn error(repo: &Path, args: &[&str], ran: WorktrunkRun) -> GitError {
        GitError::Worktrunk {
            args: args.join(" "),
            cwd: repo.to_path_buf(),
            code: ran.code,
            stderr: ran.stderr.trim().to_string(),
        }
    }

    /// `wt switch`: a worktree for `branch` (a new branch from `base` when given) wherever the
    /// worktree-path template puts it, with the `pre-start` hooks done. A worktree left behind by
    /// a failure (a failing hook) is removed again, with its branch when worktrunk made it.
    pub(crate) async fn switch(
        &self,
        repo: &Path,
        branch: &str,
        base: Option<&str>,
    ) -> Result<PathBuf> {
        let mut args = vec!["switch"];
        if let Some(base) = base {
            args.extend(["--create", "--base", base]);
        }
        args.extend(["--no-cd", "--format", "json", branch]);
        let ran = self.run(repo, &args).await?;
        // The result is printed even when a later step (a hook) fails.
        let switched = serde_json::from_str::<Switched>(ran.stdout.trim()).ok();
        if ran.code == Some(0) {
            return switched.map(|s| s.path).ok_or_else(|| {
                GitError::Invalid(format!(
                    "worktrunk printed no worktree for {branch}: {}",
                    ran.stdout.trim()
                ))
            });
        }
        if let Some(left) = switched {
            let git = Git::new(repo);
            let path = left.path.to_string_lossy().into_owned();
            if let Err(error) = git
                .run(["worktree", "remove", "--force", "--", path.as_str()])
                .await
            {
                tracing::warn!(%error, "could not remove the worktree of a failed `wt switch`");
            } else if left.created_branch
                && let Err(error) = git.run(["branch", "-D", "--", branch]).await
            {
                tracing::warn!(%error, "could not delete the branch of a failed `wt switch`");
            }
        }
        Err(Self::error(repo, &args, ran))
    }

    /// `wt remove`, waiting for it and keeping the branch (`vcs.removeWorktree` never deletes
    /// one). `--force` makes worktrunk save uncommitted changes under `refs/wt-backup/`.
    pub(crate) async fn remove(&self, repo: &Path, path: &str, force: bool) -> Result<()> {
        let mut args = vec!["remove", "--foreground", "--no-delete-branch"];
        if force {
            args.push("--force");
        }
        args.extend(["--format", "json", path]);
        let ran = self.run(repo, &args).await?;
        if ran.code == Some(0) {
            Ok(())
        } else {
            Err(Self::error(repo, &args, ran))
        }
    }
}
