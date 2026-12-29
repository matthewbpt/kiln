//! A thread's agent terminal: a program the server runs itself, directly rather than through a
//! shell, under the reserved [`AGENT_TERMINAL_ID`]. Clients see and use it like any terminal;
//! starting and ending it is up to the server alone. The provider supervisor looks after the
//! program, so that what a crash leaves behind is ended at the next start.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kiln_protocol::terminal::{AGENT_TERMINAL_ID, TerminalSessionStatus};
use kiln_providers::transport::LaunchSpec;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use super::{
    DEFAULT_COLS, DEFAULT_ROWS, Grid, ManagerOptions, Session, TerminalManager, assert_valid_cwd,
    key, resolve_executable, shared_grid, spawn_env,
};
use crate::terminal::history::TitleScanner;
use crate::terminal::pty::{Pty, PtyEvent, SpawnSpec};

/// The program to run in a thread's agent terminal.
#[derive(Debug, Clone)]
pub struct AgentLaunch {
    pub thread_id: String,
    /// What clients call the terminal.
    pub label: String,
    /// The thread's worktree, if it has one.
    pub worktree_path: Option<String>,
    /// The program. Its environment comes on top of the one terminals start from.
    pub spec: LaunchSpec,
}

/// How an agent's program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentExit {
    /// By itself, or by someone other than Kiln. `signal` is 0 when no signal ended it.
    Exited { code: i32, signal: i32 },
    /// Kiln ended it: the agent was stopped or closed, or the server is stopping.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentStartError {
    /// The thread's program still runs, or is still being ended.
    #[error("The thread's agent is already running")]
    AlreadyRunning,
    #[error("{0}")]
    Failed(String),
}

/// What an agent's terminal tells of, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentNews {
    /// The program gave its terminal a new title.
    Title(String),
    /// Someone typed in it.
    Typed,
}

/// A program that was started. Dropping this leaves it running.
#[derive(Debug)]
pub struct AgentRun {
    pub pid: u32,
    news: Option<UnboundedReceiver<AgentNews>>,
    exit: oneshot::Receiver<AgentExit>,
}

impl AgentRun {
    /// What its terminal tells of, for the first who asks. Ends once the terminal is taken away or
    /// used again.
    pub fn news(&mut self) -> Option<UnboundedReceiver<AgentNews>> {
        self.news.take()
    }

    /// Waits for the program to end. By then its terminal shows it as exited, and the thread's
    /// agent can be started again.
    pub async fn exited(self) -> AgentExit {
        // Nobody left to say so: the server has stopped.
        self.exit.await.unwrap_or(AgentExit::Stopped)
    }
}

/// What a session keeps about its agent, from one launch to the next.
pub(super) struct Agent {
    pub(super) label: String,
    spec: LaunchSpec,
    stopped: Arc<AtomicBool>,
    /// Taken by the task that follows the program.
    pub(super) on_exit: Option<ExitNotice>,
    /// Nobody listening is fine.
    news: UnboundedSender<AgentNews>,
    titles: Titles,
}

/// Finds the titles in the program's output.
#[derive(Default)]
struct Titles {
    scanner: TitleScanner,
    last: String,
}

/// Tells an [`AgentRun`] of its end.
pub(super) struct ExitNotice {
    to: oneshot::Sender<AgentExit>,
    stopped: Arc<AtomicBool>,
}

impl ExitNotice {
    pub(super) fn send(self, code: i32, signal: i32) {
        // Nobody waiting is fine.
        let _ = self.to.send(if self.stopped.load(Ordering::SeqCst) {
            AgentExit::Stopped
        } else {
            AgentExit::Exited { code, signal }
        });
    }
}

impl Agent {
    pub(super) fn on_output(&mut self, text: &str) {
        for title in self.titles.scanner.push(text) {
            if title != self.titles.last {
                self.titles.last.clone_from(&title);
                let _ = self.news.send(AgentNews::Title(title));
            }
        }
    }

    /// A client wrote `data` to the terminal, other than in answer to the program.
    pub(super) fn on_input(&self, data: &str) {
        // The focus and the mouse are reported without anyone typing.
        let reported = matches!(data, "\u{1b}[I" | "\u{1b}[O") || data.starts_with("\u{1b}[<");
        if !data.is_empty() && !reported {
            let _ = self.news.send(AgentNews::Typed);
        }
    }

    /// The end of the program, from here on, is Kiln's doing.
    pub(super) fn mark_stopped(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub(super) fn spawn(
        &self,
        session: &Session,
        options: &ManagerOptions,
    ) -> Result<(Pty, UnboundedReceiver<PtyEvent>), String> {
        let base: Vec<_> = options
            .base_env
            .iter()
            .filter(|(name, _)| !self.spec.env_remove.contains(name))
            .cloned()
            .collect();
        let own = self.spec.env.iter().cloned().collect();
        let env = spawn_env(&base, Some(&own), &session.thread_id);
        let program = self.spec.program.display().to_string();
        let failed = |why: &str| format!("Failed to start {program}: {why}");
        let path = resolve_executable(&program, &env)
            .ok_or_else(|| failed("no such program, or it is not executable"))?;
        Pty::spawn_supervised(
            &SpawnSpec {
                program: path.display().to_string(),
                args: self.spec.args.clone(),
                cwd: self.spec.cwd.clone(),
                env,
                cols: session.cols,
                rows: session.rows,
            },
            &options.processes,
        )
        .map_err(|error| failed(&error.to_string()))
    }
}

impl TerminalManager {
    /// Runs a program in the thread's [`AGENT_TERMINAL_ID`], in place of one that has ended.
    /// At most one runs at a time, whoever asks. A program that cannot start leaves a terminal
    /// that says why; a missing folder leaves things as they were.
    pub fn start_agent(&self, launch: AgentLaunch) -> Result<AgentRun, AgentStartError> {
        let AgentLaunch {
            thread_id,
            label,
            worktree_path,
            spec,
        } = launch;
        let cwd = spec.cwd.display().to_string();
        assert_valid_cwd(&cwd).map_err(|error| AgentStartError::Failed(error.to_string()))?;
        let key = key(&thread_id, AGENT_TERMINAL_ID);
        let mut state = self.lock();
        if state.shut_down || state.closed_idle {
            return Err(AgentStartError::Failed("Kiln is shutting down".into()));
        }
        let before = state.sessions.get(&key);
        if before.is_some_and(|session| session.process.is_some()) {
            return Err(AgentStartError::AlreadyRunning);
        }
        // Whoever is attached sets the size; else it stays what it was.
        let grid = shared_grid(&state, &key)
            .or(before.map(|session| Grid {
                cols: session.cols,
                rows: session.rows,
            }))
            .unwrap_or(Grid {
                cols: DEFAULT_COLS,
                rows: DEFAULT_ROWS,
            });
        // Attached clients drop events they have already seen, so the count goes on.
        let sequence = before.map_or(0, |session| session.sequence);
        let (to, exit) = oneshot::channel();
        let (news_to, news) = unbounded_channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let session = Session {
            sequence,
            agent: Some(Agent {
                label,
                spec,
                stopped: stopped.clone(),
                on_exit: Some(ExitNotice { to, stopped }),
                news: news_to,
                titles: Titles::default(),
            }),
            ..Session::new(&key, cwd, worktree_path, grid, &self.inner.options)
        };
        state.closed.remove(&key);
        state.sessions.insert(key.clone(), session);
        self.inner.start_session(&mut state, &key);
        let session = &state.sessions[&key];
        match session.pid {
            Some(pid) => Ok(AgentRun {
                pid,
                news: Some(news),
                exit,
            }),
            None => {
                debug_assert_eq!(session.status, TerminalSessionStatus::Error);
                let why = session.startup_error.clone().unwrap_or_default();
                Err(AgentStartError::Failed(why))
            }
        }
    }

    /// Whether the thread's program runs and nothing has started to end it.
    pub fn agent_running(&self, thread_id: &str) -> bool {
        let state = self.lock();
        let session = state.sessions.get(&key(thread_id, AGENT_TERMINAL_ID));
        session.is_some_and(|session| {
            let stopped = |agent: &Agent| agent.stopped.load(Ordering::SeqCst);
            session.process.is_some() && !session.agent.as_ref().is_some_and(stopped)
        })
    }

    /// How many threads' programs run.
    pub fn running_agents(&self) -> usize {
        let state = self.lock();
        let sessions = state.sessions.values();
        sessions
            .filter(|session| session.agent.is_some() && session.running())
            .count()
    }

    /// Starts to end the thread's program, if it runs, and returns. Its terminal stays, showing
    /// the last output, and [`AgentRun::exited`] says when the program is gone.
    pub fn stop_agent(&self, thread_id: &str) {
        let state = self.lock();
        if let Some(session) = state.sessions.get(&key(thread_id, AGENT_TERMINAL_ID))
            && let (Some(process), Some(agent)) = (&session.process, &session.agent)
        {
            agent.mark_stopped();
            process.end();
        }
    }

    /// Like [`Self::stop_agent`], and takes the terminal and its output away at once.
    pub fn close_agent(&self, thread_id: &str) {
        let mut state = self.lock();
        self.inner
            .close_session(&mut state, &key(thread_id, AGENT_TERMINAL_ID));
    }
}
