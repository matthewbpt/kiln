//! What Kiln learns of a CLI besides the hooks it posts: the titles it gives its terminal, the
//! sessions it goes to, and new rows of its session's transcript. The [`HookReader`] says when a
//! transcript is wanted and what the rows mean, so none is read while the CLI sits unused.
//!
//! It also stops a turn for someone who is not at the terminal, with Esc ([`Stopping`]), as what
//! it learns is what tells whether that worked.
//!
//! [`HookReader`]: kiln_providers::claude::hooks::HookReader

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kiln_protocol::terminal::{AGENT_TERMINAL_ID, TerminalWriteInput};
use kiln_providers::claude::hooks::{SETTLE, TurnState, Wanted};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use super::recording::Launch;
use crate::orchestrator::Orchestrator;
use crate::terminal::AgentNews;

const POLL: Duration = Duration::from_millis(250);
/// How often the transcript of a CLI that has sent no hook is looked for, among all of Claude's.
const LOOK: Duration = Duration::from_secs(3);
/// The most read at once. Of more than that, only the end can matter.
const MOST: u64 = 4 * 1024 * 1024;
/// How long after an Esc the next one follows, if Claude still works on the turn. A stop shows in
/// the title and the transcript well before.
const PRESS_AGAIN: Duration = Duration::from_millis(1500);

pub(super) struct Watch {
    pub orchestrator: Orchestrator,
    pub launch: Arc<Launch>,
    pub news: UnboundedReceiver<AgentNews>,
    /// The turns to stop.
    pub stops: UnboundedReceiver<String>,
    pub instance_id: String,
    /// The session the CLI was started with.
    pub session_id: String,
    /// Where the CLI notes each session it goes to (`hooks::SESSIONS`).
    pub sessions: PathBuf,
    pub stop_limit: Duration,
}

/// A turn that is being stopped.
///
/// Esc closes whatever is open in the CLI first (a menu, the suggestions for a command, vim's
/// insert mode), and stops the turn only when nothing is. So it is pressed again, but only while
/// the title shows Claude at work on that turn: at an idle prompt, a second Esc clears what the
/// user has typed, or opens the menu that rewinds the conversation.
struct Stopping {
    turn: String,
    since: Instant,
    pressed: Option<Instant>,
}

impl Stopping {
    /// Whether to press Esc now. The transcript has just been read.
    fn presses(&self, state: TurnState, now: Instant) -> bool {
        match (state, self.pressed) {
            (TurnState::Over, _) => false,
            // The turn may just have ended by itself, which its hook is about to say.
            (TurnState::Idle, None) => now >= self.since + SETTLE,
            (TurnState::Working | TurnState::Waiting | TurnState::Open, None) => true,
            (TurnState::Working, Some(last)) => now >= last + PRESS_AGAIN,
            (TurnState::Waiting | TurnState::Idle | TurnState::Open, Some(_)) => false,
        }
    }
}

impl Watch {
    /// Watches until the task is aborted.
    pub(super) async fn run(mut self) {
        let mut poll = tokio::time::interval(POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut settles: Option<Instant> = None;
        let mut open = true;
        let mut found: Option<PathBuf> = None;
        let mut look = Instant::now();
        let mut tail = Tail::default();
        let mut stopping: Option<Stopping> = None;
        let mut noted = Tail::default();
        loop {
            tokio::select! {
                news = self.news.recv(), if open => match news {
                    Some(AgentNews::Typed) => self.launch.typed(),
                    Some(AgentNews::Title(title)) => {
                        let may_be_over = self.launch.title(&title);
                        settles = may_be_over.then(|| Instant::now() + SETTLE);
                    }
                    None => open = false,
                },
                Some(turn) = self.stops.recv() => {
                    // Asking again while it is being stopped changes nothing.
                    if stopping.as_ref().is_none_or(|stopping| stopping.turn != turn) {
                        stopping = Some(Stopping {
                            turn,
                            since: Instant::now(),
                            pressed: None,
                        });
                        poll.reset_immediately();
                    }
                }
                () = tokio::time::sleep_until(settles.unwrap_or_else(Instant::now)),
                    if settles.is_some() =>
                {
                    settles = None;
                    self.launch.observe(|reader| reader.settled());
                }
                _ = poll.tick() => {
                    let lines;
                    (noted, lines) = read(noted, self.sessions.clone()).await;
                    if let Some(rows) = lines.filter(|rows| !rows.lines.is_empty()) {
                        self.launch.observe(|reader| reader.sessions(&rows.lines));
                    }
                    let file = match self.launch.wanted() {
                        Wanted::Nothing => None,
                        Wanted::File(path) => Some((path, false)),
                        Wanted::Prompt(path) => Some((path, true)),
                        Wanted::Launched => {
                            if found.is_none() && Instant::now() >= look {
                                found = self.find().await;
                                look = Instant::now() + LOOK;
                            }
                            found.clone().map(|path| (path, false))
                        }
                    };
                    if let Some((path, include_parent_rows)) = file {
                        if include_parent_rows
                            && let Some(rows) = last_rows(path.clone()).await
                        {
                            self.launch.observe(|reader| reader.prompt_evidence(&rows.lines));
                        }
                        let lines;
                        (tail, lines) = read(tail, path).await;
                        if let Some(rows) = lines.filter(|rows| !rows.lines.is_empty()) {
                            self.launch.observe(|reader| reader.transcript(&rows.lines));
                        }
                    }
                    self.launch.observe(|reader| reader.check());
                    if let Some(turn) = stopping.take() {
                        stopping = self.stop(turn);
                    }
                }
            }
        }
    }

    /// Goes on stopping the turn. `None` once that is over, one way or the other.
    fn stop(&self, mut stopping: Stopping) -> Option<Stopping> {
        let now = Instant::now();
        let state = self.launch.state_of(&stopping.turn);
        if state == TurnState::Over {
            return None;
        }
        if now >= stopping.since + self.stop_limit {
            self.launch.not_stopped(stopping.turn, self.stop_limit);
            return None;
        }
        if stopping.presses(state, now) {
            stopping.pressed = Some(now);
            let esc = TerminalWriteInput {
                thread_id: self.launch.thread_id().to_string(),
                terminal_id: AGENT_TERMINAL_ID.into(),
                data: "\u{1b}".into(),
                bracketed_paste: None,
                plain_write: None,
                binary: None,
                reply: None,
                expected_pid: None,
            };
            if let Err(error) = self.orchestrator.inner.terminals.write(&esc, None) {
                tracing::warn!(thread_id = %self.launch.thread_id(), ?error, "could not press Esc");
            }
        }
        Some(stopping)
    }

    async fn find(&self) -> Option<PathBuf> {
        let (instance, session) = (&self.instance_id, &self.session_id);
        crate::import::sessions::claude_transcript(&self.orchestrator, instance, session)
            .await
            .map(|transcript| transcript.path)
    }
}

/// How far a transcript was read.
#[derive(Default)]
struct Tail {
    path: PathBuf,
    offset: u64,
}

pub(super) struct TranscriptSample {
    pub lines: Vec<u8>,
    /// A partial row already on disk could otherwise appear new once it is completed.
    pub complete: bool,
}

/// The end of a transcript, for one who cannot wait for the next look.
pub(super) async fn last_rows(path: PathBuf) -> Option<TranscriptSample> {
    read(Tail::default(), path).await.1
}

/// The whole lines added to `path`. One that cannot be read has none.
async fn read(mut tail: Tail, path: PathBuf) -> (Tail, Option<TranscriptSample>) {
    if tail.path != path {
        tail = Tail { path, offset: 0 };
    }
    tokio::task::spawn_blocking(move || {
        let lines = tail
            .read()
            .map_err(|error| {
                tracing::debug!(%error, "could not read a Claude transcript");
            })
            .ok();
        (tail, lines)
    })
    .await
    .unwrap_or_default()
}

impl Tail {
    fn read(&mut self) -> std::io::Result<TranscriptSample> {
        let size = size(&self.path)?;
        if size < self.offset {
            self.offset = 0;
        }
        if size == self.offset {
            return Ok(TranscriptSample {
                lines: Vec::new(),
                complete: true,
            });
        }
        let start = self.offset.max(size.saturating_sub(MOST));
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(start))?;
        let mut lines = Vec::new();
        file.take(size - start).read_to_end(&mut lines)?;
        // The last line may still be being written.
        let whole = lines.iter().rposition(|byte| *byte == b'\n');
        lines.truncate(whole.map_or(0, |at| at + 1));
        self.offset = start + lines.len() as u64;
        Ok(TranscriptSample {
            lines,
            complete: self.offset == size,
        })
    }
}

/// Claude makes the file when it is first given something to do.
fn size(path: &Path) -> std::io::Result<u64> {
    match std::fs::metadata(path) {
        Ok(file) => Ok(file.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}
