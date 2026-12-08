//! Thin wrapper over the `git` CLI.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::error::{GitError, Result};

/// Environment variables a parent git (e.g. running us from a hook) may leak into children.
pub(crate) const INHERITED_REPO_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

pub(crate) struct Output {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

#[derive(Clone)]
pub(crate) struct Git {
    cwd: PathBuf,
    env: Vec<(String, String)>,
}

impl Git {
    pub fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            env: Vec::new(),
        }
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn env(mut self, key: &str, value: impl Into<String>) -> Self {
        self.env.push((key.to_string(), value.into()));
        self
    }

    pub(crate) fn command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.cwd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for key in INHERITED_REPO_ENV {
            cmd.env_remove(key);
        }
        // A repository's own `core.fsmonitor` would run a program of its choosing.
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.fsmonitor")
            .env("GIT_CONFIG_VALUE_0", "false");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Run and return the output whatever the exit code.
    pub async fn output<I, S>(&self, args: I, stdin: Option<&[u8]>) -> Result<Output>
    where
        I: IntoIterator<Item = S> + Clone,
        S: AsRef<OsStr>,
    {
        let mut cmd = self.command(args);
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn()?;
        if let Some(input) = stdin {
            let mut pipe = child.stdin.take().expect("stdin piped");
            pipe.write_all(input).await?;
            drop(pipe);
        }
        let out = child.wait_with_output().await?;
        Ok(Output {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            code: out.status.code(),
        })
    }

    /// Run, handing every line git prints to `on_line` as it arrives (`false` for stdout, `true`
    /// for stderr), and return the output whatever the exit code. Hooks print here.
    pub async fn output_lines<I, S>(
        &self,
        args: I,
        mut on_line: impl FnMut(bool, String) + Send,
    ) -> Result<Output>
    where
        I: IntoIterator<Item = S> + Clone,
        S: AsRef<OsStr>,
    {
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let mut child = self.command(args).spawn()?;
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout piped")).lines();
        let mut stderr = BufReader::new(child.stderr.take().expect("stderr piped")).lines();
        let (mut out, mut err) = (String::new(), String::new());
        let (mut stdout_open, mut stderr_open) = (true, true);
        while stdout_open || stderr_open {
            tokio::select! {
                line = stdout.next_line(), if stdout_open => match line? {
                    Some(line) => {
                        out.push_str(&line);
                        out.push('\n');
                        on_line(false, line);
                    }
                    None => stdout_open = false,
                },
                line = stderr.next_line(), if stderr_open => match line? {
                    Some(line) => {
                        err.push_str(&line);
                        err.push('\n');
                        on_line(true, line);
                    }
                    None => stderr_open = false,
                },
            }
        }
        let status = child.wait().await?;
        Ok(Output {
            stdout: out,
            stderr: err,
            code: status.code(),
        })
    }

    /// Run and return stdout, failing on a non-zero exit.
    pub async fn run<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S> + Clone,
        S: AsRef<OsStr>,
    {
        let out = self.output(args.clone(), None).await?;
        if out.success() {
            Ok(out.stdout)
        } else {
            Err(self.error(args, out))
        }
    }

    pub fn error<I, S>(&self, args: I, out: Output) -> GitError
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        GitError::Command {
            args: args
                .into_iter()
                .map(|a| a.as_ref().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" "),
            cwd: self.cwd.clone(),
            code: out.code,
            stderr: out.stderr.trim().to_string(),
        }
    }
}

/// Strip the single trailing LF git appends; other whitespace belongs to the value.
pub(crate) fn line(stdout: &str) -> &str {
    stdout.strip_suffix('\n').unwrap_or(stdout)
}
