//! Turns another program added to a Claude session Kiln also uses: someone ran
//! `claude --resume` on a thread's session in a terminal.
//!
//! Kiln resumes Claude at the last message it recorded and an open session never rereads its
//! transcript, so without this those turns would be lost. [`find`] compares the transcript's active
//! branch with that message.
//!
//! Some are lost all the same: when background work wakes Claude in the open session, it goes on
//! from its own last message and leaves them on a branch of their own. Those are told of.
//!
//! The transcript is an undocumented format. Whatever is not understood is ignored, and what
//! cannot be read counts as nothing added.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Utc};
use kiln_protocol::orchestration::{Run, RunStatus, ThreadProjection};
use kiln_providers::claude::transcript::{Kind, Row, rows};
use kiln_providers::provider::driver_kind;

use crate::orchestrator::Orchestrator;

/// How much of the transcript's end is read, one after the other, until Kiln's last message is
/// found. It is nearly always in the first; the last reads the whole file.
const TAILS: [u64; 3] = [2 * 1024 * 1024, 32 * 1024 * 1024, u64::MAX];

/// The turns another program added to a run's Claude session.
#[derive(Default)]
pub(crate) struct Outside {
    /// Where to resume the session so that it includes those after Kiln's last known message.
    /// `None`: there are none.
    pub resume_at: Option<String>,
    /// The conversation went on without some, which the thread has not been told.
    pub left_behind: bool,
}

/// What the notices of a run about these turns are called, by the start of their item's id.
pub(crate) const INCLUDED_NOTICE: &str = "terminal-turns";
pub(crate) const LEFT_BEHIND_NOTICE: &str = "terminal-turns-left-behind";

/// Looks for turns another program added to the run's session.
pub(crate) async fn find(
    orchestrator: &Orchestrator,
    projection: &ThreadProjection,
    run: &Run,
) -> Outside {
    look(orchestrator, projection, run)
        .await
        .unwrap_or_default()
}

async fn look(
    orchestrator: &Orchestrator,
    projection: &ThreadProjection,
    run: &Run,
) -> Option<Outside> {
    let instance = run.provider_instance_id.as_str();
    if orchestrator.inner.providers.get(instance)?.driver != driver_kind::CLAUDE_AGENT {
        return None;
    }
    let thread = projection
        .provider_threads
        .iter()
        .find(|pt| Some(&pt.id) == run.provider_thread_id.as_ref())?;
    let session = thread.native_thread_ref.as_ref()?.native_id.clone()?;
    let head = thread
        .native_conversation_head_ref
        .as_ref()?
        .native_id
        .clone()?;
    // Rows that follow the head and were there when it was rewound to are what was undone. (A
    // head recorded since then has nothing older after it.)
    let rewound_at = projection
        .runs
        .iter()
        .filter(|r| r.provider_thread_id.as_ref() == Some(&thread.id))
        .filter(|r| r.status == RunStatus::RolledBack)
        .filter_map(|r| Some(r.completed_at?.as_datetime()))
        .max();
    let told_at = projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .filter(|item| item.id.as_str().starts_with(INCLUDED_NOTICE))
        .map(|item| item.updated_at.as_datetime())
        .max();
    let transcript =
        crate::import::sessions::claude_transcript(orchestrator, instance, &session).await?;
    tokio::task::spawn_blocking(move || {
        let known = Known {
            head,
            entrypoint: transcript.entrypoint,
            rewound_at,
            told_at,
        };
        added(&transcript.path, &known)
            .inspect_err(|error| tracing::debug!(%error, "could not read a Claude transcript"))
            .ok()
    })
    .await
    .ok()
    .flatten()
}

/// What Kiln knows about the conversation.
struct Known {
    /// Its last message.
    head: String,
    /// What Kiln's own sessions sign their rows with.
    entrypoint: String,
    rewound_at: Option<DateTime<Utc>>,
    /// When the thread was last told of such turns.
    told_at: Option<DateTime<Utc>>,
}

impl Known {
    fn undone(&self, row: &Row) -> bool {
        matches!((row.written, self.rewound_at), (Some(written), Some(at)) if written <= at)
    }

    /// Whether another program wrote the row, and it is part of a turn.
    fn theirs(&self, row: &Row) -> bool {
        matches!(row.kind, Kind::Prompt { .. } | Kind::Reply)
            && row
                .entrypoint
                .as_deref()
                .is_some_and(|by| by != self.entrypoint)
    }
}

fn added(path: &Path, known: &Known) -> std::io::Result<Outside> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    for tail in TAILS {
        let start = size.saturating_sub(tail);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.by_ref().take(size - start).read_to_end(&mut bytes)?;
        let rows = rows(&bytes);
        let left_behind = left_behind(&rows, known);
        let branch = branch_after_head(&rows, &known.head);
        if branch.is_some() || start == 0 {
            return Ok(Outside {
                resume_at: branch.and_then(|branch| resume_at(&branch, known)),
                left_behind,
            });
        }
    }
    Ok(Outside::default())
}

/// The active branch after `head`, newest first: from the conversation's last message back
/// along the parent links, as file order means nothing once a transcript has forked. Empty when
/// nothing follows. `None` when these rows do not lead to `head`.
fn branch_after_head<'a>(rows: &'a [Row], head: &str) -> Option<Vec<&'a Row>> {
    let mut by_id: HashMap<&str, &Row> = rows.iter().map(|row| (row.uuid.as_str(), row)).collect();
    let head_message = by_id.get(head).and_then(|row| row.message_id.as_deref());
    let mut next = rows
        .iter()
        .rev()
        .find(|row| row.kind != Kind::Other)
        .map(|row| row.uuid.as_str());
    let mut branch = Vec::new();
    while let Some(uuid) = next {
        // Taken out, so a loop ends.
        let row = by_id.remove(uuid)?;
        // Parallel tool calls are rows of one message, and what follows hangs on only one.
        let same_message = head_message.is_some() && row.message_id.as_deref() == head_message;
        if row.uuid == head || same_message {
            return Some(branch);
        }
        branch.push(row);
        next = row.parent.as_deref();
    }
    None
}

/// The newest message of `branch` to resume at, if another program added a turn to it.
fn resume_at(branch: &[&Row], known: &Known) -> Option<String> {
    // What follows an undone row is undone as well, whoever wrote it.
    if branch.iter().any(|row| known.undone(row)) {
        return None;
    }
    if !branch.iter().any(|row| known.theirs(row)) {
        return None;
    }
    // Claude drops the rows of a stop at the end before it looks for the one to resume at
    // (`claudeMessagesBeforeTrailingAborts` in T3).
    let mut tool_stopped = false;
    branch
        .iter()
        .find(|row| match row.kind {
            Kind::Prompt { .. } | Kind::Reply | Kind::Context => true,
            Kind::Stopped { during_tool } => {
                tool_stopped |= during_tool;
                false
            }
            Kind::RefusedTool => !tool_stopped,
            Kind::Other => false,
        })
        .map(|row| row.uuid.clone())
}

/// Whether Kiln's part of the conversation went another way than turns of another program: they
/// follow a message before its last one, after which Kiln's own session wrote something else.
fn left_behind(rows: &[Row], known: &Known) -> bool {
    let by_id: HashMap<&str, &Row> = rows.iter().map(|row| (row.uuid.as_str(), row)).collect();
    let parent = |row: &Row| row.parent.as_deref().and_then(|id| by_id.get(id).copied());
    // Kiln's way to its last message, and what came next on it after each.
    let mut next: HashMap<&str, &Row> = HashMap::new();
    let Some(head) = by_id.get(known.head.as_str()).copied() else {
        return false;
    };
    let mut row = head;
    while let Some(before) = parent(row) {
        if next.insert(&before.uuid, row).is_some() {
            return false;
        }
        row = before;
    }
    let news = |row: &&Row| {
        known.theirs(row)
            && row
                .written
                .is_some_and(|written| Some(written) > known.told_at)
    };
    // The rows already followed to where they lead.
    let mut seen: HashSet<&str> = HashSet::new();
    for turn in rows.iter().filter(news) {
        let mut row = turn;
        while row.uuid != known.head
            && !next.contains_key(row.uuid.as_str())
            && !known.undone(row)
            && seen.insert(&row.uuid)
            && let Some(before) = parent(row)
        {
            row = before;
        }
        // Rewound to in the other program, if that wrote what came next.
        if let Some(went_on) = next.get(row.uuid.as_str())
            && row.uuid != turn.uuid
            && went_on.entrypoint.as_deref() == Some(&known.entrypoint)
            // Another block of the same message.
            && (went_on.message_id.is_none() || went_on.message_id != row.message_id)
        {
            return true;
        }
    }
    false
}
