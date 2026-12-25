//! Terminal threads (Kiln-only): the threads that run in their provider's own CLI. A row is
//! written in the commit that creates its thread, so no thread is ever seen without its surface.
//! A thread without a row is a Chat thread.

use std::collections::HashSet;

use kiln_protocol::ids::ThreadId;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{Result, Store};

pub(crate) const MIGRATION: &str = "
CREATE TABLE IF NOT EXISTS terminal_threads (
  thread_id TEXT PRIMARY KEY,
  native_session_id TEXT NOT NULL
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

impl Store {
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
