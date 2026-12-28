//! Projection writes and the thread snapshot read.
//!
//! Every event carries the whole entity it changed, so applying one is an upsert by id. The few
//! exceptions mirror upstream's `applyToProjection` (`ProjectionStore.ts:1052`): visits and run
//! background-work/output events patch fields, `provider-session.detached` removes a row, and
//! some run fields survive a later write that omits them.
//!
//! Deliberately not mirrored yet (the pure reducer in `kiln-domain` owns full parity): subagent
//! completion-delivery preservation, provider-thread background-task attribution and the
//! `activeProviderThreadId` side effect of `provider-thread.updated`, and
//! `thread.pull-request-link-updated`.

use std::collections::BTreeSet;
use std::sync::Arc;

use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::orchestration::{
    AppThread, DomainEvent, EventBody, ProjectShell, ThreadChange, ThreadProjection,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::db::Store;
use crate::error::{Result, StoreError};
use crate::event::{NewEvent, ProjectEvent, ProjectEventBody};

/// How one entity kind maps onto the shared table shape.
struct Kind {
    table: &'static str,
    /// Payload key holding the run id (`None`: no run column).
    run_key: Option<&'static str>,
    ord_key: Option<&'static str>,
    kind_key: Option<&'static str>,
    status_key: Option<&'static str>,
    at_key: Option<&'static str>,
}

const fn kind(
    table: &'static str,
    run_key: Option<&'static str>,
    ord_key: Option<&'static str>,
    kind_key: Option<&'static str>,
    status_key: Option<&'static str>,
    at_key: Option<&'static str>,
) -> Kind {
    Kind {
        table,
        run_key,
        ord_key,
        kind_key,
        status_key,
        at_key,
    }
}

const RUNS: Kind = kind(
    "projection_runs",
    Some("id"),
    Some("ordinal"),
    None,
    Some("status"),
    Some("requestedAt"),
);
const ATTEMPTS: Kind = kind(
    "projection_run_attempts",
    Some("runId"),
    Some("attemptOrdinal"),
    None,
    Some("status"),
    None,
);
const NODES: Kind = kind(
    "projection_nodes",
    Some("runId"),
    None,
    Some("kind"),
    Some("status"),
    None,
);
const SUBAGENTS: Kind = kind(
    "projection_subagents",
    Some("runId"),
    None,
    None,
    Some("status"),
    None,
);
const SESSIONS: Kind = kind(
    "projection_provider_sessions",
    None,
    None,
    None,
    Some("status"),
    None,
);
const PROVIDER_THREADS: Kind = kind(
    "projection_provider_threads",
    None,
    None,
    None,
    Some("status"),
    None,
);
const TURNS: Kind = kind(
    "projection_provider_turns",
    None,
    Some("ordinal"),
    None,
    Some("status"),
    None,
);
const REQUESTS: Kind = kind(
    "projection_runtime_requests",
    None,
    None,
    None,
    Some("status"),
    Some("createdAt"),
);
const MESSAGES: Kind = kind(
    "projection_messages",
    Some("runId"),
    None,
    Some("role"),
    None,
    Some("createdAt"),
);
const PLANS: Kind = kind(
    "projection_plans",
    Some("runId"),
    None,
    Some("kind"),
    Some("status"),
    None,
);
const ITEMS: Kind = kind(
    "projection_turn_items",
    Some("runId"),
    Some("ordinal"),
    Some("type"),
    Some("status"),
    None,
);
const SCOPES: Kind = kind(
    "projection_checkpoint_scopes",
    Some("runId"),
    Some("ordinalWithinParent"),
    Some("kind"),
    None,
    None,
);
const CHECKPOINTS: Kind = kind(
    "projection_checkpoints",
    Some("runId"),
    Some("ordinalWithinScope"),
    None,
    Some("status"),
    None,
);
const HANDOFFS: Kind = kind(
    "projection_context_handoffs",
    None,
    None,
    None,
    Some("status"),
    None,
);
const TRANSFERS: Kind = kind(
    "projection_context_transfers",
    None,
    None,
    Some("type"),
    Some("status"),
    None,
);

fn text(value: &Value, key: Option<&str>) -> Option<String> {
    value.get(key?)?.as_str().map(str::to_owned)
}

fn upsert_value(conn: &Connection, kind: &Kind, thread_id: &str, value: &Value) -> Result<()> {
    let Some(id) = text(value, Some("id")) else {
        // An item type this build does not know and that has no id cannot be keyed; the log
        // still has it.
        return Ok(());
    };
    let ord = kind
        .ord_key
        .and_then(|k| value.get(k))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    conn.execute(
        &format!(
            "INSERT INTO {} (thread_id, id, run_id, ord, kind, status, at, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(thread_id, id) DO UPDATE SET
               run_id = excluded.run_id, ord = excluded.ord, kind = excluded.kind,
               status = excluded.status, at = excluded.at, payload_json = excluded.payload_json",
            kind.table
        ),
        params![
            thread_id,
            id,
            text(value, kind.run_key),
            ord,
            text(value, kind.kind_key),
            text(value, kind.status_key),
            text(value, kind.at_key),
            serde_json::to_string(value)?,
        ],
    )?;
    Ok(())
}

fn upsert<T: serde::Serialize>(
    conn: &Connection,
    kind: &Kind,
    thread_id: &str,
    entity: &T,
) -> Result<()> {
    upsert_value(conn, kind, thread_id, &serde_json::to_value(entity)?)
}

fn load_value(conn: &Connection, kind: &Kind, thread_id: &str, id: &str) -> Result<Option<Value>> {
    let json: Option<String> = conn
        .query_row(
            &format!(
                "SELECT payload_json FROM {} WHERE thread_id = ?1 AND id = ?2",
                kind.table
            ),
            params![thread_id, id],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|j| serde_json::from_str(&j).map_err(Into::into))
        .transpose()
}

/// Copies fields a later run write may omit from the stored run (`preserveRunRecordedFields`).
fn preserve_run_fields(current: Option<Value>, next: &mut Value) {
    let (Some(Value::Object(current)), Value::Object(next)) = (current, next) else {
        return;
    };
    for key in [
        "delegatedCompletion",
        "restartCancelledBackgroundWork",
        "explicitQueue",
    ] {
        if !next.contains_key(key)
            && let Some(value) = current.get(key)
        {
            next.insert(key.to_owned(), value.clone());
        }
    }
    // Only a submission sets the output; a lifecycle write carries it as it was when read.
    if let Some(output) = current.get("output") {
        next.insert("output".to_owned(), output.clone());
    }
}

fn patch_run(
    conn: &Connection,
    thread_id: &str,
    run_id: &str,
    key: &str,
    value: Value,
) -> Result<()> {
    if let Some(Value::Object(mut run)) = load_value(conn, &RUNS, thread_id, run_id)? {
        run.insert(key.to_owned(), value);
        upsert_value(conn, &RUNS, thread_id, &Value::Object(run))?;
    }
    Ok(())
}

/// `projection_updated_at`: `Some` sets it, `None` leaves it as it was (a new row starts at the
/// thread's own `updatedAt`).
fn put_thread(
    conn: &Connection,
    thread: &AppThread,
    projection_updated_at: Option<&str>,
) -> Result<()> {
    let created_at = thread.created_at.to_string();
    conn.execute(
        "INSERT INTO projection_threads (thread_id, project_id, title, created_at, archived_at, deleted_at, projection_updated_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, COALESCE(?7, ?8), ?9)
         ON CONFLICT(thread_id) DO UPDATE SET
           project_id = excluded.project_id, title = excluded.title, archived_at = excluded.archived_at,
           deleted_at = excluded.deleted_at, payload_json = excluded.payload_json,
           projection_updated_at = COALESCE(?7, projection_threads.projection_updated_at)",
        params![
            thread.id.as_str(),
            thread.project_id.as_str(),
            thread.title,
            created_at,
            thread.archived_at.map(|t| t.to_string()),
            thread.deleted_at.map(|t| t.to_string()),
            projection_updated_at,
            thread.updated_at.to_string(),
            serde_json::to_string(thread)?,
        ],
    )?;
    Ok(())
}

/// Base rule for every entity event: the thread was active at `occurred_at`.
fn bump(conn: &Connection, thread_id: &str, occurred_at: &str) -> Result<()> {
    conn.execute(
        "UPDATE projection_threads
         SET payload_json = json_set(payload_json, '$.updatedAt', ?1), projection_updated_at = ?1
         WHERE thread_id = ?2",
        params![occurred_at, thread_id],
    )?;
    Ok(())
}

fn apply_thread_event(
    conn: &Connection,
    event: &DomainEvent,
    touched: &mut BTreeSet<String>,
) -> Result<()> {
    let thread_id = event.thread_id.as_str();
    let at = event.occurred_at.to_string();
    touched.insert(thread_id.to_owned());
    match &event.body {
        EventBody::ThreadCreated(thread) => put_thread(conn, thread, Some(&at))?,
        EventBody::ThreadChanged(change, thread) => match change {
            ThreadChange::ActiveReordered
            | ThreadChange::TagsUpdated
            | ThreadChange::PullRequestSynced
            | ThreadChange::IssueSynced => {
                put_thread(conn, thread, Some(&thread.updated_at.to_string()))?
            }
            ThreadChange::Visited | ThreadChange::MarkedUnread => put_thread(conn, thread, None)?,
            _ => put_thread(conn, thread, Some(&at))?,
        },
        EventBody::ThreadVisitRecorded(visit) => {
            if let Value::Object(patch) = serde_json::to_value(visit)? {
                let stored: Option<String> = conn
                    .query_row(
                        "SELECT payload_json FROM projection_threads WHERE thread_id = ?1",
                        params![thread_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(json) = stored {
                    let mut thread: Map<String, Value> = serde_json::from_str(&json)?;
                    thread.extend(patch);
                    conn.execute(
                        "UPDATE projection_threads SET payload_json = ?1 WHERE thread_id = ?2",
                        params![serde_json::to_string(&thread)?, thread_id],
                    )?;
                }
            }
        }
        // A poll's new snapshot for one link: the stored thread changes, its activity time does not.
        EventBody::ThreadPullRequestLinkUpdated(link) => {
            let stored: Option<String> = conn
                .query_row(
                    "SELECT payload_json FROM projection_threads WHERE thread_id = ?1",
                    params![thread_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(json) = stored {
                let mut thread: AppThread = serde_json::from_str(&json)?;
                thread.apply_pull_request_link_update(link);
                conn.execute(
                    "UPDATE projection_threads SET payload_json = ?1 WHERE thread_id = ?2",
                    params![serde_json::to_string(&thread)?, thread_id],
                )?;
            }
        }
        EventBody::Unknown { .. } => {}
        body => {
            apply_entity(conn, thread_id, body)?;
            bump(conn, thread_id, &at)?;
        }
    }
    Ok(())
}

fn apply_entity(conn: &Connection, thread_id: &str, body: &EventBody) -> Result<()> {
    match body {
        EventBody::RunCreated(run) | EventBody::RunUpdated(run) => {
            let mut next = serde_json::to_value(run)?;
            preserve_run_fields(
                load_value(conn, &RUNS, thread_id, run.id.as_str())?,
                &mut next,
            );
            upsert_value(conn, &RUNS, thread_id, &next)?;
        }
        EventBody::RunBackgroundWorkCancelled(e) => patch_run(
            conn,
            thread_id,
            e.run_id.as_str(),
            "restartCancelledBackgroundWork",
            serde_json::to_value(&e.restart_cancelled_background_work)?,
        )?,
        EventBody::RunOutputSubmitted(e) => patch_run(
            conn,
            thread_id,
            e.run_id.as_str(),
            "output",
            serde_json::to_value(&e.output)?,
        )?,
        EventBody::RunAttemptCreated(a) | EventBody::RunAttemptUpdated(a) => {
            upsert(conn, &ATTEMPTS, thread_id, a)?
        }
        EventBody::NodeUpdated(n) => upsert(conn, &NODES, thread_id, n)?,
        EventBody::SubagentUpdated(s) => upsert(conn, &SUBAGENTS, thread_id, s)?,
        EventBody::ProviderSessionAttached(s) | EventBody::ProviderSessionUpdated(s) => {
            upsert(conn, &SESSIONS, thread_id, s)?
        }
        EventBody::ProviderSessionDetached(d) => {
            conn.execute(
                "DELETE FROM projection_provider_sessions WHERE thread_id = ?1 AND id = ?2",
                params![thread_id, d.provider_session_id.as_str()],
            )?;
        }
        EventBody::ProviderThreadUpdated(t) => {
            upsert(conn, &PROVIDER_THREADS, thread_id, t)?;
            // The thread's own native conversation becomes its active one (a queued placeholder
            // only reserves a seat), as the domain reducer does.
            let placeholder = t.status
                == kiln_protocol::orchestration::ProviderThreadStatus::NotLoaded
                && t.first_run_ordinal.is_none()
                && t.native_thread_ref.is_none()
                && t.provider_session_id.is_none();
            if t.app_thread_id.as_ref().map(|id| id.as_str()) == Some(thread_id) && !placeholder {
                conn.execute(
                    "UPDATE projection_threads
                     SET payload_json = json_set(payload_json, '$.activeProviderThreadId', ?1)
                     WHERE thread_id = ?2",
                    params![t.id.as_str(), thread_id],
                )?;
            }
        }
        EventBody::ProviderTurnUpdated(t) => upsert(conn, &TURNS, thread_id, t)?,
        EventBody::RuntimeRequestUpdated(r) => upsert(conn, &REQUESTS, thread_id, r)?,
        EventBody::MessageUpdated(m) => upsert(conn, &MESSAGES, thread_id, m)?,
        EventBody::TurnItemUpdated(i) => upsert(conn, &ITEMS, thread_id, i)?,
        EventBody::PlanUpdated(p) => upsert(conn, &PLANS, thread_id, p)?,
        EventBody::CheckpointScopeCreated(s) => upsert(conn, &SCOPES, thread_id, s)?,
        EventBody::CheckpointCaptured(c) => upsert(conn, &CHECKPOINTS, thread_id, c)?,
        EventBody::ContextHandoffUpdated(h) => upsert(conn, &HANDOFFS, thread_id, h)?,
        // A transfer belongs to both its threads.
        EventBody::ContextTransferCreated(t) | EventBody::ContextTransferUpdated(t) => {
            upsert(conn, &TRANSFERS, thread_id, t)?;
            for other in [&t.source_thread_id, &t.target_thread_id] {
                if other.as_str() != thread_id {
                    upsert(conn, &TRANSFERS, other.as_str(), t)?;
                }
            }
        }
        // Bookkeeping only; the bump is the whole effect.
        EventBody::CheckpointRollbackRequested(_) => {}
        EventBody::ThreadCreated(_)
        | EventBody::ThreadChanged(..)
        | EventBody::ThreadVisitRecorded(_)
        | EventBody::ThreadPullRequestLinkUpdated(_)
        | EventBody::Unknown { .. } => unreachable!("handled by the caller"),
    }
    Ok(())
}

fn apply_project_event(conn: &Connection, event: &ProjectEvent) -> Result<()> {
    match &event.body {
        ProjectEventBody::Created(project) | ProjectEventBody::MetaUpdated(project) => {
            // Only `project.created` brings a deleted project back; an update to a deleted one
            // changes its stored shell and nothing else.
            let revive = matches!(event.body, ProjectEventBody::Created(_));
            conn.execute(
                "INSERT INTO projection_projects (project_id, created_at, deleted_at, payload_json)
                 VALUES (?1, ?2, NULL, ?3)
                 ON CONFLICT(project_id) DO UPDATE SET payload_json = excluded.payload_json,
                   deleted_at = CASE WHEN ?4 THEN NULL ELSE projection_projects.deleted_at END",
                params![
                    project.id.as_str(),
                    project.created_at,
                    serde_json::to_string(project)?,
                    revive
                ],
            )?;
        }
        ProjectEventBody::Deleted { deleted_at } => {
            conn.execute(
                "UPDATE projection_projects SET deleted_at = ?1 WHERE project_id = ?2",
                params![deleted_at, event.project_id.as_str()],
            )?;
        }
    }
    Ok(())
}

/// Applies one event to the projections; thread ids it touched collect in `touched`.
pub(crate) fn apply(
    conn: &Connection,
    event: &NewEvent,
    touched: &mut BTreeSet<String>,
) -> Result<()> {
    match event {
        NewEvent::Thread(e) => apply_thread_event(conn, e, touched),
        NewEvent::Project(e) => apply_project_event(conn, e),
    }
}

fn load_all<T: DeserializeOwned>(
    conn: &Connection,
    kind: &Kind,
    thread_id: &str,
) -> Result<Vec<T>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT payload_json FROM {} WHERE thread_id = ?1 ORDER BY ord, rowid",
        kind.table
    ))?;
    let mut rows = stmt.query(params![thread_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let json: String = row.get(0)?;
        out.push(serde_json::from_str(&json).map_err(|e| {
            StoreError::Corrupt(format!("{} row does not decode: {e}", kind.table))
        })?);
    }
    Ok(out)
}

/// A thread's snapshot, with the rows a fork inherits ahead of its own.
pub(crate) fn load_projection(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<ThreadProjection>> {
    load_lineage(conn, thread_id, &mut BTreeSet::new())
}

/// `seen` holds the forks above this thread, so a loop in stored lineage ends.
fn load_lineage(
    conn: &Connection,
    thread_id: &str,
    seen: &mut BTreeSet<String>,
) -> Result<Option<ThreadProjection>> {
    let Some(mut projection) = load_own(conn, thread_id)? else {
        return Ok(None);
    };
    if let Some((source, _)) = kiln_domain::forked_run(&projection.thread)
        && seen.insert(thread_id.to_owned())
    {
        let source = source.as_str().to_owned();
        let rows = match load_lineage(conn, &source, seen)? {
            Some(source) => kiln_domain::fork_timeline(&projection, &source),
            // With its source gone a fork keeps the marker.
            None => kiln_domain::fork_timeline(
                &projection,
                &kiln_domain::empty_projection(projection.thread.clone(), projection.updated_at),
            ),
        };
        projection.visible_turn_items = Arc::new(rows);
    }
    // Same rule as the live reducer, so a rewound thread reads back as it was published.
    kiln_domain::refresh_visible_turn_items(&mut projection);
    Ok(Some(projection))
}

fn load_own(conn: &Connection, thread_id: &str) -> Result<Option<ThreadProjection>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT payload_json, projection_updated_at FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((thread_json, updated_at)) = row else {
        return Ok(None);
    };
    let turn_items: Vec<kiln_protocol::orchestration::TurnItem> =
        load_all(conn, &ITEMS, thread_id)?;
    let projection = ThreadProjection {
        thread: serde_json::from_str(&thread_json)
            .map_err(|e| StoreError::Corrupt(format!("thread {thread_id} does not decode: {e}")))?,
        runs: load_all(conn, &RUNS, thread_id)?,
        attempts: load_all(conn, &ATTEMPTS, thread_id)?,
        nodes: load_all(conn, &NODES, thread_id)?,
        subagents: load_all(conn, &SUBAGENTS, thread_id)?,
        provider_sessions: load_all(conn, &SESSIONS, thread_id)?,
        provider_threads: load_all(conn, &PROVIDER_THREADS, thread_id)?,
        provider_turns: load_all(conn, &TURNS, thread_id)?,
        runtime_requests: load_all(conn, &REQUESTS, thread_id)?,
        messages: Arc::new(load_all(conn, &MESSAGES, thread_id)?),
        plans: load_all(conn, &PLANS, thread_id)?,
        turn_items: turn_items.into(),
        checkpoint_scopes: load_all(conn, &SCOPES, thread_id)?,
        checkpoints: load_all(conn, &CHECKPOINTS, thread_id)?,
        context_handoffs: load_all(conn, &HANDOFFS, thread_id)?,
        context_transfers: load_all(conn, &TRANSFERS, thread_id)?,
        visible_turn_items: Default::default(),
        updated_at: updated_at
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("thread {thread_id} updatedAt: {e}")))?,
    };
    Ok(Some(projection))
}

pub(crate) fn project_shells(conn: &Connection) -> Result<Vec<ProjectShell>> {
    let mut stmt = conn.prepare(
        "SELECT payload_json FROM projection_projects WHERE deleted_at IS NULL ORDER BY created_at, project_id",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let json: String = row.get(0)?;
        out.push(serde_json::from_str(&json)?);
    }
    Ok(out)
}

impl Store {
    /// The full snapshot of one thread (`None` if it was never created). A soft-deleted thread
    /// still has one; its `deletedAt` is set.
    pub fn thread_projection(&self, thread_id: &ThreadId) -> Result<Option<ThreadProjection>> {
        self.count_projection_load();
        self.read(|conn| {
            let tx = conn.transaction()?;
            load_projection(&tx, thread_id.as_str())
        })
    }

    /// A thread's projection and the log sequence it is consistent with, read in one
    /// transaction (the `snapshotSequence` of a thread stream's snapshot).
    pub fn thread_snapshot(&self, thread_id: &ThreadId) -> Result<(u64, Option<ThreadProjection>)> {
        self.count_projection_load();
        self.read(|conn| {
            let tx = conn.transaction()?;
            let head = crate::log::head(&tx)?;
            Ok((head, load_projection(&tx, thread_id.as_str())?))
        })
    }

    /// Delegated tasks that run in a linked environment and have no result yet, with the thread
    /// they belong to: what a restarted server must follow again.
    pub fn open_remote_tasks(
        &self,
    ) -> Result<Vec<(ThreadId, kiln_protocol::orchestration::Subagent)>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT thread_id, payload_json FROM projection_subagents
                 WHERE json_extract(payload_json, '$.remoteChild') IS NOT NULL
                   AND json_extract(payload_json, '$.result') IS NULL
                 ORDER BY thread_id, id",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let thread: String = row.get(0)?;
                let json: String = row.get(1)?;
                out.push((ThreadId::new(thread), serde_json::from_str(&json)?));
            }
            Ok(out)
        })
    }

    /// The threads that hold a task delegated to a linked environment with a result, whose
    /// result may not have been delivered yet: what a restarted server must settle again.
    pub fn threads_with_finished_remote_tasks(&self) -> Result<Vec<ThreadId>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT thread_id FROM projection_subagents
                 WHERE json_extract(payload_json, '$.remoteChild') IS NOT NULL
                   AND json_extract(payload_json, '$.result') IS NOT NULL
                   AND COALESCE(json_extract(payload_json, '$.completionDelivery.state'), '')
                       NOT IN ('delivered', 'disposed')
                 ORDER BY thread_id",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(ThreadId::new(row.get::<_, String>(0)?));
            }
            Ok(out)
        })
    }

    /// The thread `thread_id` was delegated from, deleted or not, without reading it in full.
    /// Lineage never changes once a thread exists.
    pub fn parent_thread(&self, thread_id: &ThreadId) -> Result<Option<ThreadId>> {
        self.read(|conn| {
            let parent: Option<Option<String>> = conn
                .query_row(
                    "SELECT json_extract(payload_json, '$.lineage.parentThreadId')
                     FROM projection_threads WHERE thread_id = ?1",
                    params![thread_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(parent.flatten().map(ThreadId::new))
        })
    }

    /// The threads delegation settlement may still have work on, without reading any thread in
    /// full: children of a local delegated task that has no result recorded yet (or is not
    /// terminal), and threads with a delegated-completion wake still claimed by a cohort run;
    /// deleted threads left out. Every other thread's settlement is a no-op, so a restart need
    /// offer only these.
    pub fn threads_awaiting_settlement(&self) -> Result<Vec<ThreadId>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT candidate FROM (
                   SELECT json_extract(payload_json, '$.childThreadId') AS candidate
                   FROM projection_subagents
                   WHERE json_extract(payload_json, '$.origin') = 'app_owned'
                     AND json_extract(payload_json, '$.childThreadId') IS NOT NULL
                     AND (json_extract(payload_json, '$.result') IS NULL
                          OR json_extract(payload_json, '$.status')
                             NOT IN ('completed', 'failed', 'cancelled', 'interrupted'))
                   UNION
                   SELECT thread_id FROM projection_runs
                   WHERE json_extract(payload_json, '$.delegatedCompletion.delivery') IS NOT NULL
                 )
                 JOIN projection_threads ON thread_id = candidate AND deleted_at IS NULL
                 ORDER BY 1",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(ThreadId::new(row.get::<_, String>(0)?));
            }
            Ok(out)
        })
    }

    /// A live (not deleted) project.
    pub fn project(&self, project_id: &ProjectId) -> Result<Option<ProjectShell>> {
        self.read(|conn| {
            let json: Option<String> = conn
                .query_row(
                    "SELECT payload_json FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
                    params![project_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            json.map(|json| serde_json::from_str(&json).map_err(Into::into))
                .transpose()
        })
    }

    /// A project whether or not it was deleted, with its deletion time.
    pub fn project_including_deleted(
        &self,
        project_id: &ProjectId,
    ) -> Result<Option<(ProjectShell, Option<String>)>> {
        self.read(|conn| {
            let row: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT payload_json, deleted_at FROM projection_projects WHERE project_id = ?1",
                    params![project_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            row.map(|(json, deleted_at)| {
                serde_json::from_str(&json)
                    .map(|shell| (shell, deleted_at))
                    .map_err(Into::into)
            })
            .transpose()
        })
    }

    /// Every live project, oldest first.
    pub fn projects(&self) -> Result<Vec<ProjectShell>> {
        self.read(|conn| project_shells(conn))
    }

    /// The native session id of every provider thread of a live thread, and of its CLI if it is a
    /// Terminal thread, with the thread, its last update and how many runs it has had (spec IMP2:
    /// which CLI sessions a thread owns).
    pub fn native_session_owners(&self) -> Result<Vec<NativeSessionOwner>> {
        self.read(|conn| {
            let mut statement = conn.prepare(
                "SELECT owned.native_id,
                        t.thread_id,
                        json_extract(t.payload_json, '$.updatedAt'),
                        (SELECT COUNT(*) FROM projection_runs r WHERE r.thread_id = t.thread_id)
                   FROM (SELECT thread_id,
                                json_extract(payload_json, '$.nativeThreadRef.nativeId') AS native_id
                           FROM projection_provider_threads
                         UNION
                         SELECT thread_id, NULLIF(native_session_id, '') FROM terminal_threads
                        ) AS owned
                   JOIN projection_threads AS t ON t.thread_id = owned.thread_id
                  WHERE t.deleted_at IS NULL AND owned.native_id IS NOT NULL",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(NativeSessionOwner {
                    native_id: row.get(0)?,
                    thread_id: row.get(1)?,
                    updated_at: row.get(2)?,
                    runs: row.get::<_, i64>(3)? as u64,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

/// A provider thread's native session, and the thread that holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSessionOwner {
    pub native_id: String,
    pub thread_id: String,
    pub updated_at: Option<String>,
    pub runs: u64,
}
