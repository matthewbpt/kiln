//! The terminal sessions of one server (T3's `TerminalManager`): a PTY per `(threadId,
//! terminalId)`, its replay history, its viewers and the events clients stream.
//!
//! All state lives behind one mutex that is never held across an `await`. Events are published to
//! a broadcast channel while the lock is held, and a subscriber takes its snapshot and subscribes
//! under the same lock, so a stream never misses or repeats an event.

pub mod agent;

use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::stream::BoxStream;
use kiln_protocol::terminal::{
    AGENT_TERMINAL_ID, TERMINAL_BRACKETED_PASTE_END, TERMINAL_BRACKETED_PASTE_START,
    TerminalAttachInput, TerminalAttachStreamEvent as Event, TerminalClearInput,
    TerminalCloseInput, TerminalError, TerminalMetadataStreamEvent as MetadataEvent,
    TerminalObserveInput, TerminalOpenInput, TerminalResizeInput, TerminalSessionSnapshot,
    TerminalSessionStatus, TerminalSummary, TerminalWriteInput, WritePhase,
};
use kiln_protocol::time::Timestamp;
use kiln_providers::process::{Processes, Supervisor};
use tokio::sync::broadcast;
use tokio::sync::mpsc::UnboundedReceiver;

use super::history::{
    DEFAULT_BYTE_LIMIT, DEFAULT_LINE_LIMIT, History, Sanitizer, Utf8Stream, retain_tail,
};
use super::pty::{Pty, PtyEvent, SpawnSpec};

const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 30;
/// Events a slow stream may fall behind by before it resynchronises from a fresh snapshot.
const EVENT_BACKLOG: usize = 4_096;
/// How often shells are checked for a command running in the foreground.
const SUBPROCESS_POLL: Duration = Duration::from_secs(1);
/// A split paste whose sender went quiet is closed after this long.
const PASTE_IDLE: Duration = Duration::from_secs(15);
/// How long after input a shell may still be about to run it.
const JUST_TOUCHED: Duration = Duration::from_secs(2);

type Key = (String, String);

fn key(thread_id: &str, terminal_id: &str) -> Key {
    (thread_id.to_owned(), terminal_id.to_owned())
}

#[derive(Debug, Clone)]
pub struct ManagerOptions {
    /// The environment shells inherit (minus what T3 filters out).
    pub base_env: Vec<(String, String)>,
    pub history_lines: usize,
    pub history_bytes: usize,
    /// How long a hung-up shell has before it is killed.
    pub kill_grace: Duration,
    /// Exited or failed sessions kept for reattaching.
    pub max_inactive: usize,
    /// Looks after the programs of [`TerminalManager::start_agent`]. The default records nothing.
    pub processes: Supervisor,
}

impl Default for ManagerOptions {
    fn default() -> Self {
        ManagerOptions {
            base_env: std::env::vars().collect(),
            history_lines: DEFAULT_LINE_LIMIT,
            history_bytes: DEFAULT_BYTE_LIMIT,
            kill_grace: Duration::from_secs(1),
            max_inactive: 128,
            processes: Supervisor::default(),
        }
    }
}

#[derive(Clone)]
pub struct TerminalManager {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
    manager_id: String,
    options: ManagerOptions,
    polling: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct State {
    sessions: HashMap<Key, Session>,
    /// Terminals closed since they last started, for `resume` attaches.
    closed: HashSet<Key>,
    viewers: HashMap<Key, HashMap<String, Viewer>>,
    next_generation: u64,
    /// Set by [`TerminalManager::shutdown`]: no agent starts any more.
    shut_down: bool,
    /// Set by [`TerminalManager::close_if_idle`]: nothing starts in a terminal any more.
    closed_idle: bool,
}

struct Viewer {
    streams: u32,
    grid: Option<Grid>,
    answers_queries: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Grid {
    cols: u16,
    rows: u16,
}

struct Paste {
    owner: String,
    bracketed: bool,
    last_write: Instant,
    trailing: String,
}

struct Session {
    thread_id: String,
    terminal_id: String,
    cwd: String,
    worktree_path: Option<String>,
    status: TerminalSessionStatus,
    pid: Option<u32>,
    history: History,
    sanitizer: Sanitizer,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
    updated_at: String,
    sequence: u64,
    cols: u16,
    rows: u16,
    process: Option<Pty>,
    /// Tells a process's events from those of the one it replaced.
    generation: u64,
    runtime_env: Option<BTreeMap<String, String>>,
    startup_error: Option<String>,
    has_running_subprocess: bool,
    child_label: Option<String>,
    paste: Option<Paste>,
    /// When it was started or last typed in.
    touched: Instant,
    /// Closed when its thread settles (`stopOnSettle`, a project script's dev server, say).
    stop_on_settle: bool,
    /// Set for the terminal the server runs a program in, rather than a shell.
    agent: Option<agent::Agent>,
}

fn now() -> String {
    Timestamp::from(chrono::Utc::now()).to_string()
}

/// `getTerminalLabel`: `term-3` reads as "Terminal 3".
fn default_label(terminal_id: &str) -> String {
    let lower = terminal_id.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("terminal-")
        .or_else(|| lower.strip_prefix("term-"));
    if let Some(rest) = rest {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let suffix = &rest[digits.len()..];
        let uuid_suffix = suffix.is_empty()
            || (suffix.len() == 37
                && suffix.starts_with('-')
                && suffix[1..].chars().enumerate().all(|(at, c)| match at {
                    8 | 13 | 18 | 23 => c == '-',
                    _ => c.is_ascii_hexdigit(),
                }));
        if !digits.is_empty() && uuid_suffix {
            return format!("Terminal {digits}");
        }
    }
    terminal_id.to_owned()
}

impl Session {
    fn new(
        key: &Key,
        cwd: String,
        worktree_path: Option<String>,
        grid: Grid,
        options: &ManagerOptions,
    ) -> Self {
        Session {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
            cwd,
            worktree_path,
            status: TerminalSessionStatus::Starting,
            pid: None,
            history: History::new(options.history_lines, options.history_bytes),
            sanitizer: Sanitizer::default(),
            exit_code: None,
            exit_signal: None,
            updated_at: now(),
            sequence: 0,
            cols: grid.cols,
            rows: grid.rows,
            process: None,
            generation: 0,
            runtime_env: None,
            startup_error: None,
            has_running_subprocess: false,
            child_label: None,
            paste: None,
            touched: Instant::now(),
            stop_on_settle: false,
            agent: None,
        }
    }

    fn label(&self) -> String {
        let label = match (&self.child_label, self.has_running_subprocess) {
            (Some(child), true) if !child.trim().is_empty() => child.trim().to_owned(),
            _ => match &self.agent {
                Some(agent) => agent.label.clone(),
                None => default_label(&self.terminal_id),
            },
        };
        label.chars().take(128).collect()
    }

    fn advance(&mut self) -> u64 {
        self.updated_at = now();
        self.sequence += 1;
        self.sequence
    }

    fn snapshot(&self, max_history_bytes: Option<usize>) -> TerminalSessionSnapshot {
        let mut history = String::from(self.history.value());
        history.push_str(self.sanitizer.replay());
        if let Some(max) = max_history_bytes {
            history = retain_tail(&history, max).to_owned();
        }
        TerminalSessionSnapshot {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            cwd: self.cwd.clone(),
            worktree_path: self.worktree_path.clone(),
            status: self.status,
            pid: self.pid,
            supports_conditional_writes: Some(true),
            history,
            history_sequence_state: None,
            exit_code: self.exit_code,
            exit_signal: self.exit_signal,
            label: self.label(),
            updated_at: self.updated_at.clone(),
            sequence: Some(self.sequence),
            cols: Some(self.cols),
            rows: Some(self.rows),
            error: self.startup_error.clone(),
        }
    }

    fn summary(&self) -> TerminalSummary {
        TerminalSummary {
            thread_id: self.thread_id.clone(),
            terminal_id: self.terminal_id.clone(),
            cwd: self.cwd.clone(),
            worktree_path: self.worktree_path.clone(),
            status: self.status,
            pid: self.pid,
            exit_code: self.exit_code,
            exit_signal: self.exit_signal,
            has_running_subprocess: self.has_running_subprocess,
            label: self.label(),
            updated_at: self.updated_at.clone(),
        }
    }

    fn running(&self) -> bool {
        self.process.is_some() && self.status == TerminalSessionStatus::Running
    }

    /// What the shell runs: the command in the foreground, and its background and stopped jobs.
    fn commands(&self, processes: &Processes) -> Vec<String> {
        let Some(shell) = self.pid else {
            return Vec::new();
        };
        let foreground = self.process.as_ref().and_then(Pty::foreground_group);
        let mut commands = processes.jobs_of(shell, foreground);
        if foreground.is_some_and(|group| group != shell) {
            commands.push(self.label());
        }
        commands
    }
}

fn normalized_env(env: &Option<BTreeMap<String, String>>) -> Option<BTreeMap<String, String>> {
    env.clone().filter(|env| !env.is_empty())
}

impl TerminalManager {
    pub fn new(options: ManagerOptions) -> Self {
        TerminalManager {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                events: broadcast::channel(EVENT_BACKLOG).0,
                manager_id: uuid::Uuid::new_v4().to_string(),
                options,
                polling: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap()
    }

    /// `terminal.open`: the running terminal, started first if needed.
    pub fn open(&self, input: TerminalOpenInput) -> Result<TerminalSessionSnapshot, TerminalError> {
        if input.terminal_id == AGENT_TERMINAL_ID {
            return Err(TerminalError::TerminalReserved);
        }
        assert_valid_cwd(&input.cwd)?;
        let mut state = self.lock();
        let key = key(&input.thread_id, &input.terminal_id);
        let grid = shared_grid(&state, &key).or(match (input.cols, input.rows) {
            (Some(cols), Some(rows)) => Some(Grid { cols, rows }),
            _ => None,
        });
        self.inner.open_locked(
            &mut state,
            OpenRequest {
                thread_id: input.thread_id,
                terminal_id: input.terminal_id,
                cwd: input.cwd,
                worktree_path: input.worktree_path,
                cols: shared_or(grid, input.cols, |g| g.cols),
                rows: shared_or(grid, input.rows, |g| g.rows),
                env: normalized_env(&input.env),
                stop_on_settle: input.stop_on_settle,
            },
        )?;
        let session = &state.sessions[&key];
        Ok(session.snapshot(None))
    }

    /// `terminal.attach`: opens the terminal when asked to and streams it. `viewer` identifies
    /// the connection, so its size counts once however many streams it holds. Attaching to
    /// [`AGENT_TERMINAL_ID`] never starts anything.
    pub fn attach(
        &self,
        input: TerminalAttachInput,
        viewer: &str,
    ) -> Result<Subscription, TerminalError> {
        let key = key(&input.thread_id, &input.terminal_id);
        if let Some(cwd) = &input.cwd {
            // A missing folder fails the attach before anything is retained.
            if !self.lock().sessions.contains_key(&key) {
                assert_valid_cwd(cwd)?;
            }
        }
        // Declared before the lock so an early return releases the lock first: dropping the
        // guard takes it again.
        let guard;
        let mut state = self.lock();
        let requested = match (input.cols, input.rows) {
            (Some(cols), Some(rows)) => Some(Grid { cols, rows }),
            _ => None,
        };
        guard = self.retain_viewer(&mut state, &key, viewer, requested);
        let grid = shared_grid(&state, &key);
        let may_start = key.1 != AGENT_TERMINAL_ID;
        let max_history = input.max_history_bytes.map(|bytes| bytes as usize);

        let first = if state.sessions.contains_key(&key) {
            let restart = may_start
                && input.resume != Some(true)
                && input.restart_if_not_running == Some(true)
                && state.sessions[&key].process.is_none()
                && input.cwd.is_some();
            if restart {
                assert_valid_cwd(input.cwd.as_deref().unwrap_or_default())?;
                let cwd = input.cwd.clone().unwrap_or_default();
                self.inner
                    .open_locked(&mut state, OpenRequest::attach(&input, cwd, grid))?;
            } else if let Some(grid) = grid {
                self.inner.resize_if_needed(&mut state, &key, grid)?;
            }
            Event::Snapshot {
                snapshot: state.sessions[&key].snapshot(max_history),
            }
        } else if input.resume == Some(true) && state.closed.contains(&key) {
            Event::Closed {
                thread_id: key.0.clone(),
                terminal_id: key.1.clone(),
                sequence: None,
            }
        } else if let Some(cwd) = input.cwd.clone().filter(|_| may_start) {
            self.inner
                .open_locked(&mut state, OpenRequest::attach(&input, cwd, grid))?;
            Event::Snapshot {
                snapshot: state.sessions[&key].snapshot(max_history),
            }
        } else {
            return Err(TerminalError::TerminalSessionLookupError {
                thread_id: key.0,
                terminal_id: key.1,
            });
        };
        Ok(Subscription {
            first: Some(first),
            rx: self.inner.events.subscribe(),
            key,
            inner: self.inner.clone(),
            max_history_bytes: max_history,
            _viewer: Some(guard),
        })
    }

    /// `terminal.observe`: a stream of a terminal that must already exist.
    pub fn observe(&self, input: TerminalObserveInput) -> Result<Subscription, TerminalError> {
        let key = key(&input.thread_id, &input.terminal_id);
        let state = self.lock();
        let Some(session) = state.sessions.get(&key) else {
            return Err(TerminalError::TerminalSessionLookupError {
                thread_id: key.0,
                terminal_id: key.1,
            });
        };
        Ok(Subscription {
            first: Some(Event::Snapshot {
                snapshot: session.snapshot(None),
            }),
            rx: self.inner.events.subscribe(),
            key,
            inner: self.inner.clone(),
            max_history_bytes: None,
            _viewer: None,
        })
    }

    /// The commands that run in shells, by name, also in the background or stopped.
    pub fn running_commands(&self) -> Vec<String> {
        let state = self.lock();
        let processes = LazyCell::new(Processes::now);
        let mut commands: Vec<String> = state
            .sessions
            .values()
            .filter(|session| session.running() && session.agent.is_none())
            .flat_map(|session| session.commands(&processes))
            .collect();
        commands.sort();
        commands
    }

    /// Has no command or agent start any more, for a server about to stop. Not done, and `false`,
    /// while one runs, or a shell may be about to start one.
    pub(crate) fn close_if_idle(&self) -> bool {
        let mut state = self.lock();
        let processes = LazyCell::new(Processes::now);
        let busy = state.sessions.values().any(|session| {
            session.running()
                && (session.agent.is_some()
                    || session.touched.elapsed() < JUST_TOUCHED
                    || !session.commands(&processes).is_empty())
        });
        state.closed_idle |= !busy;
        !busy
    }

    /// `subscribeTerminalMetadata`.
    pub fn subscribe_metadata(&self) -> MetadataSubscription {
        let state = self.lock();
        MetadataSubscription {
            first: Some(self.inner.metadata_snapshot(&state)),
            rx: self.inner.events.subscribe(),
            inner: self.inner.clone(),
        }
    }

    /// `terminal.write`. `viewer` is the writing connection.
    pub fn write(
        &self,
        input: &TerminalWriteInput,
        viewer: Option<&str>,
    ) -> Result<(), TerminalError> {
        let mut state = self.lock();
        let key = key(&input.thread_id, &input.terminal_id);
        let State {
            sessions,
            viewers,
            closed_idle,
            ..
        } = &mut *state;
        let lookup = || TerminalError::TerminalSessionLookupError {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
        };
        let Some(session) = sessions.get_mut(&key) else {
            return Err(if input.expected_pid.is_some() {
                TerminalError::TerminalProcessChangedError {}
            } else {
                lookup()
            });
        };
        let running = session.running();
        if let Some(expected) = input.expected_pid
            && (session.pid != Some(expected) || !running)
        {
            return Err(TerminalError::TerminalProcessChangedError {});
        }
        if !running || *closed_idle {
            if session.status == TerminalSessionStatus::Exited {
                return Ok(());
            }
            return Err(TerminalError::TerminalNotRunningError {
                thread_id: key.0,
                terminal_id: key.1,
            });
        }
        if input.reply == Some(true) && !accepts_query_reply(viewers.get_mut(&key), viewer) {
            return Ok(());
        }
        if input.reply != Some(true) {
            session.touched = Instant::now();
        }
        let pid = session.pid.unwrap_or(0);
        let write_error = |cause: &str| TerminalError::TerminalWriteError {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
            terminal_pid: pid,
            cause: cause.to_owned(),
        };
        let bracketed = input.bracketed_paste.is_some();
        let phase = input.bracketed_paste.or(input.plain_write);
        if phase.is_some()
            && (viewer.is_none()
                || input.binary == Some(true)
                || input.reply == Some(true)
                || (bracketed && input.plain_write.is_some()))
        {
            return Err(write_error("Invalid split terminal write"));
        }
        let process = session.process.as_ref().expect("running has a process");
        // Kiln's own keys have no viewer.
        if let Some(agent) = &session.agent
            && viewer.is_some()
            && input.reply != Some(true)
        {
            agent.on_input(&input.data);
        }

        // A paste whose sender went quiet ends here, before the next write.
        if let Some(paste) = &session.paste
            && paste.last_write.elapsed() > PASTE_IDLE
        {
            if paste.bracketed {
                process.write(TERMINAL_BRACKETED_PASTE_END.as_bytes().to_vec());
            }
            session.paste = None;
        }

        match phase {
            Some(WritePhase::Continue | WritePhase::End | WritePhase::Abort) => {
                let phase = phase.expect("matched");
                let owned = session
                    .paste
                    .as_ref()
                    .is_some_and(|p| Some(p.owner.as_str()) == viewer && p.bracketed == bracketed);
                if !owned {
                    if phase == WritePhase::Abort {
                        return Ok(());
                    }
                    return Err(write_error("Split terminal write is no longer active"));
                }
                let paste = session.paste.as_mut().expect("owned");
                if bracketed
                    && phase == WritePhase::End
                    && !format!("{}{}", paste.trailing, input.data)
                        .ends_with(TERMINAL_BRACKETED_PASTE_END)
                {
                    return Err(write_error("Missing end of bracketed paste"));
                }
                paste.last_write = Instant::now();
                if phase == WritePhase::Continue {
                    process.write(input.bytes());
                    paste.trailing = tail_chars(
                        &format!("{}{}", paste.trailing, input.data),
                        TERMINAL_BRACKETED_PASTE_END.len() - 1,
                    );
                    return Ok(());
                }
                if phase != WritePhase::Abort || bracketed {
                    let data = if phase == WritePhase::Abort {
                        TERMINAL_BRACKETED_PASTE_END.as_bytes().to_vec()
                    } else {
                        input.bytes()
                    };
                    process.write(data);
                }
                session.paste = None;
                Ok(())
            }
            Some(WritePhase::Start) if viewer.is_some() => {
                if session
                    .paste
                    .as_ref()
                    .is_some_and(|p| Some(p.owner.as_str()) == viewer)
                {
                    return Err(write_error("Split terminal write already active"));
                }
                if bracketed && !input.data.starts_with(TERMINAL_BRACKETED_PASTE_START) {
                    return Err(write_error("Missing start of bracketed paste"));
                }
                process.write(input.bytes());
                session.paste = Some(Paste {
                    owner: viewer.unwrap_or_default().to_owned(),
                    bracketed,
                    last_write: Instant::now(),
                    trailing: tail_chars(&input.data, TERMINAL_BRACKETED_PASTE_END.len() - 1),
                });
                Ok(())
            }
            _ => {
                process.write(input.bytes());
                Ok(())
            }
        }
    }

    /// `terminal.resize`.
    pub fn resize(
        &self,
        input: &TerminalResizeInput,
        viewer: Option<&str>,
    ) -> Result<(), TerminalError> {
        let mut state = self.lock();
        let key = key(&input.thread_id, &input.terminal_id);
        let grid = Grid {
            cols: input.cols,
            rows: input.rows,
        };
        let registered = viewer.is_some_and(|viewer| {
            state
                .viewers
                .get_mut(&key)
                .and_then(|viewers| viewers.get_mut(viewer))
                .map(|v| v.grid = Some(grid))
                .is_some()
        });
        if registered {
            return match shared_grid(&state, &key) {
                Some(shared) => self.inner.resize_if_needed(&mut state, &key, shared),
                None => Ok(()),
            };
        }
        // A caller that is not attached cannot override the viewers that are.
        if shared_grid(&state, &key).is_some() {
            return Ok(());
        }
        self.inner.resize_if_needed(&mut state, &key, grid)
    }

    /// `terminal.clear`.
    pub fn clear(&self, input: &TerminalClearInput) -> Result<(), TerminalError> {
        let mut state = self.lock();
        let key = key(&input.thread_id, &input.terminal_id);
        let Some(session) = state.sessions.get_mut(&key) else {
            return Err(TerminalError::TerminalSessionLookupError {
                thread_id: key.0,
                terminal_id: key.1,
            });
        };
        session.history.clear();
        let pending = session.sanitizer.replay().to_owned();
        let sequence = session.advance();
        self.inner.publish(Event::Cleared {
            thread_id: key.0,
            terminal_id: key.1,
            sequence: Some(sequence),
            pending_control_sequence: (!pending.is_empty()).then_some(pending),
        });
        Ok(())
    }

    /// `terminal.close`: one terminal, or all of the thread's but [`AGENT_TERMINAL_ID`].
    pub fn close(&self, input: &TerminalCloseInput) -> Result<(), TerminalError> {
        if input.terminal_id.as_deref() == Some(AGENT_TERMINAL_ID) {
            return Err(TerminalError::TerminalReserved);
        }
        let mut state = self.lock();
        let keys: Vec<Key> = match &input.terminal_id {
            Some(terminal_id) => vec![key(&input.thread_id, terminal_id)],
            None => state
                .sessions
                .keys()
                .filter(|(thread, terminal)| {
                    *thread == input.thread_id && terminal != AGENT_TERMINAL_ID
                })
                .cloned()
                .collect(),
        };
        for key in keys {
            self.inner.close_session(&mut state, &key);
        }
        Ok(())
    }

    /// `closeOnSettle`: closes the thread's `stopOnSettle` terminals.
    pub fn close_on_settle(&self, thread_id: &str) {
        let mut state = self.lock();
        let keys: Vec<Key> = state
            .sessions
            .iter()
            .filter(|((thread, _), session)| thread == thread_id && session.stop_on_settle)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.inner.close_session(&mut state, &key);
        }
    }

    /// Hangs up every shell and ends every agent. Called when the server stops.
    pub fn shutdown(&self) {
        let mut state = self.lock();
        state.shut_down = true;
        for (_, mut session) in state.sessions.drain() {
            stop_process(&mut session, self.inner.options.kill_grace);
        }
    }

    fn retain_viewer(
        &self,
        state: &mut State,
        key: &Key,
        viewer: &str,
        grid: Option<Grid>,
    ) -> ViewerGuard {
        let viewers = state.viewers.entry(key.clone()).or_default();
        match viewers.get_mut(viewer) {
            Some(existing) => {
                existing.streams += 1;
                // After a viewer's first size, resizes own it.
                existing.grid = existing.grid.or(grid);
            }
            None => {
                viewers.insert(
                    viewer.to_owned(),
                    Viewer {
                        streams: 1,
                        grid,
                        answers_queries: false,
                    },
                );
            }
        }
        ViewerGuard {
            inner: Arc::downgrade(&self.inner),
            key: key.clone(),
            viewer: viewer.to_owned(),
        }
    }
}

fn tail_chars(text: &str, count: usize) -> String {
    let skip = text.chars().count().saturating_sub(count);
    text.chars().skip(skip).collect()
}

/// The first attached viewer to answer a query keeps answering until it detaches.
fn accepts_query_reply(
    viewers: Option<&mut HashMap<String, Viewer>>,
    viewer: Option<&str>,
) -> bool {
    let Some(viewers) = viewers else {
        return viewer.is_none();
    };
    if let Some(id) = viewer
        && !viewers.contains_key(id)
    {
        return false;
    }
    if let Some(viewer) = viewer.and_then(|id| viewers.get(id))
        && viewer.answers_queries
    {
        return true;
    }
    if viewers.values().any(|other| other.answers_queries) {
        return false;
    }
    if let Some(viewer) = viewer.and_then(|id| viewers.get_mut(id)) {
        viewer.answers_queries = true;
    }
    true
}

/// The smallest attached viewer bounds each axis, so every viewer can draw the whole grid.
fn shared_grid(state: &State, key: &Key) -> Option<Grid> {
    state
        .viewers
        .get(key)?
        .values()
        .filter_map(|viewer| viewer.grid)
        .reduce(|a, b| Grid {
            cols: a.cols.min(b.cols),
            rows: a.rows.min(b.rows),
        })
}

fn shared_or(shared: Option<Grid>, own: Option<u16>, pick: impl Fn(Grid) -> u16) -> Option<u16> {
    shared.map(pick).or(own)
}

fn assert_valid_cwd(cwd: &str) -> Result<(), TerminalError> {
    match std::fs::metadata(cwd) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(TerminalError::TerminalCwdNotDirectoryError { cwd: cwd.into() }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(TerminalError::TerminalCwdNotFoundError { cwd: cwd.into() })
        }
        Err(error) => Err(TerminalError::TerminalCwdStatError {
            cwd: cwd.into(),
            cause: error.to_string(),
        }),
    }
}

struct OpenRequest {
    thread_id: String,
    terminal_id: String,
    cwd: String,
    worktree_path: Option<Option<String>>,
    cols: Option<u16>,
    rows: Option<u16>,
    env: Option<BTreeMap<String, String>>,
    /// `None` keeps a running session's flag (a new one defaults to `false`), as T3.
    stop_on_settle: Option<bool>,
}

impl OpenRequest {
    /// What `terminal.attach` asks to open, sized by the viewers' shared grid.
    fn attach(input: &TerminalAttachInput, cwd: String, grid: Option<Grid>) -> Self {
        OpenRequest {
            thread_id: input.thread_id.clone(),
            terminal_id: input.terminal_id.clone(),
            cwd,
            worktree_path: input.worktree_path.clone(),
            cols: shared_or(grid, input.cols, |g| g.cols),
            rows: shared_or(grid, input.rows, |g| g.rows),
            env: normalized_env(&input.env),
            stop_on_settle: input.stop_on_settle,
        }
    }
}

impl Inner {
    fn publish(&self, event: Event) {
        // Nobody listening is fine.
        let _ = self.events.send(event);
    }

    /// `openWithWorkspaceLease`: creates the session, or restarts it when its launch context
    /// changed or it is not running.
    fn open_locked(
        self: &Arc<Self>,
        state: &mut State,
        request: OpenRequest,
    ) -> Result<(), TerminalError> {
        let key = key(&request.thread_id, &request.terminal_id);
        let runs = |session: &Session| session.process.is_some();
        if state.closed_idle && !state.sessions.get(&key).is_some_and(runs) {
            return Err(TerminalError::TerminalNotRunningError {
                thread_id: key.0,
                terminal_id: key.1,
            });
        }
        let cols = request.cols.unwrap_or(DEFAULT_COLS);
        let rows = request.rows.unwrap_or(DEFAULT_ROWS);
        let worktree = request.worktree_path.clone().flatten();
        if !state.sessions.contains_key(&key) {
            state.closed.remove(&key);
            state.sessions.insert(
                key.clone(),
                Session {
                    runtime_env: request.env,
                    stop_on_settle: request.stop_on_settle.unwrap_or(false),
                    ..Session::new(
                        &key,
                        request.cwd.clone(),
                        worktree,
                        Grid { cols, rows },
                        &self.options,
                    )
                },
            );
            self.start_session(state, &key);
            self.evict_inactive(state);
            return Ok(());
        }

        let session = state.sessions.get_mut(&key).expect("checked");
        if let Some(stop) = request.stop_on_settle {
            session.stop_on_settle = stop;
        }
        let target_cols = request.cols.unwrap_or(session.cols);
        let target_rows = request.rows.unwrap_or(session.rows);
        let next_worktree = match &request.worktree_path {
            Some(path) => path.clone(),
            None => session.worktree_path.clone(),
        };
        let context_changed = session.cwd != request.cwd
            || session.runtime_env != request.env
            || session.worktree_path != next_worktree;
        let inactive = matches!(
            session.status,
            TerminalSessionStatus::Exited | TerminalSessionStatus::Error
        );
        if context_changed {
            stop_process(session, self.options.kill_grace);
            session.cwd = request.cwd.clone();
            session.worktree_path = next_worktree;
            session.runtime_env = request.env;
            session.history.clear();
            session.sanitizer.clear();
        } else if inactive {
            session.runtime_env = request.env;
            session.worktree_path = next_worktree;
            session.history.clear();
            session.sanitizer.clear();
        }
        if session.process.is_none() {
            session.cols = target_cols;
            session.rows = target_rows;
            self.start_session(state, &key);
            return Ok(());
        }
        self.resize_if_needed(
            state,
            &key,
            Grid {
                cols: target_cols,
                rows: target_rows,
            },
        )
    }

    fn evict_inactive(&self, state: &mut State) {
        let mut inactive: Vec<(&String, &String, &String)> = state
            .sessions
            .values()
            // An agent's last output stays for as long as its thread wants it.
            .filter(|s| s.status != TerminalSessionStatus::Running && s.agent.is_none())
            .map(|s| (&s.updated_at, &s.thread_id, &s.terminal_id))
            .collect();
        if inactive.len() <= self.options.max_inactive {
            return;
        }
        inactive.sort();
        let evict: Vec<Key> = inactive
            .iter()
            .take(inactive.len() - self.options.max_inactive)
            .map(|(_, thread, terminal)| ((*thread).clone(), (*terminal).clone()))
            .collect();
        for key in evict {
            state.sessions.remove(&key);
            state.closed.insert(key);
        }
    }

    fn start_session(self: &Arc<Self>, state: &mut State, key: &Key) {
        state.next_generation += 1;
        let generation = state.next_generation;
        let session = state.sessions.get_mut(key).expect("session exists");
        stop_process(session, self.options.kill_grace);
        session.status = TerminalSessionStatus::Starting;
        session.startup_error = None;
        session.exit_code = None;
        session.exit_signal = None;
        session.has_running_subprocess = false;
        session.child_label = None;
        session.paste = None;
        session.touched = Instant::now();
        session.generation = generation;
        session.updated_at = now();

        match self.spawn(session) {
            Ok((pty, events)) => {
                session.pid = Some(pty.pid());
                session.process = Some(pty);
                session.status = TerminalSessionStatus::Running;
                let sequence = session.advance();
                debug_assert!(sequence > 0);
                self.publish(Event::Snapshot {
                    snapshot: session.snapshot(None),
                });
                let on_exit = session
                    .agent
                    .as_mut()
                    .and_then(|agent| agent.on_exit.take());
                self.spawn_consumer(key.clone(), generation, events, on_exit);
                self.ensure_poller();
            }
            Err(message) => {
                session.status = TerminalSessionStatus::Error;
                session.startup_error = Some(message.clone());
                session.pid = None;
                session.process = None;
                let sequence = session.advance();
                tracing::warn!(thread = %key.0, terminal = %key.1, %message, "failed to start terminal");
                self.publish(Event::Error {
                    thread_id: key.0.clone(),
                    terminal_id: key.1.clone(),
                    sequence: Some(sequence),
                    message,
                });
            }
        }
    }

    /// Starts the session's agent, or the first shell candidate that runs.
    fn spawn(&self, session: &Session) -> Result<(Pty, UnboundedReceiver<PtyEvent>), String> {
        if let Some(agent) = &session.agent {
            return agent.spawn(session, &self.options);
        }
        let env = spawn_env(
            &self.options.base_env,
            session.runtime_env.as_ref(),
            &session.thread_id,
        );
        let candidates = shell_candidates(&self.options.base_env, session.runtime_env.as_ref());
        let mut attempted = Vec::new();
        for (program, args) in candidates {
            let Some(path) = resolve_executable(&program, &env) else {
                attempted.push(program);
                continue;
            };
            let spec = SpawnSpec {
                program: path.display().to_string(),
                args: args.clone(),
                cwd: PathBuf::from(&session.cwd),
                env: env.clone(),
                cols: session.cols,
                rows: session.rows,
            };
            match Pty::spawn(&spec) {
                Ok(spawned) => return Ok(spawned),
                Err(error) => attempted.push(format!("{program} ({error})")),
            }
        }
        Err(format!(
            "Failed to spawn a terminal shell. Attempted: {}",
            attempted.join(", ")
        ))
    }

    /// Feeds a process's output and exit into its session.
    fn spawn_consumer(
        self: &Arc<Self>,
        key: Key,
        generation: u64,
        mut events: UnboundedReceiver<PtyEvent>,
        on_exit: Option<agent::ExitNotice>,
    ) {
        let inner = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut decoder = Utf8Stream::default();
            while let Some(first) = events.recv().await {
                // Whatever else is ready rides along in one event.
                let mut batch = vec![first];
                while let Ok(more) = events.try_recv() {
                    batch.push(more);
                }
                let Some(inner) = Weak::upgrade(&inner) else {
                    return;
                };
                let mut text = String::new();
                let mut exit = None;
                for event in batch {
                    match event {
                        PtyEvent::Data(bytes) => text.push_str(&decoder.push(&bytes)),
                        PtyEvent::Exit { code, signal } => {
                            exit = Some((code, signal));
                            break;
                        }
                    }
                }
                inner.on_output(&key, generation, text);
                if let Some((code, signal)) = exit {
                    inner.on_exit(&key, generation, code, signal);
                    if let Some(notice) = on_exit {
                        notice.send(code, signal);
                    }
                    return;
                }
            }
            // The PTY threads are gone without reporting an exit.
            if let Some(inner) = Weak::upgrade(&inner) {
                inner.on_exit(&key, generation, 1, 0);
                if let Some(notice) = on_exit {
                    notice.send(1, 0);
                }
            }
        });
    }

    /// Starts, once, the task that watches shells for commands running in the foreground.
    fn ensure_poller(self: &Arc<Self>) {
        if self.polling.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let inner = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut names: HashMap<u32, Option<String>> = HashMap::new();
            let mut tick = tokio::time::interval(SUBPROCESS_POLL);
            loop {
                tick.tick().await;
                let Some(inner) = Weak::upgrade(&inner) else {
                    return;
                };
                inner.poll_subprocesses(&mut names).await;
            }
        });
    }

    /// A terminal has a running subprocess when something other than its shell owns the
    /// foreground of the PTY (`pollSubprocessActivity`); its name labels the terminal.
    async fn poll_subprocesses(&self, names: &mut HashMap<u32, Option<String>>) {
        let observed: Vec<(Key, u64, Option<u32>)> = {
            let state = self.state.lock().unwrap();
            state
                .sessions
                .iter()
                .filter(|(_, session)| session.running() && session.agent.is_none())
                .map(|(key, session)| {
                    let foreground = session
                        .process
                        .as_ref()
                        .and_then(Pty::foreground_group)
                        .filter(|group| Some(*group) != session.pid);
                    (key.clone(), session.generation, foreground)
                })
                .collect()
        };
        names.retain(|pid, _| observed.iter().any(|(_, _, fg)| *fg == Some(*pid)));
        for (_, _, foreground) in &observed {
            if let Some(pid) = foreground
                && !names.contains_key(pid)
            {
                names.insert(*pid, process_name(*pid).await);
            }
        }
        let mut state = self.state.lock().unwrap();
        for (key, generation, foreground) in observed {
            let Some(session) = state.sessions.get_mut(&key) else {
                continue;
            };
            if session.generation != generation || !session.running() {
                continue;
            }
            let label = foreground.and_then(|pid| names.get(&pid).cloned().flatten());
            let active = foreground.is_some();
            if session.has_running_subprocess == active && session.child_label == label {
                continue;
            }
            session.has_running_subprocess = active;
            session.child_label = label;
            let sequence = session.advance();
            self.publish(Event::Activity {
                thread_id: key.0.clone(),
                terminal_id: key.1.clone(),
                sequence: Some(sequence),
                has_running_subprocess: active,
                label: session.label(),
                cols: None,
                rows: None,
            });
        }
    }

    fn on_output(&self, key: &Key, generation: u64, text: String) {
        if text.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let Some(session) = state.sessions.get_mut(key) else {
            return;
        };
        if session.generation != generation || session.status != TerminalSessionStatus::Running {
            return;
        }
        if let Some(agent) = &mut session.agent {
            agent.on_output(&text);
        }
        let visible = session.sanitizer.push(&text);
        if !visible.is_empty() {
            session.history.append(&visible);
        }
        let sequence = session.advance();
        self.publish(Event::Output {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
            sequence: Some(sequence),
            data: text,
        });
    }

    fn on_exit(&self, key: &Key, generation: u64, code: i32, signal: i32) {
        // Dropped after the lock: an agent's looks for what the program left behind.
        let _ended;
        let mut state = self.state.lock().unwrap();
        {
            let Some(session) = state.sessions.get_mut(key) else {
                return;
            };
            if session.generation != generation || session.status != TerminalSessionStatus::Running
            {
                return;
            }
            _ended = session.process.take();
            session.pid = None;
            session.paste = None;
            session.has_running_subprocess = false;
            session.child_label = None;
            session.status = TerminalSessionStatus::Exited;
            session.sanitizer.clear();
            session.exit_code = Some(code);
            session.exit_signal = Some(signal);
            let sequence = session.advance();
            self.publish(Event::Exited {
                thread_id: key.0.clone(),
                terminal_id: key.1.clone(),
                sequence: Some(sequence),
                exit_code: Some(code),
                exit_signal: Some(signal),
            });
        }
        self.evict_inactive(&mut state);
    }

    /// Resizes the PTY to `grid` when it is running at another size, and tells the viewers.
    fn resize_if_needed(
        &self,
        state: &mut State,
        key: &Key,
        grid: Grid,
    ) -> Result<(), TerminalError> {
        let Some(session) = state.sessions.get_mut(key) else {
            return Ok(());
        };
        if !session.running() || (session.cols == grid.cols && session.rows == grid.rows) {
            return Ok(());
        }
        let Some(process) = &session.process else {
            return Ok(());
        };
        if let Err(error) = process.resize(grid.cols, grid.rows) {
            return Err(TerminalError::TerminalResizeError {
                thread_id: key.0.clone(),
                terminal_id: key.1.clone(),
                terminal_pid: process.pid(),
                cols: grid.cols,
                rows: grid.rows,
                cause: error.to_string(),
            });
        }
        session.cols = grid.cols;
        session.rows = grid.rows;
        let sequence = session.advance();
        self.publish(Event::Activity {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
            sequence: Some(sequence),
            has_running_subprocess: session.has_running_subprocess,
            label: session.label(),
            cols: Some(grid.cols),
            rows: Some(grid.rows),
        });
        Ok(())
    }

    fn close_session(&self, state: &mut State, key: &Key) {
        state.closed.insert(key.clone());
        let Some(mut session) = state.sessions.remove(key) else {
            return;
        };
        stop_process(&mut session, self.options.kill_grace);
        self.publish(Event::Closed {
            thread_id: key.0.clone(),
            terminal_id: key.1.clone(),
            sequence: Some(session.sequence + 1),
        });
    }

    fn metadata_snapshot(&self, state: &State) -> MetadataEvent {
        let mut terminals: Vec<TerminalSummary> =
            state.sessions.values().map(Session::summary).collect();
        terminals.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.thread_id.cmp(&b.thread_id))
                .then_with(|| a.terminal_id.cmp(&b.terminal_id))
        });
        MetadataEvent::Snapshot {
            terminals,
            manager_id: Some(self.manager_id.clone()),
        }
    }
}

/// The command name of process `pid`, from `ps`.
async fn process_name(pid: u32) -> Option<String> {
    let output = tokio::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .await
        .ok()?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let name = name
        .rsplit('/')
        .next()
        .unwrap_or(&name)
        .trim_start_matches('-');
    (!name.is_empty()).then(|| name.to_owned())
}

/// Hangs the session's process up; it is killed after the grace period if it stays.
fn stop_process(session: &mut Session, grace: Duration) {
    session.paste = None;
    if let Some(process) = session.process.take() {
        // Whatever the old process still says is for a generation that no longer counts.
        session.generation = 0;
        session.pid = None;
        if let Some(agent) = &session.agent {
            agent.mark_stopped();
        }
        process.terminate(grace);
    }
}

struct ViewerGuard {
    inner: Weak<Inner>,
    key: Key,
    viewer: String,
}

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut state = inner.state.lock().unwrap();
        let Some(viewers) = state.viewers.get_mut(&self.key) else {
            return;
        };
        let Some(viewer) = viewers.get_mut(&self.viewer) else {
            return;
        };
        viewer.streams -= 1;
        if viewer.streams > 0 {
            return;
        }
        viewers.remove(&self.viewer);
        if viewers.is_empty() {
            state.viewers.remove(&self.key);
        }
        // The viewer's departure can grow the shared grid.
        if let Some(grid) = shared_grid(&state, &self.key) {
            let _ = inner.resize_if_needed(&mut state, &self.key, grid);
        }
    }
}

/// The events of one terminal: a snapshot first, then what happens to it. Keeps going when the
/// terminal closes (it may be opened again).
pub struct Subscription {
    first: Option<Event>,
    rx: broadcast::Receiver<Event>,
    key: Key,
    inner: Arc<Inner>,
    max_history_bytes: Option<usize>,
    _viewer: Option<ViewerGuard>,
}

impl Subscription {
    pub async fn next(&mut self) -> Option<Event> {
        if let Some(first) = self.first.take() {
            return Some(first);
        }
        loop {
            match self.rx.recv().await {
                Ok(event) if event.key() == (self.key.0.as_str(), self.key.1.as_str()) => {
                    return Some(self.retain(event));
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => return Some(self.resync()),
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Replaces a stream that fell too far behind with a fresh snapshot.
    fn resync(&mut self) -> Event {
        let state = self.inner.state.lock().unwrap();
        self.rx = self.inner.events.subscribe();
        match state.sessions.get(&self.key) {
            Some(session) => Event::Snapshot {
                snapshot: session.snapshot(self.max_history_bytes),
            },
            None => Event::Closed {
                thread_id: self.key.0.clone(),
                terminal_id: self.key.1.clone(),
                sequence: None,
            },
        }
    }

    fn retain(&self, event: Event) -> Event {
        let (Some(max), Event::Snapshot { mut snapshot }) = (self.max_history_bytes, event.clone())
        else {
            return event;
        };
        snapshot.history = retain_tail(&snapshot.history, max).to_owned();
        Event::Snapshot { snapshot }
    }

    pub fn into_stream(self) -> BoxStream<'static, Event> {
        futures::stream::unfold(self, |mut subscription| async move {
            subscription.next().await.map(|event| (event, subscription))
        })
        .boxed()
    }
}

/// `subscribeTerminalMetadata`: every terminal's summary, then its changes.
pub struct MetadataSubscription {
    first: Option<MetadataEvent>,
    rx: broadcast::Receiver<Event>,
    inner: Arc<Inner>,
}

impl MetadataSubscription {
    pub async fn next(&mut self) -> Option<MetadataEvent> {
        if let Some(first) = self.first.take() {
            return Some(first);
        }
        loop {
            match self.rx.recv().await {
                Ok(Event::Closed {
                    thread_id,
                    terminal_id,
                    ..
                }) => {
                    return Some(MetadataEvent::Remove {
                        thread_id,
                        terminal_id,
                    });
                }
                Ok(Event::Output { .. } | Event::Cleared { .. }) => {}
                Ok(event) => {
                    let (thread, terminal) = event.key();
                    let state = self.inner.state.lock().unwrap();
                    if let Some(session) = state.sessions.get(&key(thread, terminal)) {
                        return Some(MetadataEvent::Upsert {
                            terminal: session.summary(),
                        });
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let state = self.inner.state.lock().unwrap();
                    self.rx = self.inner.events.subscribe();
                    return Some(self.inner.metadata_snapshot(&state));
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    pub fn into_stream(self) -> BoxStream<'static, MetadataEvent> {
        futures::stream::unfold(self, |mut subscription| async move {
            subscription.next().await.map(|event| (event, subscription))
        })
        .boxed()
    }
}

/// Environment variables T3 keeps out of a terminal.
const ENV_BLOCKLIST: &[&str] = &[
    "PORT",
    "ELECTRON_RENDERER_PORT",
    "ELECTRON_RUN_AS_NODE",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "WINDOW",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
];

/// `createTerminalSpawnEnv`.
fn spawn_env(
    base: &[(String, String)],
    runtime: Option<&BTreeMap<String, String>>,
    thread_id: &str,
) -> Vec<(String, String)> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in base {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("T3CODE_")
            || upper.starts_with("VITE_")
            || ENV_BLOCKLIST.contains(&upper.as_str())
        {
            continue;
        }
        env.insert(key.clone(), value.clone());
    }
    env.insert("TERM_PROGRAM".into(), "t3code".into());
    env.insert(
        "TERM_PROGRAM_VERSION".into(),
        env!("CARGO_PKG_VERSION").into(),
    );
    if let Some(runtime) = runtime {
        env.extend(runtime.clone());
    }
    env.insert("T3CODE_THREAD_ID".into(), thread_id.to_owned());
    env.entry("TERM".into())
        .or_insert_with(|| "xterm-256color".into());
    env.entry("COLORTERM".into())
        .or_insert_with(|| "truecolor".into());
    // fish 4.1+ can wait 10s at startup for a DA1 reply before a renderer can answer it.
    let features = env.entry("fish_features".into()).or_default();
    if !features.contains("query-term") {
        *features = if features.is_empty() {
            "no-query-term".into()
        } else {
            format!("{features},no-query-term")
        };
    }
    env.into_iter().collect()
}

/// Shells to try, in order, with the arguments T3 starts them with.
fn shell_candidates(
    base: &[(String, String)],
    runtime: Option<&BTreeMap<String, String>>,
) -> Vec<(String, Vec<String>)> {
    let base_var = |name: &str| {
        base.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let configured = runtime
        .and_then(|env| env.get("T3CODE_TERMINAL_SHELL").cloned())
        .or_else(|| base_var("T3CODE_TERMINAL_SHELL"));
    let requested = base_var("SHELL").unwrap_or_else(|| "bash".into());
    let mut order: Vec<String> = Vec::new();
    for shell in configured
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .chain([requested])
        .chain(
            if cfg!(target_os = "macos") {
                &["/bin/zsh", "/bin/bash", "/bin/sh"][..]
            } else {
                &["/bin/bash", "/bin/sh"][..]
            }
            .iter()
            .map(|s| (*s).to_owned()),
        )
    {
        if !order.contains(&shell) {
            order.push(shell);
        }
    }
    order
        .into_iter()
        .map(|shell| {
            let name = Path::new(&shell)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let args = match name.as_str() {
                "zsh" => vec!["-o".to_owned(), "nopromptsp".to_owned()],
                // Login shells load ~/.bash_profile, matching macOS terminal startup.
                "bash" if cfg!(target_os = "macos") => vec!["-l".to_owned()],
                _ => Vec::new(),
            };
            (shell, args)
        })
        .collect()
}

/// `program` as an executable file, searching `PATH` for a bare name.
fn resolve_executable(program: &str, env: &[(String, String)]) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let path = PathBuf::from(program);
        return runnable(&path).then_some(path);
    }
    let path = env.iter().find(|(key, _)| key == "PATH")?.1.clone();
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| runnable(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_number_the_default_terminals() {
        assert_eq!(default_label("term-1"), "Terminal 1");
        assert_eq!(default_label("terminal-12"), "Terminal 12");
        assert_eq!(
            default_label("term-3-0123abcd-0123-0123-0123-0123456789ab"),
            "Terminal 3"
        );
        assert_eq!(default_label("build"), "build");
    }

    #[test]
    fn the_shell_environment_is_filtered_and_branded() {
        let base = vec![
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("T3CODE_HOME".to_owned(), "x".to_owned()),
            ("TMUX".to_owned(), "x".to_owned()),
        ];
        let env: BTreeMap<_, _> = spawn_env(&base, None, "thread-1").into_iter().collect();
        assert_eq!(env["PATH"], "/usr/bin");
        assert_eq!(env["TERM_PROGRAM"], "t3code");
        assert_eq!(env["TERM"], "xterm-256color");
        assert_eq!(env["fish_features"], "no-query-term");
        assert!(!env.contains_key("TMUX"));
        assert!(!env.contains_key("T3CODE_HOME"));
    }
}
