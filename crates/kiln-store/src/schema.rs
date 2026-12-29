//! Schema and migrations.
//!
//! Our own file, modelled on upstream's `statev2.sqlite` (`docs/reference/orchestration.md` §3)
//! but not byte-compatible. Migrations are an append-only list; `PRAGMA user_version` is the
//! number applied, so opening is idempotent and a database from a newer build is refused.
//!
//! Entity tables share one shape (`ENTITY_TABLES`): `(thread_id, id)` key, the whole entity in
//! `payload_json`, and a few columns to order and filter on. Reads decode `payload_json`; the
//! other columns exist for queries only.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::error::{Result, StoreError};

/// Table, in the order a [`kiln_protocol::orchestration::ThreadProjection`] lists them.
pub(crate) const ENTITY_TABLES: &[&str] = &[
    "projection_runs",
    "projection_run_attempts",
    "projection_nodes",
    "projection_subagents",
    "projection_provider_sessions",
    "projection_provider_threads",
    "projection_provider_turns",
    "projection_runtime_requests",
    "projection_messages",
    "projection_plans",
    "projection_turn_items",
    "projection_checkpoint_scopes",
    "projection_checkpoints",
    "projection_context_handoffs",
    "projection_context_transfers",
];

const FOUNDATION: &str = "
CREATE TABLE orchestration_events (
  sequence INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id TEXT NOT NULL UNIQUE,
  aggregate_kind TEXT NOT NULL,
  stream_id TEXT NOT NULL,
  stream_version INTEGER NOT NULL,
  event_type TEXT NOT NULL,
  occurred_at TEXT NOT NULL,
  command_id TEXT,
  actor_kind TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  payload_bytes INTEGER NOT NULL,
  metadata_json TEXT NOT NULL
);
CREATE UNIQUE INDEX idx_events_stream_version ON orchestration_events(aggregate_kind, stream_id, stream_version);
CREATE INDEX idx_events_stream_sequence ON orchestration_events(stream_id, sequence);
CREATE INDEX idx_events_command ON orchestration_events(command_id) WHERE command_id IS NOT NULL;
CREATE INDEX idx_events_occurred_at ON orchestration_events(occurred_at);

CREATE TABLE orchestration_command_receipts (
  command_id TEXT PRIMARY KEY,
  aggregate_kind TEXT NOT NULL,
  aggregate_id TEXT NOT NULL,
  command_type TEXT NOT NULL,
  accepted_at TEXT NOT NULL,
  result_sequence INTEGER NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('accepted','rejected')),
  error TEXT
);

CREATE TABLE projection_threads (
  thread_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  title TEXT NOT NULL,
  created_at TEXT NOT NULL,
  archived_at TEXT,
  deleted_at TEXT,
  projection_updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  shell_json TEXT
);

CREATE TABLE projection_projects (
  project_id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  deleted_at TEXT,
  payload_json TEXT NOT NULL
);

CREATE TABLE projection_metadata (
  name TEXT PRIMARY KEY,
  last_sequence INTEGER NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE effect_outbox (
  effect_id TEXT PRIMARY KEY,
  command_id TEXT,
  thread_id TEXT NOT NULL,
  effect_type TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','running','succeeded','failed','cancelled')),
  attempt_count INTEGER NOT NULL DEFAULT 0,
  available_at TEXT NOT NULL,
  lease_owner TEXT,
  lease_expires_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  completed_at TEXT,
  last_error TEXT
);
CREATE INDEX effect_outbox_thread_status_idx ON effect_outbox(thread_id, status);
CREATE INDEX effect_outbox_status_idx ON effect_outbox(status, available_at);
";

/// `scheduled_tasks`, as T3's table of the same name (`ScheduledTaskService.ts`), minus the
/// webhook delivery log, which this server does not keep.
const SCHEDULED_TASKS: &str = "
CREATE TABLE scheduled_tasks (
  task_id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  prompt TEXT NOT NULL,
  enabled INTEGER NOT NULL,
  schedule_json TEXT NOT NULL,
  project_id TEXT NOT NULL,
  thread_id TEXT,
  thread_mode TEXT NOT NULL DEFAULT 'new_thread',
  workspace_strategy_json TEXT NOT NULL,
  model_selection_json TEXT NOT NULL,
  runtime_mode TEXT NOT NULL,
  interaction_mode TEXT NOT NULL,
  created_by TEXT NOT NULL,
  creation_source TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  next_run_at TEXT,
  last_run_at TEXT,
  last_run_status TEXT NOT NULL DEFAULT 'never',
  last_run_error TEXT,
  run_count INTEGER NOT NULL DEFAULT 0,
  webhook_token TEXT,
  webhook_secret TEXT
);
CREATE INDEX scheduled_tasks_due_idx ON scheduled_tasks(enabled, next_run_at);
CREATE INDEX scheduled_tasks_thread_idx ON scheduled_tasks(thread_id);
";
/// The first migration, for a test that needs a database one version behind.
#[cfg(test)]
pub(crate) fn foundation_for_tests() -> String {
    format!("{FOUNDATION}\n{}", entity_table_ddl())
}

fn entity_table_ddl() -> String {
    ENTITY_TABLES
        .iter()
        .map(|table| {
            format!(
                "CREATE TABLE {table} (
  thread_id TEXT NOT NULL,
  id TEXT NOT NULL,
  run_id TEXT,
  ord INTEGER NOT NULL DEFAULT 0,
  kind TEXT,
  status TEXT,
  at TEXT,
  payload_json TEXT NOT NULL,
  PRIMARY KEY (thread_id, id)
);
CREATE INDEX {table}_order_idx ON {table}(thread_id, ord);
"
            )
        })
        .collect()
}

fn migrations() -> Vec<String> {
    vec![
        format!("{FOUNDATION}\n{}", entity_table_ddl()),
        crate::search::migration(),
        SCHEDULED_TASKS.to_owned(),
        // Schema version 3 settled expired final leases without delivery and used five attempts.
        "UPDATE effect_outbox SET completed_at = NULL, lease_expires_at = updated_at
         WHERE status = 'failed' AND last_error = 'lease expired' AND attempt_count >= 5"
            .to_owned(),
        // Version 5 backfills projected shell JSON in Rust.
        String::new(),
        crate::telegram::MIGRATION.to_owned(),
        crate::telegram::ALERTS_MIGRATION.to_owned(),
        crate::telegram::BUTTONS_MIGRATION.to_owned(),
        crate::telegram::MENU_BUTTONS_MIGRATION.to_owned(),
        crate::telegram::NEW_THREAD_MIGRATION.to_owned(),
        crate::telegram::QUESTIONS_MIGRATION.to_owned(),
        crate::telegram::DELIVERY_MIGRATION.to_owned(),
        // Version 13 adds the alert title if a previous migration run did not add it.
        String::new(),
        crate::terminal_threads::MIGRATION.to_owned(),
        crate::terminal_threads::MEANT_TO_RUN_MIGRATION.to_owned(),
        crate::terminal_threads::FIRST_MESSAGE_MIGRATION.to_owned(),
    ]
}

/// How many migrations this database has seen.
fn applied(conn: &Connection) -> Result<usize> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? as usize)
}

/// Whether a newer build has migrated the database at `path`, so that [`crate::Store::open`]
/// refuses it. Changes nothing, also while another process has it open. `false` for a missing one.
pub fn is_too_new(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(applied(&conn)? > migrations().len())
}

/// Applies every migration this database has not seen. Safe to call on every open.
pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    let migrations = migrations();
    let applied = applied(conn)?;
    if applied > migrations.len() {
        return Err(StoreError::Corrupt(format!(
            "database schema version {applied} is newer than this build ({})",
            migrations.len()
        )));
    }
    for (index, sql) in migrations.iter().enumerate().skip(applied) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        if index + 1 == 5 {
            crate::shell::backfill_running_subagents(&tx)?;
        } else if index + 1 == 13 {
            crate::telegram::migrate_delivery_title(&tx)?;
        }
        tx.pragma_update(None, "user_version", (index + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}
