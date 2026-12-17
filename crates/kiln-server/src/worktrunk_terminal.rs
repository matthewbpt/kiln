//! worktrunk in a thread's terminal. A server started from the desktop app has a bare
//! environment, but worktrunk's hooks (`yarn`, a private registry token, `nvm`) usually need what
//! the user's interactive shell sets up. So for a thread, `wt` runs in that thread's terminal
//! `worktrunk`: the user's shell, started as for any terminal (its rc files load), where the
//! user can also read what the hooks printed.

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::LazyLock;

use kiln_git::worktree::{WorktrunkRun, WorktrunkShell};
use kiln_protocol::terminal::{
    TerminalAttachStreamEvent as Event, TerminalObserveInput, TerminalOpenInput, TerminalWriteInput,
};
use regex::Regex;

use crate::terminal::TerminalManager;

/// The thread terminal `wt` runs in.
pub(crate) const TERMINAL_ID: &str = "worktrunk";

/// Lines of the terminal a failure reports.
const TAIL_LINES: usize = 20;

/// Runs `wt` in one thread's `worktrunk` terminal.
pub(crate) struct ThreadTerminalShell {
    terminals: TerminalManager,
    thread_id: String,
}

impl ThreadTerminalShell {
    pub(crate) fn new(terminals: TerminalManager, thread_id: impl Into<String>) -> Self {
        Self {
            terminals,
            thread_id: thread_id.into(),
        }
    }

    fn observe(&self) -> std::io::Result<crate::terminal::Subscription> {
        self.terminals
            .observe(TerminalObserveInput {
                thread_id: self.thread_id.clone(),
                terminal_id: TERMINAL_ID.into(),
                supports_snapshot_sequence_state: None,
            })
            .map_err(|e| std::io::Error::other(format!("{e:?}")))
    }

    async fn run_in_terminal(
        &self,
        cwd: &Path,
        argv: &[OsString],
    ) -> std::io::Result<WorktrunkRun> {
        let out = tempfile::NamedTempFile::new()?;
        // A terminal that ran an earlier command has exited; opening it starts a fresh shell.
        self.terminals
            .open(TerminalOpenInput {
                thread_id: self.thread_id.clone(),
                terminal_id: TERMINAL_ID.into(),
                cwd: cwd.display().to_string(),
                worktree_path: None,
                cols: None,
                rows: None,
                env: None,
                provider_instance_id: None,
                stop_on_settle: None,
            })
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
        let mut events = self.observe()?;
        // `command` skips a shell function of the same name (worktrunk's shell integration
        // wraps `wt` in one). No stdin, so worktrunk refuses rather than waits on an approval
        // prompt nobody may be watching. The shell exits with `wt`'s status.
        let line = format!(
            "command {} > {} < /dev/null; exit $?\r",
            argv.iter()
                .map(|arg| quote(arg))
                .collect::<Vec<_>>()
                .join(" "),
            quote(out.path().as_os_str()),
        );
        self.terminals
            .write(
                &TerminalWriteInput {
                    thread_id: self.thread_id.clone(),
                    terminal_id: TERMINAL_ID.into(),
                    data: line,
                    bracketed_paste: None,
                    plain_write: None,
                    binary: None,
                    reply: None,
                    expected_pid: None,
                },
                None,
            )
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
        let code = loop {
            match events.next().await {
                Some(Event::Exited { exit_code, .. }) => break exit_code,
                Some(Event::Closed { .. }) | None => {
                    return Err(std::io::Error::other(
                        "the thread's worktrunk terminal was closed before wt finished",
                    ));
                }
                Some(Event::Error { message, .. }) => {
                    return Err(std::io::Error::other(message));
                }
                Some(_) => {}
            }
        };
        let history = match self.observe()?.next().await {
            Some(Event::Snapshot { snapshot }) => snapshot.history,
            _ => String::new(),
        };
        Ok(WorktrunkRun {
            stdout: std::fs::read_to_string(out.path())?,
            stderr: tail(&history),
            code,
        })
    }
}

impl WorktrunkShell for ThreadTerminalShell {
    fn run<'a>(
        &'a self,
        cwd: &'a Path,
        argv: &'a [OsString],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<WorktrunkRun>> + Send + 'a>> {
        Box::pin(self.run_in_terminal(cwd, argv))
    }
}

/// `arg` as one POSIX shell word.
fn quote(arg: &OsStr) -> String {
    format!("'{}'", arg.to_string_lossy().replace('\'', r"'\''"))
}

/// The last lines a terminal showed, as plain text.
fn tail(history: &str) -> String {
    static CONTROL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][0-9A-Za-z]|\x1b[=>78]|[\x00-\x08\x0b-\x1f\x7f]")
            .unwrap()
    });
    let history = history.replace("\r\n", "\n");
    let plain = CONTROL.replace_all(&history, "");
    let lines: Vec<&str> = plain
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n")
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::*;
    use crate::terminal::{ManagerOptions, TerminalManager};

    /// Terminals whose zsh reads its rc files from `dir`, where `.zshrc` sets `KILN_RC_TOKEN`,
    /// which the server's environment lacks. `None` without zsh.
    fn terminals(dir: &Path) -> Option<TerminalManager> {
        if !Path::new("/bin/zsh").exists() {
            eprintln!("skipping: no /bin/zsh");
            return None;
        }
        std::fs::write(dir.join(".zshrc"), "export KILN_RC_TOKEN=from-rc\n").unwrap();
        // Ubuntu's /etc/zsh/zshrc runs compinit, which asks a question, and so eats the command,
        // when a system completion directory is writable by others (GitHub's runners).
        std::fs::write(dir.join(".zshenv"), "skip_global_compinit=1\n").unwrap();
        let base_env = std::env::vars()
            .filter(|(key, _)| !["KILN_RC_TOKEN", "SHELL", "ZDOTDIR"].contains(&key.as_str()))
            .chain([
                ("SHELL".to_owned(), "/bin/zsh".to_owned()),
                ("ZDOTDIR".to_owned(), dir.display().to_string()),
            ])
            .collect();
        Some(TerminalManager::new(ManagerOptions {
            base_env,
            ..ManagerOptions::default()
        }))
    }

    fn argv(script: &str) -> Vec<OsString> {
        ["sh", "-c", script].map(OsString::from).to_vec()
    }

    #[tokio::test]
    async fn a_command_runs_in_the_threads_terminal_with_the_shells_environment() {
        let dir = tempfile::tempdir().unwrap();
        let Some(terminals) = terminals(dir.path()) else {
            return;
        };
        let shell = ThreadTerminalShell::new(terminals.clone(), "thread-1");

        let ran = shell
            .run(dir.path(), &argv("printf '%s' \"$KILN_RC_TOKEN\""))
            .await
            .unwrap();
        assert_eq!(ran.code, Some(0), "{ran:?}");
        assert_eq!(ran.stdout, "from-rc");

        // A failure says what it printed; the terminal stays on the thread to read.
        let ran = shell
            .run(
                dir.path(),
                &argv("echo 'it broke: it is O'\\''Brien' >&2; exit 3"),
            )
            .await
            .unwrap();
        assert_eq!(ran.code, Some(3), "{ran:?}");
        assert!(ran.stderr.contains("it broke: it is O'Brien"), "{ran:?}");
        assert!(!ran.stderr.contains('\x1b'), "{ran:?}");
        let mut seen = terminals
            .observe(kiln_protocol::terminal::TerminalObserveInput {
                thread_id: "thread-1".into(),
                terminal_id: TERMINAL_ID.into(),
                supports_snapshot_sequence_state: None,
            })
            .unwrap();
        assert!(matches!(
            seen.next().await,
            Some(kiln_protocol::terminal::TerminalAttachStreamEvent::Snapshot { .. })
        ));
    }
}
