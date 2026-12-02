//! Stream resume decisions and event-log pruning.
//!
//! A client that reconnects with a cursor (`afterSequence`) either gets the events it missed or,
//! when that would be too much or the log no longer has them, a fresh snapshot. The thresholds
//! are upstream's (`ThreadStream.ts:18-23`, `ShellStream.ts:45-80`). The store makes the
//! decision from the log alone; building the snapshot and any coalescing of consecutive
//! `*.updated` events is the stream layer's job.

use chrono::Duration;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{EventBody, StoredEvent};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::db::Store;
use crate::error::Result;
use crate::event::LoggedEvent;
use crate::log;

/// A thread replay of more than this many events, or more than [`THREAD_REPLAY_MAX_BYTES`] of
/// payload, becomes a snapshot.
pub const THREAD_REPLAY_MAX_EVENTS: u64 = 128;
pub const THREAD_REPLAY_MAX_BYTES: u64 = 1024 * 1024;
pub const SHELL_REPLAY_MAX_EVENTS: u64 = 1000;
pub const SHELL_REPLAY_MAX_BYTES: u64 = 8 * 1024 * 1024;

const PRUNED_THROUGH: &str = "event-log-pruned-through";

#[derive(Clone, Debug, PartialEq)]
pub enum ThreadResume {
    /// Send these events (possibly none) after the cursor.
    Replay(Vec<StoredEvent>),
    /// Send a fresh snapshot instead.
    Snapshot,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShellResume {
    /// Thread and project events after the cursor. The stream layer still filters (e.g.
    /// subagent transcript events) and re-reads the touched shells.
    Replay(Vec<LoggedEvent>),
    Snapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneReport {
    pub deleted: u64,
    pub pruned_through: u64,
}

fn pruned_through(conn: &Connection) -> Result<u64> {
    Ok(conn
        .query_row(
            "SELECT last_sequence FROM projection_metadata WHERE name = ?1",
            params![PRUNED_THROUGH],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0) as u64)
}

/// Count and payload size of the events after `after` (one thread's, or all).
fn measure(conn: &Connection, after: u64, thread: Option<&ThreadId>) -> Result<(u64, u64)> {
    let (count, bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(payload_bytes), 0) FROM orchestration_events
         WHERE sequence > ?1 AND (?2 IS NULL OR (aggregate_kind = 'thread' AND stream_id = ?2))",
        params![after as i64, thread.map(ThreadId::as_str)],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((count as u64, bytes as u64))
}

impl Store {
    /// The highest sequence whose events may have been deleted. A cursor below it cannot be
    /// replayed.
    pub fn pruned_through(&self) -> Result<u64> {
        self.read(|conn| pruned_through(conn))
    }

    /// Decides how to resume a thread stream from `after` (the client's global cursor).
    ///
    /// Snapshot when: the cursor is past the head (the client is ahead of this log) or below
    /// `pruned_through`; the replay would exceed 128 events or 1 MiB; or it contains a
    /// `thread.created` for a thread that still exists (it was recreated). A cursor at the head
    /// replays nothing. When the replay contains a `thread.deleted`, it starts at the last one.
    pub fn thread_resume(&self, thread_id: &ThreadId, after: u64) -> Result<ThreadResume> {
        self.read(|conn| {
            let tx = conn.transaction()?;
            let head = log::head(&tx)?;
            if after > head {
                return Ok(ThreadResume::Snapshot);
            }
            if after == head {
                return Ok(ThreadResume::Replay(Vec::new()));
            }
            if after < pruned_through(&tx)? {
                return Ok(ThreadResume::Snapshot);
            }
            let (count, bytes) = measure(&tx, after, Some(thread_id))?;
            if count > THREAD_REPLAY_MAX_EVENTS || bytes > THREAD_REPLAY_MAX_BYTES {
                return Ok(ThreadResume::Snapshot);
            }
            let mut events: Vec<StoredEvent> = log::read_after(&tx, after, Some(thread_id), None)?
                .into_iter()
                .filter_map(LoggedEvent::into_stored)
                .collect();
            let recreated = events
                .iter()
                .any(|e| matches!(e.event.body, EventBody::ThreadCreated(_)));
            if recreated {
                let live: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL)",
                    params![thread_id.as_str()],
                    |row| row.get(0),
                )?;
                if live {
                    return Ok(ThreadResume::Snapshot);
                }
            }
            if let Some(last_deleted) = events
                .iter()
                .rposition(|e| e.event.body.event_type() == "thread.deleted")
            {
                events.drain(..last_deleted);
            }
            Ok(ThreadResume::Replay(events))
        })
    }

    /// Decides how to resume the shell stream from `after`: replay when the gap is at most 1,000
    /// events and 8 MiB and the cursor is at or above `pruned_through`; a cursor at the head
    /// always replays (nothing).
    pub fn shell_resume(&self, after: u64) -> Result<ShellResume> {
        self.read(|conn| {
            let tx = conn.transaction()?;
            let head = log::head(&tx)?;
            if after > head {
                return Ok(ShellResume::Snapshot);
            }
            if after == head {
                return Ok(ShellResume::Replay(Vec::new()));
            }
            if after < pruned_through(&tx)? {
                return Ok(ShellResume::Snapshot);
            }
            let (count, bytes) = measure(&tx, after, None)?;
            if count > SHELL_REPLAY_MAX_EVENTS || bytes > SHELL_REPLAY_MAX_BYTES {
                return Ok(ShellResume::Snapshot);
            }
            Ok(ShellResume::Replay(log::read_after(
                &tx, after, None, None,
            )?))
        })
    }

    /// Deletes events older than `age`, keeping projections and receipts (a receipt replayed
    /// after its events were pruned returns fewer events, or none).
    ///
    /// Publishes `pruned_through` (the end of the log's all-older prefix) before deleting,
    /// in the same transaction. Never deleted: creation events, and the newest event of each
    /// stream (it keeps `stream_version` and the sequence high-water mark). Upstream also keeps
    /// `run.updated` rows with status `running`; we don't yet.
    pub fn prune_events_older_than(&self, age: Duration) -> Result<PruneReport> {
        let now = self.now_text();
        let cutoff = kiln_protocol::time::Timestamp::new(self.now() - age).to_string();
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Only the prefix of the log that is entirely older than the cutoff goes: an event
            // stamped out of order (provider ingestion) must not drag newer ones with it.
            let first_recent: Option<i64> = tx.query_row(
                "SELECT MIN(sequence) FROM orchestration_events WHERE occurred_at >= ?1",
                params![cutoff],
                |row| row.get(0),
            )?;
            let through = match first_recent {
                Some(first) => first - 1,
                None => log::head(&tx)? as i64,
            };
            if through <= pruned_through(&tx)? as i64 {
                return Ok(PruneReport { deleted: 0, pruned_through: pruned_through(&tx)? });
            }
            tx.execute(
                "INSERT INTO projection_metadata (name, last_sequence, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET last_sequence = MAX(last_sequence, excluded.last_sequence), updated_at = excluded.updated_at",
                params![PRUNED_THROUGH, through, now],
            )?;
            let deleted = tx.execute(
                "DELETE FROM orchestration_events
                 WHERE sequence <= ?1
                   AND event_type NOT IN ('thread.created', 'project.created')
                   AND sequence <> (SELECT MAX(newest.sequence) FROM orchestration_events newest
                                    WHERE newest.aggregate_kind = orchestration_events.aggregate_kind
                                      AND newest.stream_id = orchestration_events.stream_id)",
                params![through],
            )? as u64;
            let report = PruneReport { deleted, pruned_through: pruned_through(&tx)? };
            tx.commit()?;
            Ok(report)
        })
    }
}
