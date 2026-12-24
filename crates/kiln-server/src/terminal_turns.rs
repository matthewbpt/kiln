//! Turns another program added to a Claude session Kiln also uses: someone ran
//! `claude --resume` on a thread's session in a terminal.
//!
//! Kiln resumes Claude at the last message it recorded and an open session never rereads its
//! transcript, so without this those turns would be lost. [`resume_point`] compares the
//! transcript's active branch with that message.
//!
//! The transcript is an undocumented format. Whatever is not understood is ignored, and what
//! cannot be read counts as nothing added.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Utc};
use kiln_protocol::orchestration::{Run, RunStatus, ThreadProjection};
use serde_json::Value;

use crate::orchestrator::Orchestrator;

/// How much of the transcript's end is read, one after the other, until Kiln's last message is
/// found. It is nearly always in the first; the last reads the whole file.
const TAILS: [u64; 3] = [2 * 1024 * 1024, 32 * 1024 * 1024, u64::MAX];

/// Where to resume the run's Claude session so that it includes turns another program added
/// after Kiln's last known message. `None`: there are none.
pub(crate) async fn resume_point(
    orchestrator: &Orchestrator,
    projection: &ThreadProjection,
    run: &Run,
) -> Option<String> {
    let instance = run.provider_instance_id.as_str();
    if orchestrator.inner.providers.get(instance)?.driver != "claudeAgent" {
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
    let transcript =
        crate::import::sessions::claude_transcript(orchestrator, instance, &session).await?;
    tokio::task::spawn_blocking(move || {
        let known = Known {
            head,
            entrypoint: transcript.entrypoint,
            rewound_at,
        };
        added(&transcript.path, &known)
            .inspect_err(|error| tracing::debug!(%error, "could not read a Claude transcript"))
            .ok()
            .flatten()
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
}

fn added(path: &Path, known: &Known) -> std::io::Result<Option<String>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    for tail in TAILS {
        let start = size.saturating_sub(tail);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.by_ref().take(size - start).read_to_end(&mut bytes)?;
        if let Some(branch) = branch_after_head(&rows(&bytes), &known.head) {
            return Ok(resume_at(&branch, known));
        }
        if start == 0 {
            break;
        }
    }
    Ok(None)
}

struct Row {
    uuid: String,
    parent: Option<String>,
    entrypoint: Option<String>,
    timestamp: Option<DateTime<Utc>>,
    /// Claude writes each block of one of its messages as a row; they share this.
    message_id: Option<String>,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Prompt,
    Reply,
    /// A tool's result, or the summary a compaction left.
    Context,
    /// The user stopped the turn (`during_tool`: while a tool ran).
    Stopped {
        during_tool: bool,
    },
    /// The result a stopped tool was given.
    RefusedTool,
    /// Part of the chain, but nothing said: attachments, commands, Claude's own notes.
    Other,
}

/// The conversation's rows, in file order. A line cut short, and any other, is left out.
fn rows(bytes: &[u8]) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let (Some(uuid), Some(kind)) = (text(&value["uuid"]), kind(&value)) else {
            continue;
        };
        let parent = if value["subtype"] == "compact_boundary" {
            // It starts a new chain. The `logicalParentUuid` it may name is often a row Claude
            // never wrote; when it did, it is the row before.
            rows.last().map(|row| row.uuid.clone())
        } else {
            text(&value["parentUuid"])
        };
        rows.push(Row {
            uuid,
            parent,
            entrypoint: text(&value["entrypoint"]),
            timestamp: value["timestamp"]
                .as_str()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc)),
            message_id: text(&value["message"]["id"]),
            kind,
        });
    }
    rows
}

/// `None`: not a row of the conversation.
fn kind(row: &Value) -> Option<Kind> {
    if row["isSidechain"] == true {
        return None;
    }
    let content = &row["message"]["content"];
    match row["type"].as_str()? {
        "attachment" | "system" => Some(Kind::Other),
        // The placeholder for a request that failed.
        "assistant" if row["message"]["model"] == "<synthetic>" => Some(Kind::Other),
        "assistant" => Some(Kind::Reply),
        "user" if row["isCompactSummary"] == true => Some(Kind::Context),
        "user" if row["isMeta"] == true || content.is_null() => Some(Kind::Other),
        "user" => Some(user_kind(content)),
        _ => None,
    }
}

fn user_kind(content: &Value) -> Kind {
    let block = &content[0];
    if block["type"] == "tool_result" {
        let refused = block["is_error"] == true
            && block["content"].as_str().is_some_and(|text| {
                text.starts_with("The user doesn't want to proceed with this tool use.")
            });
        return if refused {
            Kind::RefusedTool
        } else {
            Kind::Context
        };
    }
    let text = content.as_str().or(block["text"].as_str()).unwrap_or("");
    match text.trim() {
        "[Request interrupted by user]" => Kind::Stopped { during_tool: false },
        "[Request interrupted by user for tool use]" => Kind::Stopped { during_tool: true },
        text if text.starts_with("<command-name>") || text.starts_with("<local-command-") => {
            Kind::Other
        }
        _ => Kind::Prompt,
    }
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
    let undone = |row: &Row| match (row.timestamp, known.rewound_at) {
        (Some(written), Some(rewound)) => written <= rewound,
        _ => false,
    };
    // What follows an undone row is undone as well, whoever wrote it.
    if branch.iter().any(|row| undone(row)) {
        return None;
    }
    let theirs = |row: &Row| {
        matches!(row.kind, Kind::Prompt | Kind::Reply)
            && row
                .entrypoint
                .as_deref()
                .is_some_and(|by| by != known.entrypoint)
    };
    if !branch.iter().any(|row| theirs(row)) {
        return None;
    }
    // Claude drops the rows of a stop at the end before it looks for the one to resume at
    // (`claudeMessagesBeforeTrailingAborts` in T3).
    let mut tool_stopped = false;
    branch
        .iter()
        .find(|row| match row.kind {
            Kind::Prompt | Kind::Reply | Kind::Context => true,
            Kind::Stopped { during_tool } => {
                tool_stopped |= during_tool;
                false
            }
            Kind::RefusedTool => !tool_stopped,
            Kind::Other => false,
        })
        .map(|row| row.uuid.clone())
}
