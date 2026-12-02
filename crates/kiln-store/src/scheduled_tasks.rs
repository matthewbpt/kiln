//! Scheduled tasks: the `scheduled_tasks` table (`ScheduledTaskService.ts`'s SQL).
//!
//! The service decides; this only stores. Writes that race a run keep T3's guards in SQL (a
//! settings save must not undo a run's state, a completion must not stamp a recreated task), so
//! the conditions live beside the statements they protect.

use kiln_protocol::ids::{ProjectId, ScheduledTaskId, ThreadId};
use kiln_protocol::scheduled_task::{RunStatus, Schedule, ScheduledTask, ThreadMode};
use kiln_protocol::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use crate::db::Store;
use crate::error::{Result, StoreError};

/// A task as stored: the wire task (without its webhook endpoint, which needs the server's
/// origin) and the webhook credentials only the server sees.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredScheduledTask {
    pub task: ScheduledTask,
    pub webhook_token: Option<String>,
    pub webhook_secret: Option<String>,
}

/// What a save does to the webhook columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebhookWrite {
    pub token: Option<String>,
    pub secret: Option<String>,
    pub secret_changed: bool,
}

impl WebhookWrite {
    pub fn none() -> Self {
        WebhookWrite {
            token: None,
            secret: None,
            secret_changed: true,
        }
    }
}

/// One settings save (`saveTask`).
#[derive(Clone, Debug)]
pub struct SaveScheduledTask {
    pub task: ScheduledTask,
    pub require_existing: bool,
    /// The schedule this save read, when it left the schedule unchanged.
    pub kept_schedule: Option<Schedule>,
    /// The thread this save unbinds; any other stored thread is kept.
    pub unbound_thread: Option<ThreadId>,
    pub webhook: WebhookWrite,
}

/// How a finished run is recorded (`markCompleted`).
#[derive(Clone, Debug)]
pub struct RunCompletion {
    pub id: ScheduledTaskId,
    pub started_at: Timestamp,
    pub completed_at: Timestamp,
    pub next_run_at: Option<Timestamp>,
    pub status: RunStatus,
    pub error: Option<String>,
}

const COLUMNS: &str = "task_id, title, prompt, enabled, schedule_json, project_id, thread_id, \
    thread_mode, workspace_strategy_json, model_selection_json, runtime_mode, interaction_mode, \
    created_by, creation_source, created_at, updated_at, next_run_at, last_run_at, \
    last_run_status, last_run_error, run_count, webhook_token, webhook_secret";

fn iso(at: Timestamp) -> String {
    at.to_string()
}

fn corrupt(what: &str, error: impl std::fmt::Display) -> StoreError {
    StoreError::Corrupt(format!("scheduled task {what}: {error}"))
}

fn json_col<T: serde::de::DeserializeOwned>(row: &Row<'_>, index: usize, what: &str) -> Result<T> {
    let text: String = row.get(index)?;
    serde_json::from_str(&text).map_err(|e| corrupt(what, e))
}

fn quoted_col<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    index: usize,
    what: &str,
) -> Result<T> {
    let text: String = row.get(index)?;
    serde_json::from_value(serde_json::Value::String(text)).map_err(|e| corrupt(what, e))
}

fn time_col(row: &Row<'_>, index: usize, what: &str) -> Result<Option<Timestamp>> {
    let text: Option<String> = row.get(index)?;
    text.map(|text| {
        serde_json::from_value(serde_json::Value::String(text)).map_err(|e| corrupt(what, e))
    })
    .transpose()
}

fn decode(row: &Row<'_>) -> Result<StoredScheduledTask> {
    let thread_id: Option<String> = row.get(6)?;
    let mode: String = row.get(7)?;
    let status: String = row.get(18)?;
    let task = ScheduledTask {
        id: ScheduledTaskId::new(row.get::<_, String>(0)?),
        title: row.get(1)?,
        prompt: row.get(2)?,
        enabled: row.get::<_, i64>(3)? == 1,
        schedule: json_col(row, 4, "schedule")?,
        project_id: ProjectId::new(row.get::<_, String>(5)?),
        thread_id: thread_id.map(ThreadId::new),
        thread_mode: Some(ThreadMode::parse(&mode).ok_or_else(|| corrupt("thread mode", &mode))?),
        workspace_strategy: json_col(row, 8, "workspace strategy")?,
        model_selection: json_col(row, 9, "model selection")?,
        runtime_mode: quoted_col(row, 10, "runtime mode")?,
        interaction_mode: quoted_col(row, 11, "interaction mode")?,
        created_by: quoted_col(row, 12, "creator")?,
        creation_source: quoted_col(row, 13, "creation source")?,
        created_at: time_col(row, 14, "created_at")?
            .ok_or_else(|| corrupt("created_at", "null"))?,
        updated_at: time_col(row, 15, "updated_at")?
            .ok_or_else(|| corrupt("updated_at", "null"))?,
        next_run_at: time_col(row, 16, "next_run_at")?,
        last_run_at: time_col(row, 17, "last_run_at")?,
        last_run_status: RunStatus::parse(&status).ok_or_else(|| corrupt("run status", &status))?,
        last_run_error: row.get(19)?,
        run_count: row.get::<_, i64>(20)?.max(0) as u64,
        webhook: None,
        blocked_by_policy: None,
    };
    Ok(StoredScheduledTask {
        task,
        webhook_token: row.get(21)?,
        webhook_secret: row.get(22)?,
    })
}

fn quoted<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => String::new(),
    }
}

fn find(conn: &Connection, id: &ScheduledTaskId) -> Result<Option<StoredScheduledTask>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM scheduled_tasks WHERE task_id = ?1"),
        [id.as_str()],
        |row| Ok(decode(row)),
    )
    .optional()?
    .transpose()
}

impl Store {
    /// Every task, newest created first. Not by update time: toggles, runs and edits rewrite it,
    /// and clients render this order as-is, so rows would move under the pointer.
    pub fn scheduled_tasks(&self) -> Result<Vec<StoredScheduledTask>> {
        self.read(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM scheduled_tasks ORDER BY created_at DESC, task_id ASC"
            ))?;
            let rows = statement.query_map([], |row| Ok(decode(row)))?;
            let mut tasks = Vec::new();
            for row in rows {
                // One undecodable row must not hide the rest.
                if let Ok(task) = row? {
                    tasks.push(task);
                }
            }
            Ok(tasks)
        })
    }

    pub fn scheduled_task(&self, id: &ScheduledTaskId) -> Result<Option<StoredScheduledTask>> {
        self.read(|conn| find(conn, id))
    }

    /// Enabled tasks whose time has come and that are not mid-run, soonest first.
    pub fn due_scheduled_tasks(&self, now: Timestamp) -> Result<Vec<StoredScheduledTask>> {
        self.read(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM scheduled_tasks
                 WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1
                   AND last_run_status <> 'running'
                 ORDER BY next_run_at ASC, task_id ASC"
            ))?;
            let rows = statement.query_map([iso(now)], |row| Ok(decode(row)))?;
            let mut tasks = Vec::new();
            for row in rows {
                if let Ok(task) = row? {
                    tasks.push(task);
                }
            }
            Ok(tasks)
        })
    }

    /// Saves a task. Run-state columns belong to run transitions, so a settings save never
    /// overwrites them. `Ok(false)`: `require_existing` and the task is gone.
    pub fn save_scheduled_task(&self, save: &SaveScheduledTask) -> Result<bool> {
        let task = &save.task;
        let kept = save
            .kept_schedule
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        self.write(|conn| {
            let changed = conn.execute(
                "INSERT INTO scheduled_tasks (task_id, title, prompt, enabled, schedule_json, project_id,
                   thread_id, thread_mode, workspace_strategy_json, model_selection_json, runtime_mode,
                   interaction_mode, created_by, creation_source, created_at, updated_at, next_run_at,
                   last_run_at, last_run_status, last_run_error, run_count, webhook_token, webhook_secret)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                        ?19, ?20, ?21, ?22, ?23
                 WHERE ?24 = 1 OR EXISTS (SELECT 1 FROM scheduled_tasks WHERE task_id = ?1)
                 ON CONFLICT (task_id) DO UPDATE SET
                   title = excluded.title,
                   prompt = excluded.prompt,
                   enabled = excluded.enabled,
                   schedule_json = excluded.schedule_json,
                   project_id = excluded.project_id,
                   -- A first run may bind the thread while this save is in flight, so a save
                   -- without a thread keeps any thread but the one it unbinds.
                   thread_id = CASE
                     WHEN excluded.thread_mode = 'new_thread' THEN NULL
                     WHEN excluded.project_id != scheduled_tasks.project_id THEN excluded.thread_id
                     ELSE COALESCE(excluded.thread_id, NULLIF(scheduled_tasks.thread_id, ?25))
                   END,
                   thread_mode = excluded.thread_mode,
                   workspace_strategy_json = excluded.workspace_strategy_json,
                   model_selection_json = excluded.model_selection_json,
                   runtime_mode = excluded.runtime_mode,
                   interaction_mode = excluded.interaction_mode,
                   updated_at = excluded.updated_at,
                   -- Keep a next_run_at that a finishing run moved during this save, unless
                   -- another edit changed the schedule or enabled state meanwhile.
                   next_run_at = CASE
                     WHEN ?26 = 1
                       AND scheduled_tasks.schedule_json IN (excluded.schedule_json, ?27)
                       AND scheduled_tasks.enabled = excluded.enabled
                     THEN scheduled_tasks.next_run_at
                     ELSE excluded.next_run_at
                   END,
                   -- Only a rotation changes a live token, so a save racing one cannot bring
                   -- the old URL back.
                   webhook_token = CASE
                     WHEN excluded.webhook_token IS NULL THEN NULL
                     ELSE COALESCE(scheduled_tasks.webhook_token, excluded.webhook_token)
                   END,
                   webhook_secret = CASE
                     WHEN ?28 = 1 THEN excluded.webhook_secret
                     ELSE scheduled_tasks.webhook_secret
                   END",
                params![
                    task.id.as_str(),
                    task.title,
                    task.prompt,
                    task.enabled as i64,
                    serde_json::to_string(&task.schedule)?,
                    task.project_id.as_str(),
                    task.thread_id.as_ref().map(|t| t.as_str()),
                    task.mode().as_str(),
                    serde_json::to_string(&task.workspace_strategy)?,
                    serde_json::to_string(&task.model_selection)?,
                    quoted(&task.runtime_mode),
                    quoted(&task.interaction_mode),
                    quoted(&task.created_by),
                    quoted(&task.creation_source),
                    iso(task.created_at),
                    iso(task.updated_at),
                    task.next_run_at.map(iso),
                    task.last_run_at.map(iso),
                    task.last_run_status.as_str(),
                    task.last_run_error,
                    task.run_count as i64,
                    save.webhook.token,
                    save.webhook.secret,
                    (!save.require_existing) as i64,
                    save.unbound_thread.as_ref().map(|t| t.as_str()),
                    kept.is_some() as i64,
                    kept,
                    save.webhook.secret_changed as i64,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn delete_scheduled_task(&self, id: &ScheduledTaskId) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "DELETE FROM scheduled_tasks WHERE task_id = ?1",
                [id.as_str()],
            )? > 0)
        })
    }

    /// Deletes the tasks that still target `thread`; returns their ids.
    pub fn delete_scheduled_tasks_for_thread(
        &self,
        thread: &ThreadId,
    ) -> Result<Vec<ScheduledTaskId>> {
        self.write(|conn| {
            let mut statement =
                conn.prepare("DELETE FROM scheduled_tasks WHERE thread_id = ?1 RETURNING task_id")?;
            let ids = statement
                .query_map([thread.as_str()], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(ids.into_iter().map(ScheduledTaskId::new).collect())
        })
    }

    /// Points tasks bound to these threads at the project the threads moved to.
    pub fn move_scheduled_tasks(&self, threads: &[ThreadId], project: &ProjectId) -> Result<usize> {
        if threads.is_empty() {
            return Ok(0);
        }
        self.write(|conn| {
            let marks = vec!["?"; threads.len()].join(",");
            let sql = format!(
                "UPDATE scheduled_tasks SET project_id = ?1
                 WHERE project_id != ?1 AND thread_id IN ({marks})"
            );
            let args = std::iter::once(project.as_str()).chain(threads.iter().map(|t| t.as_str()));
            Ok(conn.execute(&sql, params_from_iter(args))?)
        })
    }

    /// Pauses or resumes. `None`: the task is gone.
    pub fn set_scheduled_task_enabled(
        &self,
        id: &ScheduledTaskId,
        enabled: bool,
        next_run_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET enabled = ?2, next_run_at = ?3, updated_at = ?4
                 WHERE task_id = ?1",
                params![id.as_str(), enabled as i64, next_run_at.map(iso), iso(now)],
            )? > 0)
        })
    }

    /// Replaces the webhook token, only on the task this rotation read (a same-id replacement
    /// has a different `created_at`).
    pub fn rotate_scheduled_task_token(
        &self,
        id: &ScheduledTaskId,
        created_at: Timestamp,
        token: &str,
        now: Timestamp,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET webhook_token = ?2, updated_at = ?3
                 WHERE task_id = ?1 AND created_at = ?4",
                params![id.as_str(), token, iso(now), iso(created_at)],
            )? > 0)
        })
    }

    /// `markRunning`: `Ok(false)` when the task is gone.
    pub fn mark_scheduled_task_running(
        &self,
        id: &ScheduledTaskId,
        started_at: Timestamp,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET updated_at = ?2, last_run_at = ?2,
                   last_run_status = 'running', last_run_error = NULL
                 WHERE task_id = ?1",
                params![id.as_str(), iso(started_at)],
            )? > 0)
        })
    }

    /// `markCompleted`: only the row this run marked running (same start time) is stamped, so a
    /// task deleted mid-run and recreated under the same id is left alone.
    pub fn complete_scheduled_task_run(&self, done: &RunCompletion) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET updated_at = ?2, next_run_at = ?3, last_run_status = ?4,
                   last_run_error = ?5, run_count = run_count + 1
                 WHERE task_id = ?1 AND last_run_status = 'running' AND last_run_at = ?6",
                params![
                    done.id.as_str(),
                    iso(done.completed_at),
                    done.next_run_at.map(iso),
                    done.status.as_str(),
                    done.error,
                    iso(done.started_at),
                ],
            )? > 0)
        })
    }

    /// `releaseStuckRun` and crash recovery: a run left `running` becomes failed, and the next
    /// run advances, because the dispatch may already have gone out.
    pub fn fail_running_scheduled_task(
        &self,
        id: &ScheduledTaskId,
        message: &str,
        next_run_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET last_run_status = 'failed', last_run_error = ?2,
                   next_run_at = ?3, updated_at = ?4, run_count = run_count + 1
                 WHERE task_id = ?1 AND last_run_status = 'running'",
                params![id.as_str(), message, next_run_at.map(iso), iso(now)],
            )? > 0)
        })
    }

    /// Tasks left `running` by a process that died.
    pub fn running_scheduled_tasks(&self) -> Result<Vec<StoredScheduledTask>> {
        self.read(|conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM scheduled_tasks WHERE last_run_status = 'running'"
            ))?;
            let rows = statement.query_map([], |row| Ok(decode(row)))?;
            let mut tasks = Vec::new();
            for row in rows {
                if let Ok(task) = row? {
                    tasks.push(task);
                }
            }
            Ok(tasks)
        })
    }

    /// `rescheduleMissedRun`: moves a due task on without running it, only if no run or edit
    /// moved the row since `task` was read.
    pub fn reschedule_scheduled_task(
        &self,
        task: &ScheduledTask,
        next_run_at: Option<Timestamp>,
        now: Timestamp,
        run_error: Option<&str>,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET next_run_at = ?2, updated_at = ?3,
                   last_run_status = CASE WHEN ?4 IS NOT NULL AND last_run_status IS ?5
                     AND last_run_error IS ?6 THEN 'failed' ELSE last_run_status END,
                   last_run_error = CASE WHEN ?4 IS NOT NULL AND last_run_status IS ?5
                     AND last_run_error IS ?6 THEN ?4 ELSE last_run_error END
                 WHERE task_id = ?1 AND next_run_at IS ?7 AND last_run_at IS ?8",
                params![
                    task.id.as_str(),
                    next_run_at.map(iso),
                    iso(now),
                    run_error,
                    task.last_run_status.as_str(),
                    task.last_run_error,
                    task.next_run_at.map(iso),
                    task.last_run_at.map(iso),
                ],
            )? > 0)
        })
    }

    /// A first run binds the thread it made (`bindThread`): only a task that still has none.
    pub fn bind_scheduled_task_thread(
        &self,
        task: &ScheduledTask,
        thread: &ThreadId,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET thread_id = ?2
                 WHERE task_id = ?1 AND created_at = ?3 AND project_id = ?4
                   AND thread_id IS NULL AND thread_mode != 'new_thread'",
                params![
                    task.id.as_str(),
                    thread.as_str(),
                    iso(task.created_at),
                    task.project_id.as_str()
                ],
            )? > 0)
        })
    }

    /// A one-time task whose run completed at or after its time is spent (`recordRunOutcome`).
    pub fn delete_spent_once_task(
        &self,
        id: &ScheduledTaskId,
        started_at: Timestamp,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "DELETE FROM scheduled_tasks
                 WHERE task_id = ?1 AND last_run_at = ?2 AND last_run_status = 'succeeded'
                   AND next_run_at IS NULL AND json_extract(schedule_json, '$.type') = 'once'
                   AND julianday(last_run_at) >= julianday(json_extract(schedule_json, '$.runAt'))",
                params![id.as_str(), iso(started_at)],
            )? > 0)
        })
    }

    /// A dispatched run whose turn then failed turns the task's last run to failed.
    pub fn fail_dispatched_scheduled_run(
        &self,
        id: &ScheduledTaskId,
        started_at: Timestamp,
        error: &str,
        held_error: &str,
    ) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_tasks SET last_run_status = 'failed', last_run_error = ?3
                 WHERE task_id = ?1 AND last_run_at = ?2
                   AND (last_run_status = 'succeeded'
                     OR (last_run_status = 'failed' AND last_run_error = ?4))",
                params![id.as_str(), iso(started_at), error, held_error],
            )? > 0)
        })
    }
}
