//! The one-transaction commit: receipt → events → projections → effects → receipt result.

use std::collections::BTreeSet;

use kiln_protocol::ids::CommandId;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::db::Store;
use crate::error::{Result, StoreError};
use crate::event::{AggregateKind, LoggedEvent, NewEvent};
use crate::log;
use crate::outbox::{self, EffectCancel, NewEffect};
use crate::projection;
use crate::shell;
use crate::terminal_threads::{self, TerminalThread};

/// Names the command a commit answers, for idempotency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandReceipt {
    pub command_id: CommandId,
    pub aggregate_kind: AggregateKind,
    /// Thread or project id.
    pub aggregate_id: String,
    pub command_type: String,
}

/// Everything one command (or one provider-ingestion batch) changes, written atomically.
#[derive(Clone, Debug, Default)]
pub struct Commit {
    pub command_receipt: Option<CommandReceipt>,
    pub events: Vec<NewEvent>,
    pub effects: Vec<NewEffect>,
    /// Unsettled effects to cancel in the same transaction (e.g. on `thread.delete`).
    pub cancel_effects: Vec<EffectCancel>,
    /// The thread these events create runs in its provider's CLI.
    pub terminal_thread: Option<TerminalThread>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Committed {
    /// The sequence of the command's last event (the receipt's `result_sequence`).
    pub sequence: u64,
    pub events: Vec<LoggedEvent>,
    /// `true` when the receipt already existed: nothing was written, `events` are the stored ones.
    pub replayed: bool,
}

struct StoredReceipt {
    aggregate_kind: String,
    aggregate_id: String,
    result_sequence: u64,
    status: String,
    error: Option<String>,
}

fn find_receipt(conn: &Connection, command_id: &CommandId) -> Result<Option<StoredReceipt>> {
    Ok(conn
        .query_row(
            "SELECT aggregate_kind, aggregate_id, result_sequence, status, error FROM orchestration_command_receipts WHERE command_id = ?1",
            params![command_id.as_str()],
            |row| {
                Ok(StoredReceipt {
                    aggregate_kind: row.get(0)?,
                    aggregate_id: row.get(1)?,
                    result_sequence: row.get::<_, i64>(2)? as u64,
                    status: row.get(3)?,
                    error: row.get(4)?,
                })
            },
        )
        .optional()?)
}

/// What an earlier attempt of the command left behind (`None`: the id is new).
fn existing_outcome(conn: &Connection, receipt: &CommandReceipt) -> Result<Option<Committed>> {
    let Some(existing) = find_receipt(conn, &receipt.command_id)? else {
        return Ok(None);
    };
    if existing.status == "rejected" {
        return Err(StoreError::CommandPreviouslyRejected {
            command_id: receipt.command_id.clone(),
            error: existing.error.unwrap_or_default(),
        });
    }
    if existing.aggregate_kind != receipt.aggregate_kind.as_str()
        || existing.aggregate_id != receipt.aggregate_id
    {
        return Err(StoreError::CommandIdConflict {
            command_id: receipt.command_id.clone(),
            existing_kind: existing.aggregate_kind,
            existing_id: existing.aggregate_id,
        });
    }
    Ok(Some(Committed {
        sequence: existing.result_sequence,
        events: log::events_for_command(conn, &receipt.command_id)?,
        replayed: true,
    }))
}

fn aggregate_head(conn: &Connection, kind: AggregateKind, id: &str) -> Result<u64> {
    let head: Option<i64> = conn.query_row(
        "SELECT MAX(sequence) FROM orchestration_events WHERE aggregate_kind = ?1 AND stream_id = ?2",
        params![kind.as_str(), id],
        |row| row.get(0),
    )?;
    Ok(head.unwrap_or(0) as u64)
}

fn commit_in_tx(conn: &Connection, commit: &Commit, now: &str) -> Result<Committed> {
    let receipt = commit.command_receipt.as_ref();
    if let Some(receipt) = receipt {
        if let Some(replayed) = existing_outcome(conn, receipt)? {
            return Ok(replayed);
        }
        conn.execute(
            "INSERT INTO orchestration_command_receipts (command_id, aggregate_kind, aggregate_id, command_type, accepted_at, result_sequence, status)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 'accepted')",
            params![
                receipt.command_id.as_str(),
                receipt.aggregate_kind.as_str(),
                receipt.aggregate_id,
                receipt.command_type,
                now
            ],
        )?;
    }

    let command_id = receipt.map(|r| &r.command_id);
    let mut touched = BTreeSet::new();
    let mut logged = Vec::with_capacity(commit.events.len());
    for event in &commit.events {
        let sequence = log::append(conn, event, command_id)?;
        projection::apply(conn, event, &mut touched)?;
        terminal_threads::apply(conn, event)?;
        logged.push(LoggedEvent {
            sequence,
            command_id: command_id.cloned(),
            event: event.clone(),
        });
    }
    shell::refresh(conn, &touched)?;
    if let Some(thread) = &commit.terminal_thread {
        terminal_threads::insert(conn, thread)?;
    }

    for effect in &commit.effects {
        outbox::enqueue(conn, effect, command_id, now)?;
    }
    for cancel in &commit.cancel_effects {
        outbox::cancel_unsettled(conn, &cancel.thread_id, cancel.effect_types.as_deref(), now)?;
    }

    let sequence = match (logged.last(), receipt) {
        (Some(last), _) => last.sequence,
        (None, Some(r)) => aggregate_head(conn, r.aggregate_kind, &r.aggregate_id)?,
        (None, None) => log::head(conn)?,
    };
    if let Some(receipt) = receipt {
        conn.execute(
            "UPDATE orchestration_command_receipts SET result_sequence = ?1 WHERE command_id = ?2",
            params![sequence as i64, receipt.command_id.as_str()],
        )?;
    }
    Ok(Committed {
        sequence,
        events: logged,
        replayed: false,
    })
}

impl Store {
    /// What an earlier attempt of this command left behind, without writing anything: `None` for
    /// a command id never seen, the stored events for an accepted one, an error for one that was
    /// rejected or belongs to another aggregate.
    pub fn replay_command(&self, receipt: &CommandReceipt) -> Result<Option<Committed>> {
        self.read(|conn| existing_outcome(conn, receipt))
    }

    /// Finds the thread assigned to an accepted creation when the caller supplied no thread ID.
    pub fn accepted_thread_create_id(&self, command_id: &CommandId) -> Result<Option<String>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT aggregate_id FROM orchestration_command_receipts
                     WHERE command_id = ?1 AND aggregate_kind = 'thread'
                       AND command_type = 'thread.create' AND status = 'accepted'",
                    params![command_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Writes a command's whole outcome in one transaction, or nothing at all.
    ///
    /// With a receipt, a retry of the same command id writes nothing and returns the stored
    /// events with `replayed: true`. A receipt recorded as rejected fails the same way again.
    pub fn commit(&self, commit: Commit) -> Result<Committed> {
        let now = self.now_text();
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let committed = commit_in_tx(&tx, &commit, &now)?;
            if committed.replayed {
                return Ok(committed); // dropping the transaction rolls back (nothing was written)
            }
            tx.commit()?;
            Ok(committed)
        })
    }

    /// Provider-ingestion variant: events (and their projections) without a command receipt.
    pub fn write_events(&self, events: Vec<NewEvent>) -> Result<Committed> {
        self.commit(Commit {
            events,
            ..Commit::default()
        })
    }

    /// Records a command as rejected, so retrying its id fails the same way. A command that was
    /// already recorded is left alone.
    pub fn record_rejected(&self, receipt: &CommandReceipt, error: &str) -> Result<()> {
        let now = self.now_text();
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let head = aggregate_head(&tx, receipt.aggregate_kind, &receipt.aggregate_id)?;
            tx.execute(
                "INSERT OR IGNORE INTO orchestration_command_receipts (command_id, aggregate_kind, aggregate_id, command_type, accepted_at, result_sequence, status, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'rejected', ?7)",
                params![
                    receipt.command_id.as_str(),
                    receipt.aggregate_kind.as_str(),
                    receipt.aggregate_id,
                    receipt.command_type,
                    now,
                    head as i64,
                    error
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
}
