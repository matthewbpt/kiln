//! The scheduler and `scheduledTasks.*` behind it (`ScheduledTaskService.ts`).
//!
//! A task stores a prompt and a trigger. A tick every few seconds runs the tasks whose time has
//! come: it launches the task's thread (or sends into the thread it is bound to) and records the
//! run. What T3 does that this keeps:
//!
//! - an **interval** task that is late catches up with one run, then counts from the run's end; a
//!   **fixed-time** run more than ten minutes late is skipped ("the server was not running"),
//!   because running yesterday's 09:00 report at 15:00 is not what anyone scheduled;
//! - a **one-time** task counts from its run's start, and is deleted once a run that began at or
//!   after its time completes (its thread stays);
//! - fixed times are read in the **server's local zone** (`timeZone` in the list tells clients);
//! - a bound thread that still holds the previous occurrence queued does not collect another;
//! - a run left `running` by a crash is failed on startup, and a manual run of a task that is
//!   already running is refused;
//! - deleting a task's thread deletes the task.
//!
//! Webhook tasks are stored, listed and have a token to rotate, but nothing receives their
//! requests yet (see `docs/reference/scheduled-tasks.md`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Local, Utc};
use futures::Stream;
use kiln_domain::schedule::{is_missed_fixed_time_run, is_same_schedule, next_run_at};
use kiln_protocol::ids::{MessageId, ProjectId, ScheduledTaskId, ThreadId, encode_part};
use kiln_protocol::orchestration::{
    Actor, Command, CreationSource, RunStatus as ThreadRunStatus, WorkspaceStrategy,
};
use kiln_protocol::scheduled_task::{
    DeleteResult, ListResult, MIN_INTERVAL_MS, MutationResult, RunStatus, Schedule, ScheduledTask,
    ScheduledTaskError, SetEnabledInput, ThreadMode, UpsertInput, UpsertSchedule, WebhookEndpoint,
    WebhookSignature,
};
use kiln_protocol::terminal_thread::SCHEDULE_REFUSED;
use kiln_protocol::time::Timestamp;
use kiln_store::{Clock, RunCompletion, SaveScheduledTask, StoredScheduledTask, WebhookWrite};
use serde_json::json;
use tokio::sync::{broadcast, watch};

use crate::orchestrator::{InitialMessage, LaunchInput, Orchestrator};

/// `WEBHOOK_ROUTE_PREFIX`.
pub const WEBHOOK_ROUTE_PREFIX: &str = "/api/hooks";
const TICK: Duration = Duration::from_secs(5);
/// How long a dispatched run is followed for its outcome (`RUN_OUTCOME_WAIT_MS`).
const RUN_OUTCOME_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
const HELD_OCCURRENCE_ERROR: &str = "A previous occurrence is held in the thread queue. Resume or remove it to run this task again.";
const MISSED_ERROR: &str =
    "Missed a scheduled run because the server was not running at that time.";

type Failure = ScheduledTaskError;

fn fail(message: impl Into<String>, task: Option<&ScheduledTaskId>) -> Failure {
    ScheduledTaskError::new(message, task.cloned())
}

/// The zone fixed-time schedules read their clock in.
#[derive(Clone, Debug)]
pub enum ScheduleZone {
    /// The server's own zone, as T3 reads it.
    Local,
    /// A fixed offset with the name clients are shown. For tests, which must not depend on the
    /// machine's zone.
    Fixed(FixedOffset, String),
}

impl ScheduleZone {
    fn name(&self) -> String {
        match self {
            ScheduleZone::Local => iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into()),
            ScheduleZone::Fixed(_, name) => name.clone(),
        }
    }

    fn next_run_at(&self, schedule: &Schedule, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            ScheduleZone::Local => next_run_at(schedule, from.with_timezone(&Local)),
            ScheduleZone::Fixed(offset, _) => next_run_at(schedule, from.with_timezone(offset)),
        }
    }
}

/// What the scheduler reads time and zone from: the system's, unless a test says otherwise.
#[derive(Clone)]
pub struct SchedulerOptions {
    pub clock: Arc<dyn Clock>,
    pub zone: ScheduleZone,
    /// How often due work is looked for.
    pub tick: Duration,
}

impl std::fmt::Debug for SchedulerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchedulerOptions")
            .field("zone", &self.zone)
            .field("tick", &self.tick)
            .finish_non_exhaustive()
    }
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        SchedulerOptions {
            clock: Arc::new(kiln_store::SystemClock),
            zone: ScheduleZone::Local,
            tick: TICK,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trigger {
    Scheduled,
    Manual,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Trigger::Scheduled => "scheduled",
            Trigger::Manual => "manual",
        }
    }
}

/// What a run came to.
#[derive(Clone, Debug)]
pub struct RunOutcome {
    pub task: ScheduledTask,
    /// The thread the run went to, `None` if nothing was dispatched.
    pub thread_id: Option<ThreadId>,
    pub dispatch_failed: bool,
}

struct Inner {
    orchestrator: Orchestrator,
    options: SchedulerOptions,
    /// Tasks mid-run in this process.
    active: Mutex<HashSet<String>>,
    changes: broadcast::Sender<()>,
}

#[derive(Clone)]
pub struct ScheduledTaskService {
    inner: Arc<Inner>,
}

/// Holds a task's run reservation; dropping it releases it, even when the run is cancelled.
struct Reservation {
    inner: Arc<Inner>,
    id: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.inner
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

fn ts(at: DateTime<Utc>) -> Timestamp {
    Timestamp::new(at)
}

fn terminal(status: ThreadRunStatus) -> bool {
    matches!(
        status,
        ThreadRunStatus::Completed
            | ThreadRunStatus::Interrupted
            | ThreadRunStatus::Failed
            | ThreadRunStatus::Cancelled
            | ThreadRunStatus::RolledBack
    )
}

impl ScheduledTaskService {
    pub fn new(orchestrator: Orchestrator, options: SchedulerOptions) -> Self {
        let (changes, _) = broadcast::channel(16);
        ScheduledTaskService {
            inner: Arc::new(Inner {
                orchestrator,
                options,
                active: Mutex::new(HashSet::new()),
                changes,
            }),
        }
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.options.clock.now()
    }

    fn notify(&self) {
        let _ = self.inner.changes.send(());
    }

    fn next_run(&self, task: &ScheduledTask, from: DateTime<Utc>) -> Option<Timestamp> {
        if !task.enabled {
            return None;
        }
        self.inner
            .options
            .zone
            .next_run_at(&task.schedule, from)
            .map(ts)
    }

    async fn store<T: Send + 'static>(
        &self,
        task: Option<&ScheduledTaskId>,
        what: &'static str,
        f: impl FnOnce(&kiln_store::Store) -> kiln_store::Result<T> + Send + 'static,
    ) -> Result<T, Failure> {
        self.inner.orchestrator.blocking(f).await.map_err(|error| {
            tracing::warn!(%error, what, "scheduled task store call failed");
            fail(format!("Could not {what}."), task)
        })
    }

    /// The wire task: webhook endpoint filled from the stored token.
    fn present(&self, stored: StoredScheduledTask) -> ScheduledTask {
        let mut task = stored.task;
        if matches!(task.schedule, Schedule::Webhook { .. })
            && let Some(token) = stored.webhook_token
        {
            task.webhook = Some(WebhookEndpoint {
                path: format!(
                    "{WEBHOOK_ROUTE_PREFIX}/{}/{token}",
                    encode_part(task.id.as_str())
                ),
                url: None,
                has_secret: stored.webhook_secret.is_some(),
            });
        }
        task
    }

    /// Scratch projects and folders that are not Git repositories cannot hold a worktree.
    async fn holds_no_worktree(&self, project: &ProjectId) -> bool {
        if self.inner.orchestrator.is_scratch_project(project).await {
            return true;
        }
        let key = project.clone();
        let Ok(Some(shell)) = self
            .store(None, "load the project", move |s| s.project(&key))
            .await
        else {
            return false;
        };
        kiln_git::repo::repository_root(std::path::Path::new(&shell.workspace_root))
            .await
            .is_none()
    }

    async fn find(&self, id: &ScheduledTaskId) -> Result<Option<StoredScheduledTask>, Failure> {
        let key = id.clone();
        self.store(Some(id), "load the schedule task", move |s| {
            s.scheduled_task(&key)
        })
        .await
    }

    async fn load(&self, id: &ScheduledTaskId) -> Result<ScheduledTask, Failure> {
        match self.find(id).await? {
            Some(stored) => Ok(self.present(stored)),
            None => Err(fail("Schedule task not found.", Some(id))),
        }
    }

    // --- reads -------------------------------------------------------------------------------

    pub async fn list(&self) -> Result<ListResult, Failure> {
        let stored = self
            .store(None, "list schedule tasks", |s| s.scheduled_tasks())
            .await?;
        Ok(ListResult {
            tasks: stored.into_iter().map(|s| self.present(s)).collect(),
            time_zone: Some(self.inner.options.zone.name()),
        })
    }

    /// The list now, and again after every change.
    pub fn subscribe(
        &self,
    ) -> impl Stream<Item = Result<ListResult, Failure>> + Send + 'static + use<> {
        let service = self.clone();
        // Subscribe before reading, so a change between the two is not lost.
        let receiver = self.inner.changes.subscribe();
        futures::stream::unfold(
            (service, receiver, true),
            |(service, mut receiver, first)| async move {
                // Lagging only means several changes: one fresh read covers them.
                if !first
                    && matches!(
                        receiver.recv().await,
                        Err(broadcast::error::RecvError::Closed)
                    )
                {
                    return None;
                }
                let listed = service.list().await;
                Some((listed, (service, receiver, false)))
            },
        )
    }

    // --- writes ------------------------------------------------------------------------------

    pub async fn upsert(&self, input: UpsertInput) -> Result<MutationResult, Failure> {
        let now = self.now();
        let id = input.id.clone().unwrap_or_else(|| match &input.command_id {
            Some(command) => ScheduledTaskId::new(format!("scheduled-task:{command}")),
            None => ScheduledTaskId::new(format!("scheduled-task:{}", uuid::Uuid::new_v4())),
        });
        let existing = self.find(&id).await?;
        let existing_task = existing.as_ref().map(|stored| &stored.task);

        let thread_mode = match input.thread_mode {
            Some(mode) => mode,
            None => {
                let stored = existing_task.map_or(ThreadMode::NewThread, ScheduledTask::mode);
                if stored == ThreadMode::NewThread && input.thread_id.is_some() {
                    ThreadMode::Continue
                } else {
                    stored
                }
            }
        };
        let kept_thread = input.thread_id.clone().or_else(|| {
            if input.unbind_thread == Some(true) {
                None
            } else {
                existing_task.and_then(|task| task.thread_id.clone())
            }
        });
        // A bound thread belongs to its project, so moving the task leaves it for a new one.
        let moved_off_thread = existing_task.is_some_and(|task| {
            task.project_id != input.project_id && kept_thread == task.thread_id
        });
        let thread_id = if thread_mode == ThreadMode::NewThread || moved_off_thread {
            None
        } else {
            kept_thread
        };
        // An unchanged destination is not rechecked, so a task on an archived thread stays editable.
        if let Some(thread) = &thread_id
            && existing_task.and_then(|task| task.thread_id.as_ref()) != Some(thread)
        {
            self.require_destination_thread(thread, &input.project_id, &id)
                .await?;
        }

        let schedule = self.stored_schedule(&input, existing_task, &id)?;
        let webhook = self.webhook_write(&input, existing.as_ref(), &id)?;

        // A folder that is not a Git repository, Scratch included, cannot hold a worktree.
        // The project is not checked: a task may outlive it, and its runs then fail.
        let workspace_strategy =
            if matches!(input.workspace_strategy, WorkspaceStrategy::Worktree { .. })
                && self.holds_no_worktree(&input.project_id).await
            {
                WorkspaceStrategy::Root { branch: None }
            } else {
                input.workspace_strategy.clone()
            };

        let schedule_unchanged = existing_task.is_some_and(|task| {
            task.enabled == input.enabled && is_same_schedule(&task.schedule, &schedule)
        });
        let mut task = ScheduledTask {
            id: id.clone(),
            title: input.title.clone(),
            prompt: input.prompt.clone(),
            enabled: input.enabled,
            schedule,
            project_id: input.project_id.clone(),
            thread_id,
            thread_mode: Some(thread_mode),
            workspace_strategy,
            model_selection: input.model_selection.clone(),
            runtime_mode: input.runtime_mode,
            interaction_mode: input.interaction_mode,
            created_by: existing_task
                .map(|task| task.created_by)
                .or(input.created_by)
                .unwrap_or(Actor::User),
            creation_source: input.creation_source.unwrap_or(CreationSource::Web),
            created_at: existing_task.map_or(ts(now), |task| task.created_at),
            updated_at: ts(now),
            next_run_at: None,
            last_run_at: existing_task.and_then(|task| task.last_run_at),
            last_run_status: existing_task.map_or(RunStatus::Never, |task| task.last_run_status),
            last_run_error: existing_task.and_then(|task| task.last_run_error.clone()),
            run_count: existing_task.map_or(0, |task| task.run_count),
            webhook: None,
            blocked_by_policy: None,
        };
        // Editing a title or prompt must not postpone (or resurrect) a due run: only a schedule
        // or enabled change restarts the clock.
        task.next_run_at = if schedule_unchanged {
            existing_task.and_then(|task| task.next_run_at)
        } else {
            self.next_run(&task, now)
        };
        if !schedule_unchanged {
            self.require_future_once(&task, now)?;
        }

        let save = SaveScheduledTask {
            task: task.clone(),
            require_existing: input.require_existing == Some(true),
            kept_schedule: schedule_unchanged
                .then(|| existing_task.map(|task| task.schedule.clone()))
                .flatten(),
            unbound_thread: if task.thread_id.is_none() && input.unbind_thread == Some(true) {
                existing_task.and_then(|task| task.thread_id.clone())
            } else {
                None
            },
            webhook,
        };
        let saved = self
            .store(Some(&id), "save schedule task", move |s| {
                s.save_scheduled_task(&save)
            })
            .await?;
        if !saved {
            return Err(fail("Schedule task not found.", Some(&id)));
        }
        self.notify();
        Ok(MutationResult {
            task: self.load(&id).await?,
        })
    }

    /// The schedule as stored: a one-time run time in UTC, webhook signature headers lower-cased.
    fn stored_schedule(
        &self,
        input: &UpsertInput,
        existing: Option<&ScheduledTask>,
        id: &ScheduledTaskId,
    ) -> Result<Schedule, Failure> {
        Ok(match &input.schedule {
            UpsertSchedule::Interval { every_ms } => {
                if *every_ms < MIN_INTERVAL_MS {
                    return Err(fail("An interval must be at least 60000 ms.", Some(id)));
                }
                Schedule::Interval {
                    every_ms: *every_ms,
                }
            }
            UpsertSchedule::FixedTime {
                time_of_day,
                weekdays,
            } => {
                if kiln_protocol::scheduled_task::parse_time_of_day(time_of_day).is_none() {
                    return Err(fail("Time of day must be HH:MM.", Some(id)));
                }
                if weekdays
                    .as_ref()
                    .is_some_and(|days| days.iter().any(|day| *day > 6))
                {
                    return Err(fail(
                        "Weekdays run from 0 (Sunday) to 6 (Saturday).",
                        Some(id),
                    ));
                }
                Schedule::FixedTime {
                    time_of_day: time_of_day.clone(),
                    weekdays: weekdays.clone(),
                }
            }
            UpsertSchedule::Once { run_at } => {
                let at = DateTime::parse_from_rfc3339(run_at)
                    .map_err(|_| fail("Expected an ISO date and time with an offset.", Some(id)))?;
                Schedule::Once {
                    run_at: ts(at.with_timezone(&Utc)).to_string(),
                }
            }
            UpsertSchedule::Webhook {
                signature,
                max_delivery_age_minutes,
                dedupe,
                filters,
            } => {
                let stored = match existing.map(|task| &task.schedule) {
                    Some(Schedule::Webhook {
                        dedupe, filters, ..
                    }) => Some((dedupe.clone(), filters.clone())),
                    _ => None,
                };
                Schedule::Webhook {
                    signature: signature.as_ref().map(|signature| WebhookSignature {
                        header: signature.header.to_lowercase(),
                        encoding: signature.encoding,
                        prefix: signature.prefix.clone(),
                    }),
                    max_delivery_age_minutes: *max_delivery_age_minutes,
                    // Omitted keeps what is stored, so a client that predates a field can re-save.
                    dedupe: dedupe
                        .clone()
                        .or_else(|| stored.as_ref().and_then(|(dedupe, _)| dedupe.clone())),
                    filters: filters
                        .clone()
                        .or_else(|| stored.as_ref().and_then(|(_, filters)| filters.clone())),
                }
            }
        })
    }

    fn webhook_write(
        &self,
        input: &UpsertInput,
        existing: Option<&StoredScheduledTask>,
        id: &ScheduledTaskId,
    ) -> Result<WebhookWrite, Failure> {
        let UpsertSchedule::Webhook { signature, .. } = &input.schedule else {
            return Ok(WebhookWrite::none());
        };
        let token = existing
            .and_then(|stored| stored.webhook_token.clone())
            .unwrap_or_else(new_webhook_token);
        let stored_secret = existing.and_then(|stored| stored.webhook_secret.clone());
        if signature.as_ref().is_some_and(|s| s.secret_ref.is_some()) {
            return Err(fail("That secret request is not available.", Some(id)));
        }
        let provided = signature.as_ref().and_then(|s| s.secret.clone());
        let secret = match signature {
            None => None,
            Some(_) => provided.clone().or(stored_secret),
        };
        if signature.is_some() && secret.is_none() {
            return Err(fail(
                "A webhook signature check needs a signing secret.",
                Some(id),
            ));
        }
        Ok(WebhookWrite {
            token: Some(token),
            secret_changed: signature.is_none() || provided.is_some() || existing.is_none(),
            secret,
        })
    }

    /// An enabled one-time task with a past time would never run, so saving it is an error.
    fn require_future_once(&self, task: &ScheduledTask, now: DateTime<Utc>) -> Result<(), Failure> {
        if task.enabled
            && matches!(task.schedule, Schedule::Once { .. })
            && self.next_run(task, now).is_none()
        {
            return Err(fail(
                "The run time has passed. Pick a time in the future.",
                Some(&task.id),
            ));
        }
        Ok(())
    }

    async fn require_destination_thread(
        &self,
        thread: &ThreadId,
        project: &ProjectId,
        task: &ScheduledTaskId,
    ) -> Result<(), Failure> {
        let key = thread.clone();
        let (shell, terminal) = self
            .store(Some(task), "read the destination thread", move |s| {
                Ok((s.thread_shell(&key)?, s.terminal_thread(&key)?.is_some()))
            })
            .await?;
        let Some(shell) = shell else {
            return Err(fail("That thread no longer exists.", Some(task)));
        };
        if shell.archived_at.is_some() {
            return Err(fail(
                "That thread is archived. Unarchive it or pick another destination.",
                Some(task),
            ));
        }
        if &shell.project_id != project {
            return Err(fail(
                "That thread belongs to a different project.",
                Some(task),
            ));
        }
        if terminal {
            return Err(fail(SCHEDULE_REFUSED, Some(task)));
        }
        Ok(())
    }

    pub async fn set_enabled(&self, input: SetEnabledInput) -> Result<MutationResult, Failure> {
        let existing = self.load(&input.id).await?;
        if existing.enabled == input.enabled {
            return Ok(MutationResult { task: existing });
        }
        let now = self.now();
        let mut resumed = existing.clone();
        resumed.enabled = input.enabled;
        self.require_future_once(&resumed, now)?;
        let next = self.next_run(&resumed, now);
        let (key, enabled) = (input.id.clone(), input.enabled);
        let updated = self
            .store(Some(&input.id), "update schedule task", move |s| {
                s.set_scheduled_task_enabled(&key, enabled, next, ts(now))
            })
            .await?;
        if !updated {
            return Err(fail("Schedule task not found.", Some(&input.id)));
        }
        self.notify();
        resumed.next_run_at = next;
        resumed.updated_at = ts(now);
        Ok(MutationResult { task: resumed })
    }

    pub async fn delete(&self, id: &ScheduledTaskId) -> Result<DeleteResult, Failure> {
        let key = id.clone();
        self.store(Some(id), "delete schedule task", move |s| {
            s.delete_scheduled_task(&key)
        })
        .await?;
        self.notify();
        Ok(DeleteResult { id: id.clone() })
    }

    /// Deletes the tasks that still target this thread.
    pub async fn delete_for_thread(&self, thread: &ThreadId) -> Result<(), Failure> {
        let key = thread.clone();
        let removed = self
            .store(None, "delete the thread's schedule tasks", move |s| {
                s.delete_scheduled_tasks_for_thread(&key)
            })
            .await?;
        if !removed.is_empty() {
            self.notify();
        }
        Ok(())
    }

    /// Points tasks bound to these threads at the project they moved to.
    pub async fn move_thread_tasks(
        &self,
        threads: Vec<ThreadId>,
        project: ProjectId,
    ) -> Result<(), Failure> {
        let moved = self
            .store(None, "move the thread's schedule tasks", move |s| {
                s.move_scheduled_tasks(&threads, &project)
            })
            .await?;
        if moved > 0 {
            self.notify();
        }
        Ok(())
    }

    pub async fn rotate_webhook_token(
        &self,
        id: &ScheduledTaskId,
    ) -> Result<MutationResult, Failure> {
        let task = self.load(id).await?;
        if !matches!(task.schedule, Schedule::Webhook { .. }) {
            return Err(fail("Only webhook tasks have a URL token.", Some(id)));
        }
        let (key, created_at, now) = (id.clone(), task.created_at, ts(self.now()));
        let token = new_webhook_token();
        let rotated = self
            .store(Some(id), "rotate webhook token", move |s| {
                s.rotate_scheduled_task_token(&key, created_at, &token, now)
            })
            .await?;
        if !rotated {
            return Err(fail("Schedule task was deleted or replaced.", Some(id)));
        }
        self.notify();
        Ok(MutationResult {
            task: self.load(id).await?,
        })
    }

    /// Runs a task now. The outcome names the thread it went to.
    pub async fn run_now(&self, id: &ScheduledTaskId) -> Result<RunOutcome, Failure> {
        let task = self.load(id).await?;
        if matches!(task.schedule, Schedule::Webhook { .. }) {
            return Err(fail(
                "Webhook tasks run when their URL receives a request.",
                Some(id),
            ));
        }
        self.run_task(task, Trigger::Manual).await
    }

    // --- running -----------------------------------------------------------------------------

    fn reserve(&self, id: &ScheduledTaskId) -> Option<Reservation> {
        let mut active = self
            .inner
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.insert(id.to_string()).then(|| Reservation {
            inner: self.inner.clone(),
            id: id.to_string(),
        })
    }

    async fn run_task(&self, task: ScheduledTask, trigger: Trigger) -> Result<RunOutcome, Failure> {
        let Some(_reservation) = self.reserve(&task.id) else {
            return match trigger {
                Trigger::Manual => Err(fail("Schedule task is already running.", Some(&task.id))),
                Trigger::Scheduled => Ok(RunOutcome {
                    task,
                    thread_id: None,
                    dispatch_failed: false,
                }),
            };
        };
        let started_at = self.now();
        let mut marked = false;
        let result = self
            .run_reserved(&task, trigger, started_at, &mut marked)
            .await;
        if let Err(error) = &result
            && marked
        {
            self.release_stuck_run(&task, started_at, &error.message)
                .await;
        }
        result
    }

    async fn run_reserved(
        &self,
        snapshot: &ScheduledTask,
        trigger: Trigger,
        started_at: DateTime<Utc>,
        marked: &mut bool,
    ) -> Result<RunOutcome, Failure> {
        let skipped = |task: ScheduledTask| RunOutcome {
            task,
            thread_id: None,
            dispatch_failed: false,
        };
        // Re-read stale poll snapshots so deleted, paused or postponed tasks cannot fire.
        let Some(active) = self
            .find(&snapshot.id)
            .await?
            .map(|stored| self.present(stored))
        else {
            return match trigger {
                Trigger::Scheduled => Ok(skipped(snapshot.clone())),
                Trigger::Manual => Err(fail("Schedule task not found.", Some(&snapshot.id))),
            };
        };
        if trigger == Trigger::Scheduled
            && (!active.enabled
                || active
                    .next_run_at
                    .is_none_or(|next| next.as_datetime() > started_at))
        {
            return Ok(skipped(active));
        }
        // A thread that stays busy would otherwise collect one copy of the prompt per interval.
        if trigger == Trigger::Scheduled
            && !matches!(active.schedule, Schedule::Once { .. })
            && let Some(thread) = &active.thread_id
            && let Some(occurrence) = self.queued_occurrence(&active.id, thread).await
        {
            let held = occurrence == Occurrence::Held;
            self.reschedule_missed_run(&active, started_at, held.then_some(HELD_OCCURRENCE_ERROR))
                .await?;
            return Ok(skipped(active));
        }
        // It stays due for the next server.
        let gate = &self.inner.orchestrator.inner.work_gate;
        let Some(_starting) = gate.starting() else {
            return match trigger {
                Trigger::Scheduled => Ok(skipped(active)),
                Trigger::Manual => Err(fail(crate::work::CLOSED, Some(&active.id))),
            };
        };

        let started = ts(started_at);
        let key = active.id.clone();
        if !self
            .store(
                Some(&key.clone()),
                "mark schedule task as running",
                move |s| s.mark_scheduled_task_running(&key, started),
            )
            .await?
        {
            return Err(fail("Schedule task not found.", Some(&active.id)));
        }
        *marked = true;
        self.notify();

        let fire_key = format!(
            "{}:{}:{}",
            active.id,
            started_at.timestamp_millis(),
            trigger.as_str()
        );
        let command_id = format!("scheduled-task:{fire_key}");
        let message_id = format!("scheduled-task-message:{fire_key}");
        let dispatched = self.dispatch(&active, &command_id, &message_id).await;

        let completed_at = self.now();
        let (status, error, thread_id) = match dispatched {
            Ok(thread) => (RunStatus::Succeeded, None, Some(thread)),
            Err(message) => (RunStatus::Failed, Some(message), None),
        };
        // The record is built from what is stored now: an edit may have landed mid-run.
        let current = self
            .find(&active.id)
            .await?
            .map(|stored| self.present(stored));
        let Some(current) = current else {
            return Ok(RunOutcome {
                dispatch_failed: status == RunStatus::Failed,
                task: active,
                thread_id,
            });
        };
        // A manual run that starts before a one-time run must not use it up.
        let count_from = if matches!(current.schedule, Schedule::Once { .. }) {
            started_at
        } else {
            completed_at
        };
        let next_run_at = self.next_run(&current, count_from);
        let done = RunCompletion {
            id: active.id.clone(),
            started_at: started,
            completed_at: ts(completed_at),
            next_run_at,
            status,
            error: error.clone(),
        };
        let written = self
            .store(Some(&active.id), "record schedule task run", {
                let done = done.clone();
                move |s| s.complete_scheduled_task_run(&done)
            })
            .await?;
        let mut recorded = current;
        if written {
            self.notify();
            recorded = self.load(&active.id).await.unwrap_or(recorded);
            if let Some(thread) = &thread_id {
                let service = self.clone();
                let (id, thread, message) = (
                    active.id.clone(),
                    thread.clone(),
                    MessageId::new(message_id),
                );
                tokio::spawn(async move {
                    service
                        .record_run_outcome(id, started, thread, message)
                        .await;
                });
            }
        }
        Ok(RunOutcome {
            task: recorded,
            thread_id,
            dispatch_failed: status == RunStatus::Failed,
        })
    }

    /// Sends the prompt: into the bound thread, or into a new thread the run launches.
    async fn dispatch(
        &self,
        task: &ScheduledTask,
        command_id: &str,
        message_id: &str,
    ) -> Result<ThreadId, String> {
        let orchestrator = &self.inner.orchestrator;
        match &task.thread_id {
            None => {
                let launched = orchestrator
                    .launch(
                        LaunchInput {
                            command_id: command_id.to_owned(),
                            creation_source: Some(task.creation_source),
                            thread_id: None,
                            reuse_existing_thread: None,
                            project_id: task.project_id.to_string(),
                            title: task.title.clone(),
                            generate_title: Some(false),
                            model_selection: task.model_selection.clone(),
                            runtime_mode: task.runtime_mode,
                            interaction_mode: task.interaction_mode,
                            workspace_strategy: task.workspace_strategy.clone(),
                            initial_message: Some(InitialMessage {
                                message_id: Some(message_id.to_owned()),
                                text: task.prompt.clone(),
                                context: None,
                                attachments: Vec::new(),
                                scheduled_task_id: Some(task.id.to_string()),
                            }),
                            link_origin: None,
                            delegated_from: None,
                            terminal: None,
                        },
                        task.created_by,
                    )
                    .await
                    .map_err(|error| {
                        // T3 names the step that failed, not the reason.
                        if error.message.ends_with("was not found.")
                            && error.message.starts_with("Project ")
                        {
                            format!("Thread launch {command_id} failed during resolve-project.")
                        } else {
                            error.message
                        }
                    })?;
                if task.mode() != ThreadMode::NewThread {
                    self.bind_thread(task, &launched.thread_id).await;
                }
                Ok(launched.thread_id)
            }
            Some(thread) => {
                let command: Command = serde_json::from_value(json!({
                    "type": "message.dispatch",
                    "createdBy": task.created_by,
                    "creationSource": task.creation_source,
                    "commandId": command_id,
                    "threadId": thread,
                    "messageId": message_id,
                    "scheduledTaskId": task.id,
                    "text": task.prompt,
                    "attachments": [],
                    "freshContext": (task.mode() == ThreadMode::FreshSession).then_some(true),
                    "explicitQueue": true,
                    "dispatchMode": {"type": "queue_after_active"},
                }))
                .map_err(|error| error.to_string())?;
                orchestrator
                    .dispatch(command)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(thread.clone())
            }
        }
    }

    /// The run already started the thread, so a failed write only costs the binding. A thread
    /// deleted before the binding landed already ran its task cleanup, so apply it here.
    async fn bind_thread(&self, task: &ScheduledTask, thread: &ThreadId) {
        let (snapshot, key) = (task.clone(), thread.clone());
        if let Err(error) = self
            .store(Some(&task.id), "bind schedule task to thread", move |s| {
                s.bind_scheduled_task_thread(&snapshot, &key)
            })
            .await
        {
            tracing::warn!(%error.message, "could not bind a scheduled task to its first thread");
            return;
        }
        let key = thread.clone();
        let shell = self
            .store(None, "read the thread", move |s| s.thread_shell(&key))
            .await;
        if matches!(shell, Ok(None)) {
            let _ = self.delete_for_thread(thread).await;
        }
    }

    async fn queued_occurrence(
        &self,
        task: &ScheduledTaskId,
        thread: &ThreadId,
    ) -> Option<Occurrence> {
        let projection = self.inner.orchestrator.projection(thread).await.ok()??;
        let ours: HashSet<_> = projection
            .messages
            .iter()
            .filter(|message| message.scheduled_task_id.as_ref() == Some(task))
            .map(|message| message.id.clone())
            .collect();
        let occurrences: Vec<_> = projection
            .runs
            .iter()
            .filter(|run| {
                run.status == ThreadRunStatus::Queued && ours.contains(&run.user_message_id)
            })
            .collect();
        if occurrences.is_empty() {
            None
        } else if occurrences.iter().any(|run| run.queue_held == Some(true)) {
            Some(Occurrence::Held)
        } else {
            Some(Occurrence::Queued)
        }
    }

    /// Moves a due task on without running it, `run_error` recorded when given.
    async fn reschedule_missed_run(
        &self,
        task: &ScheduledTask,
        now: DateTime<Utc>,
        run_error: Option<&str>,
    ) -> Result<(), Failure> {
        let next = self.next_run(task, now);
        tracing::info!(task = %task.id, missed = ?task.next_run_at, ?next, "skipping schedule task run");
        let snapshot = task.clone();
        let error = run_error.map(str::to_owned);
        let updated = self
            .store(
                Some(&task.id),
                "reschedule missed schedule task run",
                move |s| s.reschedule_scheduled_task(&snapshot, next, ts(now), error.as_deref()),
            )
            .await?;
        if updated {
            self.notify();
        }
        Ok(())
    }

    /// A failure between marking a run and recording it must still write a terminal record:
    /// due work skips `running` rows forever, and the dispatch may already have gone out.
    async fn release_stuck_run(
        &self,
        task: &ScheduledTask,
        started_at: DateTime<Utc>,
        message: &str,
    ) {
        let now = self.now();
        let current = self.find(&task.id).await.ok().flatten();
        let Some(current) = current else { return };
        let mut source = self.present(current);
        source.last_run_at = Some(ts(started_at));
        let next = self.next_after_run(&source, now);
        let (key, text) = (task.id.clone(), message.to_owned());
        let _ = self
            .store(Some(&task.id), "release schedule task run", move |s| {
                s.fail_running_scheduled_task(&key, &text, next, ts(now))
            })
            .await;
        self.notify();
    }

    /// Next run after an interrupted run. A one-time task counts from the run's start, so a
    /// manual run that began before its time does not use it up.
    fn next_after_run(&self, task: &ScheduledTask, now: DateTime<Utc>) -> Option<Timestamp> {
        let from = match (&task.schedule, task.last_run_at) {
            (Schedule::Once { .. }, Some(started)) => started.as_datetime(),
            _ => now,
        };
        self.next_run(task, from)
    }

    /// Follows a dispatched run: the dispatch is recorded once the message is accepted, but the
    /// provider can still reject the turn, and a finished one-time task is spent.
    async fn record_run_outcome(
        &self,
        task: ScheduledTaskId,
        started: Timestamp,
        thread: ThreadId,
        message: MessageId,
    ) {
        let mut events = self.inner.orchestrator.subscribe();
        let deadline = tokio::time::Instant::now() + RUN_OUTCOME_WAIT;
        loop {
            let projection = match self.inner.orchestrator.projection(&thread).await {
                Ok(Some(projection)) => projection,
                _ => return,
            };
            if let Some(run) = projection
                .runs
                .iter()
                .find(|run| run.user_message_id == message)
                && terminal(run.status)
            {
                self.settle_outcome(&task, started, &projection, run).await;
                return;
            }
            // Wake for the next batch that touches this thread.
            loop {
                match tokio::time::timeout_at(deadline, events.recv()).await {
                    Err(_) | Ok(Err(broadcast::error::RecvError::Closed)) => return,
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => break,
                    Ok(Ok(batch)) => {
                        let touched = batch.iter().any(|logged| {
                            matches!(&logged.event, kiln_store::NewEvent::Thread(event) if event.thread_id == thread)
                        });
                        if touched {
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn settle_outcome(
        &self,
        task: &ScheduledTaskId,
        started: Timestamp,
        projection: &kiln_protocol::orchestration::ThreadProjection,
        run: &kiln_protocol::orchestration::Run,
    ) {
        if run.status == ThreadRunStatus::Completed {
            let key = task.clone();
            if let Ok(true) = self
                .store(Some(task), "remove the spent schedule task", move |s| {
                    s.delete_spent_once_task(&key, started)
                })
                .await
            {
                self.notify();
            }
            return;
        }
        // A queued message promoted to a steer cancels its run and joins the active one.
        if run.status == ThreadRunStatus::Cancelled
            && projection
                .messages
                .iter()
                .find(|message| message.id == run.user_message_id)
                .is_some_and(|message| message.run_id.as_ref() != Some(&run.id))
        {
            return;
        }
        let error = provider_failure(projection, run).unwrap_or_else(|| {
            match run.status {
                ThreadRunStatus::Interrupted => "The run was stopped.",
                ThreadRunStatus::Cancelled => "The run was cancelled.",
                ThreadRunStatus::RolledBack => "The run was rolled back.",
                _ => "The run failed.",
            }
            .to_owned()
        });
        let key = task.clone();
        if let Ok(true) = self
            .store(
                Some(task),
                "record the failed schedule task run",
                move |s| {
                    s.fail_dispatched_scheduled_run(&key, started, &error, HELD_OCCURRENCE_ERROR)
                },
            )
            .await
        {
            self.notify();
        }
    }

    // --- the tick ----------------------------------------------------------------------------

    /// Runs what is due now: one pass, tasks in due order. A fixed-time run that is too late is
    /// skipped; everything else runs.
    pub async fn run_due(&self) {
        let now = self.now();
        let due = match self
            .store(None, "list schedule tasks", move |s| {
                s.due_scheduled_tasks(ts(now))
            })
            .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error.message, "could not list due scheduled tasks");
                return;
            }
        };
        for stored in due {
            let task = self.present(stored);
            let Some(due_at) = task.next_run_at.map(|at| at.as_datetime()) else {
                continue;
            };
            let outcome = if is_missed_fixed_time_run(&task.schedule, due_at, now) {
                self.reschedule_missed_run(&task, now, Some(MISSED_ERROR))
                    .await
            } else {
                self.run_task(task.clone(), Trigger::Scheduled)
                    .await
                    .map(|_| ())
            };
            if let Err(error) = outcome {
                tracing::warn!(task = %task.id, %error.message, "scheduled task run failed");
            }
        }
    }

    /// Fails runs a dead process left `running`: the due filter would skip them forever.
    pub async fn recover_interrupted(&self) {
        let Ok(stuck) = self
            .store(None, "list running schedule tasks", |s| {
                s.running_scheduled_tasks()
            })
            .await
        else {
            return;
        };
        let now = self.now();
        for stored in stuck {
            let task = self.present(stored);
            let next = self.next_after_run(&task, now);
            let key = task.id.clone();
            let _ = self
                .store(Some(&task.id), "recover schedule task run", move |s| {
                    s.fail_running_scheduled_task(
                        &key,
                        "Run was interrupted by a server restart.",
                        next,
                        ts(now),
                    )
                })
                .await;
        }
        self.notify();
    }

    /// Recovers, then ticks until the server stops; deletes a thread's tasks when it is deleted.
    pub fn spawn(&self, mut shutdown: watch::Receiver<bool>) -> Vec<tokio::task::JoinHandle<()>> {
        let ticker = {
            let service = self.clone();
            let mut stop = shutdown.clone();
            tokio::spawn(async move {
                service.recover_interrupted().await;
                loop {
                    service.run_due().await;
                    tokio::select! {
                        _ = tokio::time::sleep(service.inner.options.tick) => {}
                        _ = stop.wait_for(|stop| *stop) => return,
                    }
                }
            })
        };
        let cleaner = {
            let service = self.clone();
            let mut events = self.inner.orchestrator.subscribe();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        batch = events.recv() => match batch {
                            Ok(batch) => {
                                for logged in batch.iter() {
                                    if let kiln_store::NewEvent::Thread(event) = &logged.event
                                        && event.body.event_type() == "thread.deleted"
                                    {
                                        let _ = service.delete_for_thread(&event.thread_id).await;
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => return,
                        },
                        _ = async { let _ = shutdown.wait_for(|stop| *stop).await; } => return,
                    }
                }
            })
        };
        vec![ticker, cleaner]
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Occurrence {
    Queued,
    Held,
}

/// The message of the run's last failed error item (`latestRootProviderFailure`).
fn provider_failure(
    projection: &kiln_protocol::orchestration::ThreadProjection,
    run: &kiln_protocol::orchestration::Run,
) -> Option<String> {
    let items = serde_json::to_value(&projection.turn_items).ok()?;
    items
        .as_array()?
        .iter()
        .rev()
        .filter(|item| item["runId"].as_str() == Some(run.id.as_str()) && item["type"] == "error")
        .find_map(|item| item["failure"]["message"].as_str().map(str::to_owned))
}

/// 32 random bytes, URL-safe: the secret in a webhook's address.
fn new_webhook_token() -> String {
    use base64::Engine;
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
