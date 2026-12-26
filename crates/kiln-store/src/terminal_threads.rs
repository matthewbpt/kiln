//! Terminal threads (Kiln-only): the threads that run in their provider's own CLI. A row is
//! written in the commit that creates its thread, so no thread is ever seen without its surface.
//! A thread without a row is a Chat thread.

use std::collections::HashSet;

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{EventBody, MessageRole, ThreadChange};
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

/// The message a thread was started with, until its CLI has taken it.
pub(crate) const FIRST_MESSAGE_MIGRATION: &str = "
CREATE TABLE IF NOT EXISTS terminal_threads_first_message (
  thread_id TEXT PRIMARY KEY,
  text TEXT NOT NULL
);
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalThread {
    pub thread_id: ThreadId,
    /// The CLI's own id for its conversation. `None`: the provider has not named it yet. (In the
    /// table that is an empty text.)
    pub native_session_id: Option<String>,
    /// What the user wrote before the CLI opened, which the CLI has not taken yet.
    pub first_message: Option<String>,
}

/// What became of [`Store::claim_terminal_session`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionClaim {
    /// It is the thread's from now on.
    Claimed,
    /// It already was the one the thread is in.
    Kept,
    /// It belongs to this other thread, so nothing was stored.
    Refused(ThreadId),
}

/// The thread is created, and its CLI is about to be started: if Kiln ends first, that is made up
/// for when it starts again.
pub(crate) fn insert(conn: &Connection, thread: &TerminalThread) -> Result<()> {
    conn.execute(
        "INSERT INTO terminal_threads (thread_id, native_session_id) VALUES (?1, ?2)",
        params![
            thread.thread_id.as_str(),
            thread.native_session_id.as_deref().unwrap_or_default()
        ],
    )?;
    if let Some(text) = &thread.first_message {
        conn.execute(
            "INSERT INTO terminal_threads_first_message (thread_id, text) VALUES (?1, ?2)",
            params![thread.thread_id.as_str(), text],
        )?;
    }
    set_meant_to_run(conn, &thread.thread_id, true)
}

fn forget_first_message(conn: &Connection, thread_id: &ThreadId) -> Result<()> {
    conn.execute(
        "DELETE FROM terminal_threads_first_message WHERE thread_id = ?1",
        params![thread_id.as_str()],
    )?;
    Ok(())
}

/// The live threads that are, or have been, in the native conversation.
fn threads_in(conn: &Connection, native_id: &str) -> Result<Vec<ThreadId>> {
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
}

fn find(conn: &Connection, thread_id: &ThreadId) -> Result<Option<TerminalThread>> {
    Ok(conn
        .query_row(
            "SELECT NULLIF(tt.native_session_id, ''), first.text
               FROM terminal_threads AS tt
               LEFT JOIN terminal_threads_first_message AS first
                 ON first.thread_id = tt.thread_id
              WHERE tt.thread_id = ?1",
            params![thread_id.as_str()],
            |row| {
                Ok(TerminalThread {
                    thread_id: thread_id.clone(),
                    native_session_id: row.get(0)?,
                    first_message: row.get(1)?,
                })
            },
        )
        .optional()?)
}

/// The CLI of a thread that is archived or deleted is not started again. One whose thread has a
/// message of the user has taken the first: with the same commit, so that a crash neither loses it
/// nor has it sent twice.
pub(crate) fn apply(conn: &Connection, event: &NewEvent) -> Result<()> {
    let NewEvent::Thread(event) = event else {
        return Ok(());
    };
    match &event.body {
        EventBody::ThreadChanged(ThreadChange::Archived, thread) => {
            set_meant_to_run(conn, &thread.id, false)
        }
        EventBody::ThreadChanged(ThreadChange::Deleted, thread) => {
            forget_first_message(conn, &thread.id)?;
            set_meant_to_run(conn, &thread.id, false)
        }
        EventBody::MessageUpdated(message) if message.role == MessageRole::User => {
            forget_first_message(conn, &message.thread_id)
        }
        _ => Ok(()),
    }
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

    /// The thread's CLI is in this conversation, which the thread goes on with unless it belongs
    /// to another one: no two threads ever resume the same.
    pub fn claim_terminal_session(
        &self,
        thread_id: &ThreadId,
        native_session_id: &str,
    ) -> Result<SessionClaim> {
        self.write(|conn| {
            let tx = conn.transaction()?;
            let owners = threads_in(&tx, native_session_id)?;
            if !owners.contains(thread_id)
                && let Some(owner) = owners.into_iter().next()
            {
                return Ok(SessionClaim::Refused(owner));
            }
            let changed = tx.execute(
                "UPDATE terminal_threads SET native_session_id = ?2
                  WHERE thread_id = ?1 AND native_session_id <> ?2",
                params![thread_id.as_str(), native_session_id],
            )?;
            tx.commit()?;
            Ok(if changed > 0 {
                SessionClaim::Claimed
            } else {
                SessionClaim::Kept
            })
        })
    }

    /// The live threads that are, or have been, in the native conversation.
    pub fn threads_in_conversation(&self, native_id: &str) -> Result<Vec<ThreadId>> {
        self.read(|conn| threads_in(conn, native_id))
    }

    /// The thread's CLI has its first message although the thread could not record it, so it is not
    /// given it again.
    pub fn first_message_taken(&self, thread_id: &ThreadId) -> Result<()> {
        self.write(|conn| forget_first_message(conn, thread_id))
    }

    /// The thread's CLI, or `None` for a Chat thread (and one that does not exist).
    pub fn terminal_thread(&self, thread_id: &ThreadId) -> Result<Option<TerminalThread>> {
        self.read(|conn| find(conn, thread_id))
    }
}
