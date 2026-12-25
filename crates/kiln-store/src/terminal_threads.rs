//! Terminal threads (Kiln-only): the threads that run in their provider's own CLI. A row is
//! written in the commit that creates its thread, so no thread is ever seen without its surface.
//! A thread without a row is a Chat thread.

use std::collections::HashSet;

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{EventBody, ThreadChange};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{NewEvent, Result, Store};

pub(crate) const MIGRATION: &str = "
CREATE TABLE IF NOT EXISTS terminal_threads (
  thread_id TEXT PRIMARY KEY,
  native_session_id TEXT NOT NULL
);
";

/// The threads whose CLI is meant to be running, in the order they became so.
pub(crate) const MEANT_TO_RUN_MIGRATION: &str = "
CREATE TABLE IF NOT EXISTS terminal_threads_meant_to_run (
  id INTEGER PRIMARY KEY,
  thread_id TEXT NOT NULL UNIQUE
);
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalThread {
    pub thread_id: ThreadId,
    /// The CLI's own id for its conversation.
    pub native_session_id: String,
}

pub(crate) fn insert(conn: &Connection, thread: &TerminalThread) -> Result<()> {
    conn.execute(
        "INSERT INTO terminal_threads (thread_id, native_session_id) VALUES (?1, ?2)",
        params![thread.thread_id.as_str(), thread.native_session_id],
    )?;
    Ok(())
}

/// The CLI of a thread that is archived or deleted is not started again.
pub(crate) fn apply(conn: &Connection, event: &NewEvent) -> Result<()> {
    if let NewEvent::Thread(event) = event
        && let EventBody::ThreadChanged(ThreadChange::Archived | ThreadChange::Deleted, thread) =
            &event.body
    {
        set_meant_to_run(conn, &thread.id, false)?;
    }
    Ok(())
}

fn set_meant_to_run(conn: &Connection, thread_id: &ThreadId, on: bool) -> Result<()> {
    conn.execute(
        if on {
            "INSERT INTO terminal_threads_meant_to_run (thread_id) VALUES (?1)
             ON CONFLICT (thread_id) DO NOTHING"
        } else {
            "DELETE FROM terminal_threads_meant_to_run WHERE thread_id = ?1"
        },
        params![thread_id.as_str()],
    )?;
    Ok(())
}

impl Store {
    /// The threads whose CLI is meant to be running, also after a restart; the newest first.
    pub fn terminals_meant_to_run(&self) -> Result<Vec<ThreadId>> {
        self.read(|conn| {
            let mut found = conn
                .prepare("SELECT thread_id FROM terminal_threads_meant_to_run ORDER BY id DESC")?;
            let ids = found.query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn set_terminal_meant_to_run(&self, thread_id: &ThreadId, on: bool) -> Result<()> {
        self.write(|conn| set_meant_to_run(conn, thread_id, on))
    }

    /// Every Terminal thread.
    pub fn terminal_ids(&self) -> Result<HashSet<ThreadId>> {
        self.read(|conn| {
            let mut found = conn.prepare("SELECT thread_id FROM terminal_threads")?;
            let ids = found.query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The thread's CLI went on in another conversation.
    pub fn set_terminal_session(
        &self,
        thread_id: &ThreadId,
        native_session_id: &str,
    ) -> Result<()> {
        self.write(|conn| {
            conn.execute(
                "UPDATE terminal_threads SET native_session_id = ?2 WHERE thread_id = ?1",
                params![thread_id.as_str(), native_session_id],
            )?;
            Ok(())
        })
    }

    /// The live threads that are, or have been, in the native conversation.
    pub fn threads_in_conversation(&self, native_id: &str) -> Result<Vec<ThreadId>> {
        self.read(|conn| {
            let mut found = conn.prepare(
                "SELECT t.thread_id FROM projection_threads AS t
                  WHERE t.deleted_at IS NULL
                    AND (EXISTS (SELECT 1 FROM terminal_threads AS tt
                                  WHERE tt.thread_id = t.thread_id AND tt.native_session_id = ?1)
                      OR EXISTS (SELECT 1 FROM projection_provider_threads AS pt
                                  WHERE pt.thread_id = t.thread_id
                                    AND json_extract(pt.payload_json, '$.nativeThreadRef.nativeId') = ?1))",
            )?;
            let ids = found.query_map(params![native_id], |row| {
                Ok(ThreadId::new(row.get::<_, String>(0)?))
            })?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The thread's CLI, or `None` for a Chat thread (and one that does not exist).
    pub fn terminal_thread(&self, thread_id: &ThreadId) -> Result<Option<TerminalThread>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT native_session_id FROM terminal_threads WHERE thread_id = ?1",
                    params![thread_id.as_str()],
                    |row| {
                        Ok(TerminalThread {
                            thread_id: thread_id.clone(),
                            native_session_id: row.get(0)?,
                        })
                    },
                )
                .optional()?)
        })
    }
}
