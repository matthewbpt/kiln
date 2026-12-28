//! Thread shells (the sidebar rows) and the shell snapshot.
//!
//! A [`ThreadShell`] is derived from the thread's own rows. We materialise it at commit time for
//! each thread the commit touched (one small set of indexed queries per touched thread), so
//! listing the sidebar is a plain scan of `shell_json`.
//!
//! Derivation rules follow `docs/reference/orchestration.md` §1.11: `status` is the latest run's
//! stored status (`idle` with no run); the active run is the newest one still preparing, starting,
//! running or waiting. Where upstream's SQL does something subtler (blocking-run selection,
//! secret/link request cards, fork-visible item counts) we use the plain reading and say so.

use kiln_protocol::orchestration::{
    AppThread, KnownTurnItem, LatestVisibleMessage, PendingRuntimeRequestSummary, Run, RunStatus,
    ShellSnapshot, ShellThreadStatus, ThreadRelationship, ThreadShell, TurnItem, TurnItemBody,
    TurnItemVisibility,
};
use kiln_protocol::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Store;
use crate::error::{Result, StoreError};
use crate::log;
use crate::projection;

/// `ORCHESTRATION_V2_PROJECTION_SCHEMA_VERSION` (`ProjectionStore.ts:949`).
pub const SHELL_SCHEMA_VERSION: u64 = 2;

fn is_active(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Preparing | RunStatus::Starting | RunStatus::Running | RunStatus::Waiting
    )
}

fn decode_all<T: serde::de::DeserializeOwned>(rows: Vec<String>) -> Result<Vec<T>> {
    rows.iter()
        .map(|json| serde_json::from_str(json).map_err(|e| StoreError::Corrupt(e.to_string())))
        .collect()
}

fn payloads(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(args, |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

fn parse_time(text: &str) -> Result<Timestamp> {
    text.parse()
        .map_err(|e| StoreError::Corrupt(format!("timestamp {text}: {e}")))
}

pub(crate) fn derive(conn: &Connection, thread: AppThread) -> Result<ThreadShell> {
    let id = thread.id.as_str();
    let runs: Vec<Run> = decode_all(payloads(
        conn,
        "SELECT payload_json FROM projection_runs WHERE thread_id = ?1 ORDER BY ord, rowid",
        params![id],
    )?)?;
    let latest = runs.last();
    let active = runs.iter().rev().find(|r| is_active(r.status));

    let status: ShellThreadStatus = match latest {
        None if kiln_domain::is_provider_native_subagent_thread(&thread)
            && thread.active_provider_thread_id.is_some() =>
        {
            kiln_domain::runless_shell_status(decode_all(payloads(
                conn,
                "SELECT payload_json FROM projection_nodes WHERE thread_id = ?1 AND kind = 'root_turn' ORDER BY rowid",
                params![id],
            )?)?)
        }
        None => ShellThreadStatus::Idle,
        Some(run) => serde_json::from_value(serde_json::to_value(run.status)?)?,
    };

    // The latest failed run's last error item gives the shell its error fields.
    let mut last_error = None;
    let mut last_error_class = None;
    let mut last_error_code = None;
    let mut usage_limit_reset_at = None;
    if let Some(run) = latest.filter(|r| r.status == RunStatus::Failed) {
        let items = payloads(
            conn,
            "SELECT payload_json FROM projection_turn_items
             WHERE thread_id = ?1 AND run_id = ?2 AND kind = 'error' ORDER BY ord DESC, rowid DESC LIMIT 1",
            params![id, run.id.as_str()],
        )?;
        if let Some(json) = items.first() {
            let item: TurnItem = serde_json::from_str(json)
                .map_err(|e| StoreError::Corrupt(format!("error item: {e}")))?;
            if let Some(KnownTurnItem {
                body: TurnItemBody::Error(error),
                ..
            }) = item.known()
            {
                let failure = &error.failure;
                last_error = Some(failure.message.clone());
                last_error_class = Some(failure.class);
                last_error_code = failure.code.clone();
                usage_limit_reset_at = failure.reset_at.clone().flatten();
            }
        }
    }

    let stop_requested: bool = match latest {
        Some(run) => conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM projection_turn_items WHERE thread_id = ?1 AND run_id = ?2 AND kind = 'run_interrupt_request')",
            params![id, run.id.as_str()],
            |row| row.get(0),
        )?,
        None => false,
    };

    let pending_request = payloads(
        conn,
        "SELECT payload_json FROM projection_runtime_requests
         WHERE thread_id = ?1 AND status = 'pending' ORDER BY at, rowid LIMIT 1",
        params![id],
    )?
    .first()
    .map(|json| serde_json::from_str::<kiln_protocol::orchestration::RuntimeRequest>(json))
    .transpose()?
    .map(|request| PendingRuntimeRequestSummary {
        id: request.id,
        kind: request.kind,
        created_at: request.created_at,
        blocking: None,
        user_only: None,
    });

    let latest_visible_message = payloads(
        conn,
        "SELECT payload_json FROM projection_messages
         WHERE thread_id = ?1 AND kind IN ('user', 'assistant') ORDER BY at DESC, rowid DESC LIMIT 1",
        params![id],
    )?
    .first()
    .map(|json| serde_json::from_str::<kiln_protocol::orchestration::ConversationMessage>(json))
    .transpose()?
    .map(|m| LatestVisibleMessage { id: m.id, role: m.role, text: m.text, updated_at: m.updated_at });

    let latest_user_message_at: Option<String> = conn.query_row(
        "SELECT MAX(at) FROM projection_messages WHERE thread_id = ?1 AND kind = 'user'",
        params![id],
        |row| row.get(0),
    )?;
    let latest_user_authored_message_at: Option<String> = conn.query_row(
        "SELECT MAX(at) FROM projection_messages
         WHERE thread_id = ?1 AND kind = 'user' AND json_extract(payload_json, '$.createdBy') = 'user'",
        params![id],
        |row| row.get(0),
    )?;

    let has_actionable_proposed_plan: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM projection_plans
         WHERE thread_id = ?1 AND kind = 'proposed_plan' AND status IN ('draft', 'active'))",
        params![id],
        |row| row.get(0),
    )?;

    let provider_background_tasks = decode_all::<Vec<_>>(payloads(
        conn,
        "SELECT json_extract(payload_json, '$.pendingBackgroundTasks') FROM projection_provider_threads
         WHERE thread_id = ?1 AND (?2 IS NULL OR id = ?2)
           AND json_type(payload_json, '$.pendingBackgroundTasks') = 'array'
         ORDER BY ord, rowid",
        params![id, thread.active_provider_thread_id.as_ref().map(|provider| provider.as_str())],
    )?)?;

    let subagent_items: Vec<TurnItem> = decode_all(payloads(
        conn,
        "SELECT payload_json FROM projection_turn_items
         WHERE thread_id = ?1 AND kind = 'subagent' AND status IN ('pending', 'running', 'waiting')",
        params![id],
    )?)?;
    let running_subagent_count = kiln_domain::running_subagent_count(
        &runs,
        provider_background_tasks.iter().flatten(),
        &subagent_items,
    );
    let pending_background_tasks = kiln_domain::pull_request_watch::with_watch_tasks(
        if thread.active_provider_thread_id.is_some() {
            provider_background_tasks.into_iter().flatten().collect()
        } else {
            Vec::new()
        },
        thread.pull_requests.as_deref().unwrap_or_default(),
        active.is_some(),
    );

    let item_count: u64 = conn.query_row(
        "SELECT COUNT(*) FROM projection_turn_items WHERE thread_id = ?1",
        params![id],
        |row| row.get::<_, i64>(0),
    )? as u64;

    let t = thread;
    Ok(ThreadShell {
        created_by: t.created_by,
        creation_source: t.creation_source,
        id: t.id,
        project_id: t.project_id,
        title: t.title,
        provider_instance_id: t.provider_instance_id,
        model_selection: t.model_selection,
        runtime_mode: t.runtime_mode,
        interaction_mode: t.interaction_mode,
        branch: t.branch,
        worktree_path: t.worktree_path,
        linked_pull_request: t.linked_pull_request,
        pull_requests: t.pull_requests,
        branch_pull_request: t.branch_pull_request,
        issues: t.issues,
        lineage: t.lineage,
        forked_from: t.forked_from,
        active_provider_thread_id: t.active_provider_thread_id,
        history_origin: t.history_origin,
        link_origin: t.link_origin,
        delegated_from: t.delegated_from,
        workflow_run: t.workflow_run,
        latest_run_id: latest.map(|r| r.id.clone()),
        latest_run_requested_at: latest.map(|r| Some(r.requested_at)),
        latest_run_started_at: latest.map(|r| r.started_at),
        latest_run_completed_at: latest.map(|r| r.completed_at),
        latest_run_stop_requested: Some(stop_requested),
        latest_run_background_wake: None,
        active_run_id: active.map(|r| r.id.clone()),
        activity_run_started_at: Some(active.and_then(|r| r.started_at)),
        activity_run_status: Some(active.map(|r| r.status)),
        blocked_on_thread_wait: None,
        status,
        last_error: Some(last_error),
        last_error_class: Some(last_error_class),
        last_error_code: Some(last_error_code),
        usage_limit_reset_at: Some(usage_limit_reset_at),
        pending_runtime_request: pending_request,
        pending_guest_message_count: None,
        latest_visible_message,
        latest_user_message_at: latest_user_message_at
            .as_deref()
            .map(parse_time)
            .transpose()?,
        latest_user_authored_message_at: Some(
            latest_user_authored_message_at
                .as_deref()
                .map(parse_time)
                .transpose()?,
        ),
        has_actionable_proposed_plan,
        pending_background_tasks: Some(pending_background_tasks),
        running_subagent_count,
        provider_instance_history: None,
        goal: None,
        item_count,
        visible_item_count: item_count,
        created_at: t.created_at,
        updated_at: t.updated_at,
        archived_at: t.archived_at,
        settled_override: t.settled_override.flatten(),
        settled_at: t.settled_at.flatten(),
        unsettled_at: t.unsettled_at,
        snoozed_until: t.snoozed_until,
        snoozed_at: t.snoozed_at,
        limit_recovery: t.limit_recovery,
        pinned_at: t.pinned_at,
        auto_settle_disabled_at: t.auto_settle_disabled_at,
        pin_order_key: t.pin_order_key,
        active_order_key: t.active_order_key,
        tags: t.tags,
        last_visited_at: t.last_visited_at,
        opens: t.opens,
        title_regeneration: t.title_regeneration,
        last_title_regeneration: t.last_title_regeneration,
        deleted_at: t.deleted_at,
    })
}

/// Backfills shells for work already in flight when the tally was added.
pub(crate) fn backfill_running_subagents(conn: &Connection) -> Result<()> {
    let thread_ids = payloads(
        conn,
        "SELECT thread_id FROM projection_turn_items
         WHERE kind = 'subagent' AND status IN ('pending', 'running', 'waiting')
         UNION
         SELECT provider.thread_id FROM projection_provider_threads provider
         JOIN json_each(provider.payload_json, '$.pendingBackgroundTasks') task
         WHERE json_extract(task.value, '$.kind') = 'subagent'",
        [],
    )?;
    refresh(conn, &thread_ids.into_iter().collect())
}

/// Rebuilds the stored shell of each touched thread (those that exist).
pub(crate) fn refresh(
    conn: &Connection,
    thread_ids: &std::collections::BTreeSet<String>,
) -> Result<()> {
    for thread_id in thread_ids {
        let json: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(json) = json else { continue };
        let thread: AppThread = serde_json::from_str(&json)
            .map_err(|e| StoreError::Corrupt(format!("thread {thread_id}: {e}")))?;
        let mut shell = derive(conn, thread)?;
        shell.visible_item_count = shell.item_count + inherited_count(conn, &shell)?;
        conn.execute(
            "UPDATE projection_threads SET shell_json = ?1 WHERE thread_id = ?2",
            params![serde_json::to_string(&shell)?, thread_id],
        )?;
    }
    Ok(())
}

/// How many rows a fork shows ahead of its own. It is settled when the fork is made, so it is
/// read from the source once and carried from the stored shell after that.
fn inherited_count(conn: &Connection, shell: &ThreadShell) -> Result<u64> {
    if shell.lineage.relationship_to_parent != Some(ThreadRelationship::Fork) {
        return Ok(0);
    }
    let previous: Option<Option<String>> = conn
        .query_row(
            "SELECT shell_json FROM projection_threads WHERE thread_id = ?1",
            params![shell.id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(json) = previous.flatten() {
        let previous: ThreadShell = serde_json::from_str(&json)?;
        return Ok(previous
            .visible_item_count
            .saturating_sub(previous.item_count));
    }
    let projection = projection::load_projection(conn, shell.id.as_str())?;
    Ok(projection.map_or(0, |projection| {
        projection
            .visible_turn_items
            .iter()
            .filter(|row| row.visibility != TurnItemVisibility::Local)
            .count() as u64
    }))
}

fn thread_shells(conn: &Connection, archived: bool) -> Result<Vec<ThreadShell>> {
    let sql = format!(
        "SELECT shell_json FROM projection_threads
         WHERE deleted_at IS NULL AND archived_at IS {} NULL AND shell_json IS NOT NULL
         ORDER BY created_at, thread_id",
        if archived { "NOT" } else { "" }
    );
    decode_all(payloads(conn, &sql, [])?)
}

impl Store {
    /// The sidebar snapshot: live threads, archived threads, projects, and the sequence it is
    /// consistent with. Soft-deleted threads and projects are left out.
    pub fn shell_snapshot(&self) -> Result<ShellSnapshot> {
        self.read(|conn| {
            let tx = conn.transaction()?;
            Ok(ShellSnapshot {
                schema_version: SHELL_SCHEMA_VERSION,
                snapshot_sequence: log::head(&tx)?,
                threads: thread_shells(&tx, false)?,
                archived_threads: thread_shells(&tx, true)?,
                projects: projection::project_shells(&tx)?,
                older_settled: None,
            })
        })
    }

    /// One thread's shell, as the shell stream would send it (`None` if unknown or deleted).
    pub fn thread_shell(
        &self,
        thread_id: &kiln_protocol::ids::ThreadId,
    ) -> Result<Option<ThreadShell>> {
        self.read(|conn| {
            let json: Option<Option<String>> = conn
                .query_row(
                    "SELECT shell_json FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
                    params![thread_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            json.flatten()
                .map(|j| serde_json::from_str(&j).map_err(Into::into))
                .transpose()
        })
    }
}
