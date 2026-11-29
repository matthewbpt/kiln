//! The event log: append inside a commit, and read it back.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value};
use t3_protocol::ids::{CommandId, ThreadId};
use t3_protocol::orchestration::DomainEvent;

use crate::db::Store;
use crate::error::{Result, StoreError};
use crate::event::{AggregateKind, LoggedEvent, NewEvent, ProjectEvent, ProjectEventBody};

pub(crate) const COLUMNS: &str = "sequence, event_id, aggregate_kind, stream_id, event_type, occurred_at, command_id, payload_json, metadata_json";

/// Appends one event and returns its sequence. Runs inside the commit's transaction.
pub(crate) fn append(
    conn: &Connection,
    event: &NewEvent,
    command_id: Option<&CommandId>,
) -> Result<u64> {
    let (kind, stream_id, event_id, event_type, occurred_at, actor, payload, metadata) = match event
    {
        NewEvent::Thread(e) => {
            let mut whole = match serde_json::to_value(e)? {
                Value::Object(map) => map,
                _ => {
                    return Err(StoreError::Corrupt(
                        "event did not encode as an object".into(),
                    ));
                }
            };
            let payload = whole.remove("payload").unwrap_or(Value::Null);
            let mut metadata = Map::new();
            for key in [
                "runId",
                "nodeId",
                "driver",
                "providerInstanceId",
                "rawEventId",
            ] {
                if let Some(value) = whole.remove(key) {
                    metadata.insert(key.to_owned(), value);
                }
            }
            let actor = if e.raw_event_id.is_some() {
                "provider"
            } else {
                "server"
            };
            (
                AggregateKind::Thread,
                e.thread_id.to_string(),
                e.id.to_string(),
                e.body.event_type().to_owned(),
                e.occurred_at.to_string(),
                actor,
                payload,
                Value::Object(metadata),
            )
        }
        NewEvent::Project(e) => {
            let payload = match &e.body {
                ProjectEventBody::Created(p) | ProjectEventBody::MetaUpdated(p) => {
                    serde_json::to_value(p)?
                }
                ProjectEventBody::Deleted { deleted_at } => {
                    serde_json::json!({ "projectId": e.project_id, "deletedAt": deleted_at })
                }
            };
            (
                AggregateKind::Project,
                e.project_id.to_string(),
                e.id.to_string(),
                e.body.event_type().to_owned(),
                e.occurred_at.to_string(),
                "server",
                payload,
                Value::Object(Map::new()),
            )
        }
    };
    let payload_json = serde_json::to_string(&payload)?;
    let stream_version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(stream_version) + 1, 0) FROM orchestration_events WHERE aggregate_kind = ?1 AND stream_id = ?2",
        params![kind.as_str(), stream_id],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, command_id, actor_kind, payload_json, payload_bytes, metadata_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            event_id,
            kind.as_str(),
            stream_id,
            stream_version,
            event_type,
            occurred_at,
            command_id.map(CommandId::as_str),
            actor,
            payload_json,
            payload_json.len() as i64,
            serde_json::to_string(&metadata)?,
        ],
    )?;
    Ok(conn.last_insert_rowid() as u64)
}

/// Decodes a row selected with [`COLUMNS`].
pub(crate) fn decode(row: &Row<'_>) -> Result<LoggedEvent> {
    let sequence: i64 = row.get(0)?;
    let event_id: String = row.get(1)?;
    let kind: String = row.get(2)?;
    let stream_id: String = row.get(3)?;
    let event_type: String = row.get(4)?;
    let occurred_at: String = row.get(5)?;
    let command_id: Option<String> = row.get(6)?;
    let payload: Value = serde_json::from_str(&row.get::<_, String>(7)?)?;
    let metadata: Value = serde_json::from_str(&row.get::<_, String>(8)?)?;
    let event = match AggregateKind::parse(&kind) {
        Some(AggregateKind::Thread) => {
            let mut whole = match metadata {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            whole.insert("id".into(), event_id.into());
            whole.insert("threadId".into(), stream_id.into());
            whole.insert("occurredAt".into(), occurred_at.into());
            whole.insert("type".into(), event_type.into());
            whole.insert("payload".into(), payload);
            NewEvent::Thread(
                serde_json::from_value::<DomainEvent>(Value::Object(whole)).map_err(|e| {
                    StoreError::Corrupt(format!("event {sequence} does not decode: {e}"))
                })?,
            )
        }
        Some(AggregateKind::Project) => {
            let body = match event_type.as_str() {
                "project.created" => ProjectEventBody::Created(serde_json::from_value(payload)?),
                "project.meta-updated" => {
                    ProjectEventBody::MetaUpdated(serde_json::from_value(payload)?)
                }
                "project.deleted" => ProjectEventBody::Deleted {
                    deleted_at: payload
                        .get("deletedAt")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                other => {
                    return Err(StoreError::Corrupt(format!(
                        "event {sequence}: unknown project event type {other}"
                    )));
                }
            };
            NewEvent::Project(ProjectEvent {
                id: event_id.into(),
                project_id: stream_id.into(),
                occurred_at: occurred_at
                    .parse()
                    .map_err(|e| StoreError::Corrupt(format!("event {sequence}: {e}")))?,
                body,
            })
        }
        None => {
            return Err(StoreError::Corrupt(format!(
                "event {sequence}: unknown aggregate kind {kind}"
            )));
        }
    };
    Ok(LoggedEvent {
        sequence: sequence as u64,
        command_id: command_id.map(CommandId::from),
        event,
    })
}

pub(crate) fn head(conn: &Connection) -> Result<u64> {
    let head: Option<i64> =
        conn.query_row("SELECT MAX(sequence) FROM orchestration_events", [], |r| {
            r.get(0)
        })?;
    // AUTOINCREMENT never reuses a sequence, even after pruning removed the newest rows.
    let ever: Option<i64> = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'orchestration_events'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(head.unwrap_or(0).max(ever.unwrap_or(0)) as u64)
}

pub(crate) fn events_for_command(
    conn: &Connection,
    command_id: &CommandId,
) -> Result<Vec<LoggedEvent>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM orchestration_events WHERE command_id = ?1 ORDER BY sequence"
    ))?;
    let mut rows = stmt.query(params![command_id.as_str()])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        events.push(decode(row)?);
    }
    Ok(events)
}

pub(crate) fn read_after(
    conn: &Connection,
    after: u64,
    through: Option<u64>,
    thread: Option<&ThreadId>,
    limit: Option<usize>,
) -> Result<Vec<LoggedEvent>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM orchestration_events
         WHERE sequence > ?1 AND sequence <= ?2 AND (?3 IS NULL OR (aggregate_kind = 'thread' AND stream_id = ?3))
         ORDER BY sequence LIMIT ?4"
    ))?;
    let mut rows = stmt.query(params![
        after as i64,
        through.map_or(i64::MAX, |t| t as i64),
        thread.map(ThreadId::as_str),
        limit.map_or(-1, |l| l as i64),
    ])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        events.push(decode(row)?);
    }
    Ok(events)
}

impl Store {
    /// The newest sequence ever assigned (0 for an empty log). Pruning never lowers it.
    pub fn head_sequence(&self) -> Result<u64> {
        self.read(|conn| head(conn))
    }

    /// Events after `after`, oldest first, optionally only one thread's, at most `limit`.
    pub fn read_events_after(
        &self,
        after: u64,
        thread: Option<&ThreadId>,
        limit: Option<usize>,
    ) -> Result<Vec<LoggedEvent>> {
        self.read(|conn| read_after(conn, after, None, thread, limit))
    }
}
