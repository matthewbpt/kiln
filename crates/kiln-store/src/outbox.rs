//! The transactional effect outbox.
//!
//! A command never calls a provider; it enqueues an effect in the same transaction as its
//! events. A worker (in `kiln-server`) claims, runs and settles effects through this API.
//!
//! * **Per-thread FIFO.** An effect is claimable only if nothing older is pending or running on
//!   its thread. A retrying effect keeps its place, so backoff blocks the lane on purpose (a
//!   turn must not overtake a pending rollback).
//! * **Retry.** Each claim counts as an attempt. After a failed attempt `n` the effect is
//!   retried after `min(30s, 100ms * 2^(n-1))`; after [`MAX_ATTEMPTS`] it is `failed`.
//! * **Leases.** A worker can renew or settle its current claim until a claim sweep releases
//!   its expired lease. [`Store::reconcile_outbox`] releases or cancels work left running by a
//!   dead process.
//!
//! Title generation has a separate lane. Settled rows are retained.

use chrono::{DateTime, Duration, Utc};
use kiln_protocol::ids::{CommandId, ThreadId};
use kiln_protocol::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::Value;

use crate::clock::stamp;
use crate::db::Store;
use crate::error::{Result, StoreError};

pub const MAX_ATTEMPTS: u32 = 5;
const MAX_BACKOFF_MS: i64 = 30_000;
const BASE_BACKOFF_MS: i64 = 100;

/// Effects that are safe to run again after the process died mid-run (`EffectOutbox.ts:150-171`).
/// Everything else is process-bound (its live provider session is gone) and is cancelled.
pub const REPLAY_SAFE_EFFECT_TYPES: &[&str] = &[
    "provider-runtime.continue",
    "provider-session.detach",
    "provider-thread.rollback",
    "checkpoint.capture",
    "scheduled-tasks.cleanup",
    "terminal.cleanup",
    "preview.cleanup",
    "attachment.cleanup",
    "thread-content.purge",
    "thread-title.generate",
    "delegated-tasks.stop",
];

/// Effects tied to a live provider session (`EffectOutbox.ts` `PROCESS_BOUND_EFFECT_TYPES`). Once
/// the process is gone so is the session, so they are retired on recovery, never replayed.
pub const PROCESS_BOUND_EFFECT_TYPES: &[&str] = &[
    "provider-session.apply-model-selection",
    "provider-session.apply-thread-title",
    "provider-turn.start",
    "provider-turn.interrupt",
    "provider-turn.steer",
    "provider-turn.restart",
    "runtime-request.respond",
];

/// The delay before retrying after failed attempt number `attempt` (1-based).
pub fn retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(20);
    Duration::milliseconds((BASE_BACKOFF_MS << shift).min(MAX_BACKOFF_MS))
}

#[derive(Clone, Debug, PartialEq)]
pub struct NewEffect {
    /// Deterministic where a retried command could enqueue it twice (e.g.
    /// `effect:checkpoint.capture:<runId>`); enqueueing an id that exists is a no-op.
    pub effect_id: String,
    /// The command that asked for it, when that is not the one being committed.
    pub command_id: Option<CommandId>,
    pub thread_id: ThreadId,
    pub effect_type: String,
    pub payload: Value,
}

/// Cancels a thread's unsettled effects, optionally only of the given types.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectCancel {
    pub thread_id: ThreadId,
    pub effect_types: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl EffectStatus {
    fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            other => return Err(StoreError::Corrupt(format!("effect status {other}"))),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EffectRecord {
    pub effect_id: String,
    pub command_id: Option<CommandId>,
    pub thread_id: ThreadId,
    pub effect_type: String,
    pub payload: Value,
    pub status: EffectStatus,
    pub attempt_count: u32,
    pub available_at: Timestamp,
    pub last_error: Option<String>,
    pub lease_owner: Option<String>,
}

/// What a failed attempt led to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryOutcome {
    /// Back to `pending`, claimable again at `available_at`.
    Retrying { available_at: Timestamp },
    /// Out of attempts: now `failed`, with exhaustion ready to claim.
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReconcileReport {
    pub requeued: u64,
    pub cancelled: u64,
    pub exhausted: Vec<EffectRecord>,
}

/// What [`Store::claim_effect`] found.
#[derive(Clone, Debug, PartialEq)]
pub enum EffectClaim {
    Claimed(Box<EffectRecord>),
    /// The last attempt was lost. Deliver exhaustion and acknowledge it with
    /// `Store::complete_effect_exhaustion`. Until then the thread's lane stays occupied.
    Exhausted(Box<EffectRecord>),
    /// Nothing is claimable now. `next_due_in` is how long until the earliest waiting effect's
    /// `available_at` or running effect's lease passes; `None` when nothing will come due by
    /// itself, so only a wake (a new effect, a lane freed by a settle or cancel) brings work.
    Idle {
        next_due_in: Option<Duration>,
    },
}

/// Which jobs a worker may claim.
#[derive(Clone, Copy, Debug)]
pub enum EffectLane {
    Both { title_limit: usize },
    Regular,
    Titles,
}

impl EffectLane {
    fn claim_limits(self) -> (Option<bool>, i64) {
        match self {
            Self::Both { title_limit } => (None, i64::try_from(title_limit).unwrap_or(i64::MAX)),
            Self::Regular => (Some(false), 0),
            Self::Titles => (Some(true), 1),
        }
    }
}

// A failed row without completed_at still needs its exhaustion handler. It has a lease of its
// own so one worker delivers it and another can pick it up if that worker disappears too.
const EXPIRED_LEASE_EXISTS: &str = "SELECT EXISTS (
    SELECT 1 FROM effect_outbox WHERE lease_expires_at <= ?1
      AND (?2 IS NULL OR (effect_type = 'thread-title.generate') = ?2)
      AND (status = 'running' OR (status = 'failed' AND completed_at IS NULL)))";

/// The oldest claimable effect: due, and nothing older pending or anything running on its thread.
const CLAIMABLE: &str = "SELECT e.effect_id FROM effect_outbox e
     WHERE e.status = 'pending' AND e.available_at <= ?1
       AND (?3 IS NULL OR (e.effect_type = 'thread-title.generate') = ?3)
       AND (e.effect_type <> 'thread-title.generate' OR ?2 > (
         SELECT COUNT(*) FROM effect_outbox
         WHERE effect_type = 'thread-title.generate' AND status = 'running'))
       AND NOT EXISTS (
         SELECT 1 FROM effect_outbox o
         WHERE o.thread_id = e.thread_id AND o.rowid <> e.rowid
           AND (o.effect_type = 'thread-title.generate') = (e.effect_type = 'thread-title.generate')
           AND (o.status = 'running' OR (o.status = 'failed' AND o.completed_at IS NULL)
                OR (o.status = 'pending' AND o.rowid < e.rowid)))
     ORDER BY e.rowid LIMIT 1";

/// The earliest instant after `?1` at which a pending effect becomes available or a running
/// effect's lease expires. Instants at or before `?1` were already weighed by the claim: such an
/// effect was claimable, or it waits on its lane, which a settle (that worker loops on), a wake
/// or a lease expiry (counted here) frees.
const NEXT_DUE: &str = "SELECT MIN(due) FROM (
       SELECT MIN(available_at) AS due FROM effect_outbox WHERE status = 'pending' AND available_at > ?1
       UNION ALL
       SELECT MIN(lease_expires_at) FROM effect_outbox WHERE lease_expires_at > ?1
         AND (status = 'running' OR (status = 'failed' AND completed_at IS NULL)))";

fn next_due_in(conn: &Connection, now: DateTime<Utc>, now_text: &str) -> Result<Option<Duration>> {
    let due: Option<String> = conn
        .prepare_cached(NEXT_DUE)?
        .query_row(params![now_text], |row| row.get(0))?;
    due.map(|due| {
        let due: Timestamp = due
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("next due: {e}")))?;
        Ok(due.as_datetime() - now)
    })
    .transpose()
}

const COLUMNS: &str = "effect_id, command_id, thread_id, effect_type, payload_json, status, attempt_count, available_at, last_error, lease_owner";

fn record(row: &Row<'_>) -> Result<EffectRecord> {
    let available_at: String = row.get(7)?;
    Ok(EffectRecord {
        effect_id: row.get(0)?,
        command_id: row.get::<_, Option<String>>(1)?.map(CommandId::from),
        thread_id: ThreadId::new(row.get::<_, String>(2)?),
        effect_type: row.get(3)?,
        payload: serde_json::from_str(&row.get::<_, String>(4)?)?,
        status: EffectStatus::parse(&row.get::<_, String>(5)?)?,
        attempt_count: row.get::<_, i64>(6)? as u32,
        available_at: available_at
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("available_at: {e}")))?,
        last_error: row.get(8)?,
        lease_owner: row.get(9)?,
    })
}

pub(crate) fn enqueue(
    conn: &Connection,
    effect: &NewEffect,
    command_id: Option<&CommandId>,
    now: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO effect_outbox (effect_id, command_id, thread_id, effect_type, payload_json, status, available_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6, ?6)",
        params![
            effect.effect_id,
            effect.command_id.as_ref().or(command_id).map(CommandId::as_str),
            effect.thread_id.as_str(),
            effect.effect_type,
            serde_json::to_string(&effect.payload)?,
            now
        ],
    )?;
    Ok(())
}

pub(crate) fn cancel_unsettled(
    conn: &Connection,
    thread_id: &ThreadId,
    types: Option<&[String]>,
    now: &str,
) -> Result<u64> {
    let mut stmt = conn.prepare(
        "SELECT effect_id, effect_type FROM effect_outbox WHERE thread_id = ?1 AND status IN ('pending', 'running')",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![thread_id.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut cancelled = 0;
    for (id, effect_type) in rows {
        if types.is_some_and(|t| !t.contains(&effect_type)) {
            continue;
        }
        cancelled += conn.execute(
            "UPDATE effect_outbox SET status = 'cancelled', completed_at = ?1, updated_at = ?1, lease_owner = NULL, lease_expires_at = NULL WHERE effect_id = ?2",
            params![now, id],
        )? as u64;
    }
    Ok(cancelled)
}

impl Store {
    pub fn enqueue_effect(&self, effect: &NewEffect) -> Result<()> {
        let now = self.now_text();
        self.write(|conn| enqueue(conn, effect, None, &now))
    }

    /// Claims the oldest effect to run for `worker`, holding it for `lease`. Test helper: an
    /// exhausted effect is not delivered here (workers use [`Store::claim_effect`]).
    pub fn claim_next_effect(&self, worker: &str, lease: Duration) -> Result<Option<EffectRecord>> {
        Ok(match self.claim_effect(worker, lease)? {
            EffectClaim::Claimed(record) => Some(*record),
            EffectClaim::Exhausted(_) | EffectClaim::Idle { .. } => None,
        })
    }

    /// Claims a lost final attempt for delivery, claims the oldest effect to run, or says how
    /// long until work may become claimable without a wake. Claims are held for `lease`.
    ///
    /// A read decides first whether there is anything to do (a claimable effect or an expired
    /// lease), so an idle outbox never takes the write lock. The write transaction checks again:
    /// the read is only a fast path, and another worker may have claimed in between.
    pub fn claim_effect(&self, worker: &str, lease: Duration) -> Result<EffectClaim> {
        self.claim_effect_in_lane(
            worker,
            lease,
            EffectLane::Both {
                title_limit: usize::MAX,
            },
        )
    }

    pub fn claim_effect_in_lane(
        &self,
        worker: &str,
        lease: Duration,
        lane: EffectLane,
    ) -> Result<EffectClaim> {
        let (titles_only, title_limit) = lane.claim_limits();
        self.count_outbox_claim_check();
        let now = self.now();
        let (now_text, expires) = (stamp(now), stamp(now + lease));
        let idle = self.read(|conn| {
            let tx = conn.transaction()?;
            let busy = tx
                .prepare_cached(EXPIRED_LEASE_EXISTS)?
                .query_row(params![now_text, titles_only], |row| row.get::<_, bool>(0))?
                || tx
                    .prepare_cached(CLAIMABLE)?
                    .query_row(params![now_text, title_limit, titles_only], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()?
                    .is_some();
            if busy {
                return Ok(None);
            }
            Ok(Some(next_due_in(&tx, now, &now_text)?))
        })?;
        if let Some(next_due_in) = idle {
            return Ok(EffectClaim::Idle { next_due_in });
        }
        self.count_outbox_claim_transaction();
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exhausted = tx
                .prepare_cached(&format!(
                    "UPDATE effect_outbox SET status = 'failed', updated_at = ?1,
                       lease_owner = ?3, lease_expires_at = ?4,
                       last_error = CASE WHEN status = 'running' THEN 'lease expired' ELSE last_error END
                     WHERE rowid = (
                       SELECT rowid FROM effect_outbox WHERE lease_expires_at <= ?1
                         AND (?5 IS NULL OR (effect_type = 'thread-title.generate') = ?5)
                         AND ((status = 'running' AND attempt_count >= ?2)
                              OR (status = 'failed' AND completed_at IS NULL))
                       ORDER BY rowid LIMIT 1)
                     RETURNING {COLUMNS}"
                ))?
                .query_row(params![now_text, MAX_ATTEMPTS, worker, expires, titles_only], |row| Ok(record(row)))
                .optional()?
                .transpose()?;
            if let Some(record) = exhausted {
                tx.commit()?;
                return Ok(EffectClaim::Exhausted(Box::new(record)));
            }
            // The remaining expired running effects have attempts left.
            tx.prepare_cached(
                "UPDATE effect_outbox SET status = 'pending', lease_owner = NULL, lease_expires_at = NULL, updated_at = ?1
                 WHERE status = 'running' AND lease_expires_at <= ?1
                   AND (?2 IS NULL OR (effect_type = 'thread-title.generate') = ?2)",
            )?
            .execute(params![now_text, titles_only])?;
            let id: Option<String> = tx
                .prepare_cached(CLAIMABLE)?
                .query_row(params![now_text, title_limit, titles_only], |row| row.get(0))
                .optional()?;
            let Some(id) = id else {
                let next_due_in = next_due_in(&tx, now, &now_text)?;
                // Keep the lease releases above even when nothing is claimable.
                tx.commit()?;
                return Ok(EffectClaim::Idle { next_due_in });
            };
            tx.prepare_cached(
                "UPDATE effect_outbox SET status = 'running', attempt_count = attempt_count + 1, lease_owner = ?1, lease_expires_at = ?2, updated_at = ?3 WHERE effect_id = ?4",
            )?
            .execute(params![worker, expires, now_text, id])?;
            let claimed = tx
                .prepare_cached(&format!(
                    "SELECT {COLUMNS} FROM effect_outbox WHERE effect_id = ?1"
                ))?
                .query_row(params![id], |row| Ok(record(row)))??;
            tx.commit()?;
            Ok(EffectClaim::Claimed(Box::new(claimed)))
        })
    }

    /// Extends the current claim's lease to at least `lease` from now. An expired claim can
    /// still renew until a claim sweep releases it. Returns false if the claim has been retired
    /// or replaced. The attempt number also fences successive claims by the same owner.
    pub fn renew_effect_lease(&self, claimed: &EffectRecord, lease: Duration) -> Result<bool> {
        self.write(|conn| {
            let now = self.now();
            let changed = conn
                .prepare_cached(
                    "UPDATE effect_outbox SET lease_expires_at = MAX(lease_expires_at, ?1), updated_at = ?2
                     WHERE effect_id = ?3 AND status = 'running' AND attempt_count = ?4
                       AND lease_owner = ?5",
                )?
                .execute(params![
                    stamp(now + lease),
                    stamp(now),
                    claimed.effect_id,
                    claimed.attempt_count,
                    claimed.lease_owner
                ])?;
            Ok(changed > 0)
        })
    }

    /// Acknowledges delivery of an exhausted effect. A lost acknowledgement can cause replay,
    /// so the handler's durable outcome must be idempotent.
    pub fn complete_effect_exhaustion(&self, effect_id: &str) -> Result<()> {
        let now = self.now_text();
        self.write(|conn| {
            conn.execute(
                "UPDATE effect_outbox SET completed_at = ?1, updated_at = ?1,
                   lease_owner = NULL, lease_expires_at = NULL
                 WHERE effect_id = ?2 AND status = 'failed' AND completed_at IS NULL",
                params![now, effect_id],
            )?;
            Ok(())
        })
    }

    /// Marks a claimed effect done. `false` if this claim is no longer current: the effect was
    /// cancelled, or its lease expired and another worker claimed it (each claim is a new
    /// attempt, so a stale holder cannot settle the newer claim).
    pub fn succeed_effect(&self, claimed: &EffectRecord) -> Result<bool> {
        self.write(|conn| {
            Ok(conn.execute(
                "UPDATE effect_outbox SET status = 'succeeded', completed_at = ?1, updated_at = ?1, lease_owner = NULL, lease_expires_at = NULL, last_error = NULL
                 WHERE effect_id = ?2 AND status = 'running' AND attempt_count = ?3
                   AND lease_owner = ?4",
                params![self.now_text(), claimed.effect_id, claimed.attempt_count, claimed.lease_owner],
            )? > 0)
        })
    }

    /// Records a failed attempt of a claimed effect: retry with backoff, or fail it for good.
    /// `None` if this claim is no longer current (see [`Store::succeed_effect`]).
    pub fn fail_effect_attempt(
        &self,
        claimed: &EffectRecord,
        error: &str,
    ) -> Result<Option<RetryOutcome>> {
        let effect_id = claimed.effect_id.as_str();
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = self.now();
            let now_text = stamp(now);
            let attempts: Option<i64> = tx
                .query_row(
                    "SELECT attempt_count FROM effect_outbox
                     WHERE effect_id = ?1 AND status = 'running' AND attempt_count = ?2
                       AND lease_owner = ?3",
                    params![effect_id, claimed.attempt_count, claimed.lease_owner],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(attempts) = attempts else { return Ok(None) };
            let outcome = if attempts as u32 >= MAX_ATTEMPTS {
                tx.execute(
                    "UPDATE effect_outbox SET status = 'failed', updated_at = ?1, last_error = ?2,
                       lease_owner = NULL, lease_expires_at = ?1 WHERE effect_id = ?3",
                    params![now_text, error, effect_id],
                )?;
                RetryOutcome::Failed
            } else {
                let available_at = now + retry_delay(attempts as u32);
                tx.execute(
                    "UPDATE effect_outbox SET status = 'pending', available_at = ?1, updated_at = ?2, last_error = ?3, lease_owner = NULL, lease_expires_at = NULL WHERE effect_id = ?4",
                    params![stamp(available_at), now_text, error, effect_id],
                )?;
                RetryOutcome::Retrying { available_at: Timestamp::new(available_at) }
            };
            tx.commit()?;
            Ok(Some(outcome))
        })
    }

    /// Cancels a thread's pending and running effects (optionally only some types).
    pub fn cancel_unsettled_effects(
        &self,
        thread_id: &ThreadId,
        types: Option<&[String]>,
    ) -> Result<u64> {
        let now = self.now_text();
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let n = cancel_unsettled(&tx, thread_id, types, &now)?;
            tx.commit()?;
            Ok(n)
        })
    }

    /// Startup recovery. Replay-safe running effects with attempts left go back to `pending`.
    /// Process-bound effects are otherwise cancelled because the provider session died with
    /// the process. Final attempts and unfinished exhaustion deliveries go to startup recovery.
    pub fn reconcile_outbox(&self, replay_safe: &[&str]) -> Result<ReconcileReport> {
        let now = self.now_text();
        self.write(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Older versions could requeue a final attempt at startup, leaving it pending at
            // the limit. Settle those too. The server delivers these before starting workers.
            let exhausted = tx
                .prepare_cached(&format!(
                    "UPDATE effect_outbox SET status = 'failed', updated_at = ?1,
                      lease_owner = NULL, lease_expires_at = ?1,
                      last_error = CASE status
                        WHEN 'running' THEN 'worker lost on restart'
                        WHEN 'pending' THEN 'attempt limit reached before restart'
                        ELSE last_error END
                     WHERE (status IN ('pending', 'running') AND attempt_count >= ?2)
                        OR (status = 'failed' AND completed_at IS NULL)
                     RETURNING {COLUMNS}"
                ))?
                .query_map(params![now, MAX_ATTEMPTS], |row| Ok(record(row)))?
                .map(|row| row?)
                .collect::<Result<Vec<_>>>()?;
            let unsettled: Vec<(String, String, String)> = tx
                .prepare(
                    "SELECT effect_id, effect_type, status FROM effect_outbox WHERE status IN ('pending', 'running')",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<std::result::Result<_, _>>()?;
            let mut report = ReconcileReport { exhausted, ..ReconcileReport::default() };
            for (id, effect_type, status) in unsettled {
                let running = status == "running";
                if running && replay_safe.contains(&effect_type.as_str()) {
                    tx.execute(
                        "UPDATE effect_outbox SET status = 'pending', available_at = ?1, updated_at = ?1, lease_owner = NULL, lease_expires_at = NULL, last_error = 'released on startup' WHERE effect_id = ?2",
                        params![now, id],
                    )?;
                    report.requeued += 1;
                } else if running || PROCESS_BOUND_EFFECT_TYPES.contains(&effect_type.as_str()) {
                    tx.execute(
                        "UPDATE effect_outbox SET status = 'cancelled', completed_at = ?1, updated_at = ?1, lease_owner = NULL, lease_expires_at = NULL, last_error = 'process-bound effect lost on restart' WHERE effect_id = ?2",
                        params![now, id],
                    )?;
                    report.cancelled += 1;
                }
            }
            tx.commit()?;
            Ok(report)
        })
    }

    /// The effects of this type that are waiting or running, on any thread.
    pub fn unsettled_effects(&self, effect_type: &str) -> Result<Vec<EffectRecord>> {
        self.read(|conn| {
            conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM effect_outbox
                 WHERE status IN ('pending', 'running') AND effect_type = ?1"
            ))?
            .query_map(params![effect_type], |row| Ok(record(row)))?
            .map(|row| row?)
            .collect()
        })
    }

    pub fn effect(&self, effect_id: &str) -> Result<Option<EffectRecord>> {
        self.read(|conn| {
            conn.query_row(
                &format!("SELECT {COLUMNS} FROM effect_outbox WHERE effect_id = ?1"),
                params![effect_id],
                |row| Ok(record(row)),
            )
            .optional()?
            .transpose()
        })
    }
}
