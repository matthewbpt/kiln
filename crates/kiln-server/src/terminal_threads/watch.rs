//! What Kiln learns of a CLI without its hooks: the titles it gives its terminal, and new rows
//! of its session's transcript. The [`HookReader`] says when a transcript is wanted and what the
//! rows mean, so nothing is read while the CLI sits unused.
//!
//! [`HookReader`]: kiln_providers::claude::hooks::HookReader

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kiln_providers::claude::hooks::{SETTLE, Wanted};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use super::recording::Launch;
use crate::orchestrator::Orchestrator;

const POLL: Duration = Duration::from_millis(250);
/// How often the transcript of a CLI that has sent no hook is looked for, among all of Claude's.
const LOOK: Duration = Duration::from_secs(3);
/// The most read at once. Of more than that, only the end can matter.
const MOST: u64 = 4 * 1024 * 1024;

pub(super) struct Watch {
    pub orchestrator: Orchestrator,
    pub launch: Arc<Launch>,
    pub titles: UnboundedReceiver<String>,
    pub instance_id: String,
    /// The session the CLI was started with.
    pub session_id: String,
}

impl Watch {
    /// Watches until the task is aborted.
    pub(super) async fn run(mut self) {
        let mut poll = tokio::time::interval(POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut settles: Option<Instant> = None;
        let mut titled = true;
        let mut found: Option<PathBuf> = None;
        let mut look = Instant::now();
        let mut tail = Tail::default();
        loop {
            tokio::select! {
                title = self.titles.recv(), if titled => match title {
                    Some(title) => {
                        let may_be_over = self.launch.title(&title);
                        settles = may_be_over.then(|| Instant::now() + SETTLE);
                    }
                    None => titled = false,
                },
                () = tokio::time::sleep_until(settles.unwrap_or_else(Instant::now)),
                    if settles.is_some() =>
                {
                    settles = None;
                    self.launch.observe(|reader| reader.settled());
                }
                _ = poll.tick() => {
                    self.launch.observe(|reader| reader.check());
                    let path = match self.launch.wanted() {
                        Wanted::Nothing => None,
                        Wanted::File(path) => Some(path),
                        Wanted::Launched => {
                            if found.is_none() && Instant::now() >= look {
                                found = self.find().await;
                                look = Instant::now() + LOOK;
                            }
                            found.clone()
                        }
                    };
                    if let Some(path) = path {
                        let lines;
                        (tail, lines) = read(tail, path).await;
                        if !lines.is_empty() {
                            self.launch.observe(|reader| reader.transcript(&lines));
                        }
                    }
                }
            }
        }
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

/// The whole lines added to `path`. One that cannot be read has none.
async fn read(mut tail: Tail, path: PathBuf) -> (Tail, Vec<u8>) {
    if tail.path != path {
        tail = Tail { path, offset: 0 };
    }
    tokio::task::spawn_blocking(move || {
        let lines = tail.read().unwrap_or_else(|error| {
            tracing::debug!(%error, "could not read a Claude transcript");
            Vec::new()
        });
        (tail, lines)
    })
    .await
    .unwrap_or_default()
}

impl Tail {
    fn read(&mut self) -> std::io::Result<Vec<u8>> {
        let size = size(&self.path)?;
        if size < self.offset {
            self.offset = 0;
        }
        if size == self.offset {
            return Ok(Vec::new());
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
        Ok(lines)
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
