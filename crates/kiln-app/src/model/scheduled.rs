//! Scheduled tasks as the Scheduled tasks page shows and edits them (T3's
//! `ScheduledTasksSettings.tsx` and `scheduledTasksSettings.logic.ts`).
//!
//! The list (what each environment's server says, kept live), how a task reads in a row, and the
//! draft the form edits, validated into the `scheduledTasks.upsert` input. Pure: the clock and the
//! machine's zone come in as arguments.

use std::collections::BTreeMap;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Timelike, Utc};
use serde_json::{Value, json};

use super::{EnvironmentId, ModelSelection, OptionValue, ProjectId, ThreadId};

/// A task's trigger. Webhook tasks are listed and can be paused or deleted; this client does not
/// create them.
#[derive(Clone, Debug, PartialEq)]
pub enum TaskSchedule {
    Interval {
        every_ms: u64,
    },
    FixedTime {
        time_of_day: String,
        weekdays: Vec<u8>,
    },
    Once {
        run_at: DateTime<Utc>,
    },
    Webhook,
}

/// `ScheduledTaskThreadMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThreadMode {
    #[default]
    NewThread,
    Continue,
    FreshSession,
}

impl ThreadMode {
    pub const ALL: [ThreadMode; 3] = [Self::NewThread, Self::Continue, Self::FreshSession];

    pub fn wire(self) -> &'static str {
        match self {
            Self::NewThread => "new_thread",
            Self::Continue => "continue",
            Self::FreshSession => "fresh_session",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NewThread => "New thread each run",
            Self::Continue => "One thread, continuing the conversation",
            Self::FreshSession => "One thread, fresh session each run",
        }
    }

    /// What the destination does, under the field.
    pub fn hint(self) -> &'static str {
        match self {
            Self::NewThread => "Each run starts a new thread with the workspace and model below.",
            Self::Continue => {
                "Each run continues this conversation, in its workspace and with its current model."
            }
            Self::FreshSession => {
                "Each run starts a fresh session in this thread, without earlier runs' context."
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastRun {
    Never,
    Running,
    Succeeded,
    Failed,
}

impl LastRun {
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Never => None,
            Self::Running => Some("Running"),
            Self::Succeeded => Some("Succeeded"),
            Self::Failed => Some("Failed"),
        }
    }
}

/// Where a run works.
#[derive(Clone, Debug, PartialEq)]
pub enum TaskWorkspace {
    /// The project's own checkout.
    Root,
    /// A new worktree from `base_ref`.
    Worktree { base_ref: String },
    /// A checkout the task was given elsewhere (kept as stored; edited as text).
    Existing { path: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScheduledTask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub enabled: bool,
    pub schedule: TaskSchedule,
    pub project_id: ProjectId,
    /// The thread a one-thread task posts to, once its first run has made it.
    pub thread_id: Option<ThreadId>,
    pub thread_mode: ThreadMode,
    pub workspace: TaskWorkspace,
    pub model: ModelSelection,
    /// What the server sent for the model, kept so an edit that leaves the model alone sends it
    /// back untouched.
    pub model_wire: Value,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub last_run: LastRun,
    pub last_run_error: Option<String>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub run_count: u64,
    /// Why the task cannot run whatever `enabled` says (an administrator's policy).
    pub blocked_by_policy: Option<String>,
}

impl ScheduledTask {
    pub fn is_webhook(&self) -> bool {
        matches!(self.schedule, TaskSchedule::Webhook)
    }
}

/// One environment's tasks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EnvironmentTasks {
    /// A list has arrived since the connection opened.
    pub loaded: bool,
    pub tasks: Vec<ScheduledTask>,
    /// The server's IANA zone, which fixed-time schedules are read in.
    pub time_zone: Option<String>,
    pub error: Option<String>,
}

/// Every environment's tasks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScheduledTasks {
    by_environment: BTreeMap<EnvironmentId, EnvironmentTasks>,
}

impl ScheduledTasks {
    pub fn set(&mut self, environment: EnvironmentId, tasks: EnvironmentTasks) {
        self.by_environment.insert(environment, tasks);
    }

    pub fn forget(&mut self, environment: &EnvironmentId) {
        self.by_environment.remove(environment);
    }

    pub fn of(&self, environment: &EnvironmentId) -> Option<&EnvironmentTasks> {
        self.by_environment.get(environment)
    }

    pub fn environments(&self) -> impl Iterator<Item = (&EnvironmentId, &EnvironmentTasks)> {
        self.by_environment.iter()
    }

    pub fn task(&self, environment: &EnvironmentId, id: &str) -> Option<&ScheduledTask> {
        self.of(environment)?.tasks.iter().find(|t| t.id == id)
    }

    pub fn total(&self) -> usize {
        self.by_environment.values().map(|e| e.tasks.len()).sum()
    }
}

/// What the page asked a server to do, for the answer to name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskAction {
    /// Carries the request number of its [`super::Command::SaveScheduledTask`].
    Save(u64),
    Toggle,
    RunNow,
    Delete,
}

impl TaskAction {
    /// The heading of the failure notice (T3's toast titles).
    pub fn failure_title(self) -> &'static str {
        match self {
            Self::Save(_) => "Could not save scheduled task",
            _ => "Could not update scheduled task",
        }
    }
}

// --- how a task reads ------------------------------------------------------------------------

/// `weekdayShortLabel`, 0 = Sunday.
pub fn weekday_short(day: u8) -> &'static str {
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
        .get(day as usize)
        .copied()
        .unwrap_or("?")
}

/// `scheduleLabel`: "Every 15 min", "Weekdays at 09:00 Europe/Berlin", "Once, Jan 2, 09:00".
pub fn schedule_label(schedule: &TaskSchedule, time_zone: Option<&str>) -> String {
    match schedule {
        TaskSchedule::Webhook => "On webhook".into(),
        TaskSchedule::Once { run_at } => format!(
            "Once, {}",
            run_at.with_timezone(&Local).format("%b %-d, %H:%M")
        ),
        TaskSchedule::Interval { every_ms } => {
            if every_ms % 60_000 == 0 {
                format!("Every {} min", every_ms / 60_000)
            } else {
                format!("Every {} sec", (*every_ms as f64 / 1000.0).round() as u64)
            }
        }
        TaskSchedule::FixedTime {
            time_of_day,
            weekdays,
        } => {
            let mut days: Vec<u8> = weekdays.iter().copied().filter(|d| *d <= 6).collect();
            days.sort_unstable();
            days.dedup();
            let time = match parse_time(time_of_day) {
                Some((h, m)) => format!("{h:02}:{m:02}"),
                None => time_of_day.clone(),
            };
            let zone = time_zone.map(|z| format!(" {z}")).unwrap_or_default();
            if days.is_empty() || days.len() == 7 {
                format!("Daily at {time}{zone}")
            } else if days == [1, 2, 3, 4, 5] {
                format!("Weekdays at {time}{zone}")
            } else {
                let names: Vec<_> = days.iter().map(|d| weekday_short(*d)).collect();
                format!("{} at {time}{zone}", names.join(", "))
            }
        }
    }
}

/// `ScheduledRelativeLabel`: how far off `at` is.
pub fn relative_label(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (at - now).num_seconds();
    if seconds < 60 {
        return "in under a minute".into();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("in {minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("in {hours}h");
    }
    format!("in {}d", hours / 24)
}

/// The row's second line: the schedule, then where the task stands.
pub fn status_line(task: &ScheduledTask, time_zone: Option<&str>, now: DateTime<Utc>) -> String {
    let schedule = schedule_label(&task.schedule, time_zone);
    let standing = if let Some(reason) = &task.blocked_by_policy {
        reason.clone()
    } else if !task.enabled {
        "Paused".into()
    } else if task.is_webhook() {
        "Listening".into()
    } else if let Some(next) = task.next_run_at {
        format!("Next run {}", relative_label(next, now))
    } else {
        "Not scheduled".into()
    };
    format!("{schedule} · {standing}")
}

// --- the form --------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleKind {
    Fixed,
    Interval,
    Once,
}

impl ScheduleKind {
    pub const ALL: [ScheduleKind; 3] = [Self::Fixed, Self::Interval, Self::Once];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fixed => "Daily",
            Self::Interval => "Interval",
            Self::Once => "Once",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceKind {
    Root,
    Worktree,
    Existing,
}

impl WorkspaceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Root => "Use the project checkout",
            Self::Worktree => "Create a new worktree",
            Self::Existing => "Use a specific checkout",
        }
    }
}

/// The form's fields, as text where the user types.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskDraft {
    /// The task being edited: its environment and id.
    pub editing: Option<(EnvironmentId, String)>,
    pub environment_id: EnvironmentId,
    pub title: String,
    pub prompt: String,
    pub enabled: bool,
    pub kind: ScheduleKind,
    pub interval_minutes: String,
    pub time_of_day: String,
    /// Sunday first. All seven (or none) means every day.
    pub weekdays: [bool; 7],
    /// The local date and time, `2026-01-31 15:00`.
    pub once_at: String,
    pub project_id: Option<ProjectId>,
    pub workspace: WorkspaceKind,
    pub base_ref: String,
    pub checkout_path: String,
    pub thread_mode: ThreadMode,
    /// The thread an edit started with, sent back so a save never unbinds it by accident.
    pub saved_thread_id: Option<ThreadId>,
    pub model: Option<ModelSelection>,
    /// What the task stored for its model and modes, sent back while the model is unchanged.
    pub kept: Option<KeptSettings>,
    /// A webhook task's own trigger, which the form cannot edit and so sends back as stored.
    pub webhook: bool,
    /// The task being edited was saved as a one-time one, so its server takes them.
    pub was_once: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct KeptSettings {
    pub model: ModelSelection,
    pub model_wire: Value,
    pub runtime_mode: String,
    pub interaction_mode: String,
}

impl TaskDraft {
    /// An empty form for a new task on `environment_id`.
    pub fn new(environment_id: EnvironmentId, now: DateTime<Utc>) -> Self {
        let soon = (now.with_timezone(&Local) + chrono::Duration::hours(1))
            .with_minute(0)
            .unwrap_or_else(|| now.with_timezone(&Local));
        TaskDraft {
            editing: None,
            environment_id,
            title: String::new(),
            prompt: String::new(),
            enabled: true,
            kind: ScheduleKind::Fixed,
            interval_minutes: "15".into(),
            time_of_day: "09:00".into(),
            weekdays: [true; 7],
            once_at: soon.format("%Y-%m-%d %H:%M").to_string(),
            project_id: None,
            workspace: WorkspaceKind::Root,
            base_ref: String::new(),
            checkout_path: String::new(),
            thread_mode: ThreadMode::NewThread,
            saved_thread_id: None,
            model: None,
            kept: None,
            webhook: false,
            was_once: false,
        }
    }

    /// The form opened on an existing task (`taskToDraft`).
    pub fn edit(environment_id: EnvironmentId, task: &ScheduledTask) -> Self {
        let mut draft = TaskDraft::new(
            environment_id.clone(),
            task.next_run_at.unwrap_or_else(Utc::now),
        );
        draft.editing = Some((environment_id, task.id.clone()));
        draft.title = task.title.clone();
        draft.prompt = task.prompt.clone();
        draft.enabled = task.enabled;
        draft.project_id = Some(task.project_id.clone());
        draft.thread_mode = task.thread_mode;
        draft.saved_thread_id = task.thread_id.clone();
        draft.model = Some(task.model.clone());
        draft.kept = Some(KeptSettings {
            model: task.model.clone(),
            model_wire: task.model_wire.clone(),
            runtime_mode: task.runtime_mode.clone(),
            interaction_mode: task.interaction_mode.clone(),
        });
        match &task.workspace {
            TaskWorkspace::Root => draft.workspace = WorkspaceKind::Root,
            TaskWorkspace::Worktree { base_ref } => {
                draft.workspace = WorkspaceKind::Worktree;
                draft.base_ref = base_ref.clone();
            }
            TaskWorkspace::Existing { path } => {
                draft.workspace = WorkspaceKind::Existing;
                draft.checkout_path = path.clone();
            }
        }
        match &task.schedule {
            TaskSchedule::Interval { every_ms } => {
                draft.kind = ScheduleKind::Interval;
                draft.interval_minutes = format!("{}", (*every_ms as f64 / 60_000.0).max(1.0));
                if draft.interval_minutes.ends_with(".0") {
                    draft
                        .interval_minutes
                        .truncate(draft.interval_minutes.len() - 2);
                }
            }
            TaskSchedule::FixedTime {
                time_of_day,
                weekdays,
            } => {
                draft.kind = ScheduleKind::Fixed;
                // A time field shows nothing for an unpadded hour such as 9:05.
                draft.time_of_day = match parse_time(time_of_day) {
                    Some((h, m)) => format!("{h:02}:{m:02}"),
                    None => time_of_day.clone(),
                };
                draft.weekdays = [false; 7];
                if weekdays.is_empty() {
                    draft.weekdays = [true; 7];
                }
                for day in weekdays.iter().filter(|d| **d <= 6) {
                    draft.weekdays[*day as usize] = true;
                }
            }
            TaskSchedule::Once { run_at } => {
                draft.kind = ScheduleKind::Once;
                draft.was_once = true;
                draft.once_at = run_at
                    .with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string();
            }
            TaskSchedule::Webhook => draft.webhook = true,
        }
        draft
    }

    /// Sets a new task to run on another environment. What was written and when it runs stay;
    /// what belongs to the old environment goes back to the new one's defaults.
    pub fn move_to(&mut self, environment: EnvironmentId) {
        if self.editing.is_some() || self.environment_id == environment {
            return;
        }
        self.environment_id = environment;
        self.project_id = None;
        self.model = None;
        self.base_ref.clear();
        self.checkout_path.clear();
        self.thread_mode = ThreadMode::NewThread;
        self.saved_thread_id = None;
    }

    /// Toggles a day, Sunday = 0.
    pub fn toggle_weekday(&mut self, day: usize) {
        if let Some(slot) = self.weekdays.get_mut(day) {
            *slot = !*slot;
        }
    }

    /// The model, with the stored selection (and its options) when the pick did not change.
    fn model_wire(&self) -> Option<Value> {
        let model = self.model.as_ref()?;
        if let Some(kept) = &self.kept
            && &kept.model == model
        {
            return Some(kept.model_wire.clone());
        }
        let mut wire = json!({"instanceId": model.instance_id, "model": model.model});
        if !model.options.is_empty() {
            wire["options"] = options_json(&model.options);
        }
        Some(wire)
    }

    fn workspace_wire(&self) -> Result<Value, String> {
        Ok(match self.workspace {
            WorkspaceKind::Root => json!({"type": "root"}),
            WorkspaceKind::Worktree => {
                let base = self.base_ref.trim();
                if base.is_empty() {
                    return Err("Enter the branch the worktree starts from.".into());
                }
                json!({"type": "worktree", "baseRef": base})
            }
            WorkspaceKind::Existing => {
                let path = self.checkout_path.trim();
                if path.is_empty() {
                    return Err("Enter the path of the checkout to run in.".into());
                }
                json!({"type": "existing_worktree", "worktreePath": path})
            }
        })
    }

    /// The `scheduledTasks.upsert` input, or what to tell the user is wrong.
    pub fn to_upsert(&self, now: DateTime<Utc>) -> Result<Value, String> {
        self.to_upsert_in(now, &Local)
    }

    pub fn to_upsert_in<Tz: TimeZone>(
        &self,
        now: DateTime<Utc>,
        zone: &Tz,
    ) -> Result<Value, String> {
        let (title, prompt) = (self.title.trim(), self.prompt.trim());
        let (Some(project), Some(model)) = (&self.project_id, self.model_wire()) else {
            return Err("Add a title, prompt, project, and model.".into());
        };
        if title.is_empty() || prompt.is_empty() {
            return Err("Add a title, prompt, project, and model.".into());
        }
        if self.webhook {
            return Err("Webhook tasks are edited from the web app.".into());
        }
        let schedule = match self.kind {
            ScheduleKind::Interval => {
                let minutes: f64 = self
                    .interval_minutes
                    .trim()
                    .parse()
                    .map_err(|_| "Enter an interval of at least one minute.".to_owned())?;
                let every_ms = (minutes * 60_000.0).round();
                if !every_ms.is_finite() || every_ms < 60_000.0 {
                    return Err("Enter an interval of at least one minute.".into());
                }
                json!({"type": "interval", "everyMs": every_ms as u64})
            }
            ScheduleKind::Fixed => {
                let Some((hour, minute)) = parse_time(self.time_of_day.trim()) else {
                    return Err("Pick a time.".into());
                };
                let every_day =
                    self.weekdays.iter().all(|d| *d) || self.weekdays.iter().all(|d| !*d);
                let time = format!("{hour:02}:{minute:02}");
                if every_day {
                    json!({"type": "fixed_time", "timeOfDay": time})
                } else {
                    let days: Vec<usize> = (0..7).filter(|d| self.weekdays[*d]).collect();
                    json!({"type": "fixed_time", "timeOfDay": time, "weekdays": days})
                }
            }
            ScheduleKind::Once => {
                let at = parse_local(self.once_at.trim(), zone)?;
                if at <= now {
                    return Err("The run time has passed. Pick a time in the future.".into());
                }
                json!({"type": "once", "runAt": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)})
            }
        };
        let (runtime_mode, interaction_mode) = match &self.kept {
            Some(kept) => (kept.runtime_mode.clone(), kept.interaction_mode.clone()),
            None => ("full-access".into(), "default".into()),
        };
        let mut input = json!({
            "title": title,
            "prompt": prompt,
            "enabled": self.enabled,
            "schedule": schedule,
            "projectId": project.as_str(),
            "threadMode": self.thread_mode.wire(),
            "workspaceStrategy": self.workspace_wire()?,
            "modelSelection": model,
            "runtimeMode": runtime_mode,
            "interactionMode": interaction_mode,
        });
        if let Some((_, id)) = &self.editing {
            input["id"] = json!(id);
            // An edit based on an earlier read must not bring a deleted task back.
            input["requireExisting"] = json!(true);
        }
        if self.thread_mode != ThreadMode::NewThread
            && let Some(thread) = &self.saved_thread_id
        {
            input["threadId"] = json!(thread.as_str());
        }
        Ok(input)
    }
}

/// `HH:MM` with an optionally unpadded hour.
pub fn parse_time(text: &str) -> Option<(u32, u32)> {
    let (hour, minute) = text.split_once(':')?;
    if !(1..=2).contains(&hour.len()) || minute.len() != 2 {
        return None;
    }
    let (hour, minute) = (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?);
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// A local `YYYY-MM-DD HH:MM`, as an instant. A time the clocks skip is refused, as T3's form
/// refuses one that "does not exist in your time zone".
fn parse_local<Tz: TimeZone>(text: &str, zone: &Tz) -> Result<DateTime<Utc>, String> {
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
        .map_err(|_| "Pick a date and time, like 2026-01-31 15:00.".to_owned())?;
    match zone.from_local_datetime(&naive).earliest() {
        Some(at) if at.naive_local() == naive => Ok(at.with_timezone(&Utc)),
        _ => Err("That time does not exist in your time zone.".into()),
    }
}

fn options_json(options: &[(String, OptionValue)]) -> Value {
    super::prefs::options_json(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn task(schedule: TaskSchedule) -> ScheduledTask {
        ScheduledTask {
            id: "scheduled-task:a".into(),
            title: "Check inbox".into(),
            prompt: "Look at the inbox.".into(),
            enabled: true,
            schedule,
            project_id: ProjectId::new("project-1"),
            thread_id: None,
            thread_mode: ThreadMode::NewThread,
            workspace: TaskWorkspace::Root,
            model: ModelSelection::new(super::super::ProviderKind::ClaudeAgent, "haiku"),
            model_wire: json!({"instanceId": "claudeAgent", "model": "haiku", "options": [{"id": "effort", "value": "high"}]}),
            runtime_mode: "auto".into(),
            interaction_mode: "plan".into(),
            last_run: LastRun::Never,
            last_run_error: None,
            next_run_at: None,
            last_run_at: None,
            run_count: 0,
            blocked_by_policy: None,
        }
    }

    #[test]
    fn schedules_read_as_t3_words_them() {
        let label = |s: TaskSchedule| schedule_label(&s, Some("Europe/Berlin"));
        assert_eq!(
            label(TaskSchedule::Interval { every_ms: 900_000 }),
            "Every 15 min"
        );
        assert_eq!(
            label(TaskSchedule::Interval { every_ms: 30_000 }),
            "Every 30 sec"
        );
        let fixed = |days: Vec<u8>| TaskSchedule::FixedTime {
            time_of_day: "9:05".into(),
            weekdays: days,
        };
        assert_eq!(label(fixed(vec![])), "Daily at 09:05 Europe/Berlin");
        assert_eq!(
            label(fixed(vec![0, 1, 2, 3, 4, 5, 6])),
            "Daily at 09:05 Europe/Berlin"
        );
        assert_eq!(
            label(fixed(vec![5, 4, 3, 2, 1])),
            "Weekdays at 09:05 Europe/Berlin"
        );
        assert_eq!(label(fixed(vec![3, 1])), "Mon, Wed at 09:05 Europe/Berlin");
        assert_eq!(label(TaskSchedule::Webhook), "On webhook");
        assert_eq!(schedule_label(&fixed(vec![]), None), "Daily at 09:05");
    }

    #[test]
    fn relative_times_use_the_largest_unit_that_fits() {
        let now = at("2030-01-01T10:00:00Z");
        assert_eq!(
            relative_label(at("2030-01-01T10:00:59Z"), now),
            "in under a minute"
        );
        assert_eq!(relative_label(at("2030-01-01T10:05:30Z"), now), "in 5m");
        assert_eq!(relative_label(at("2030-01-01T13:30:00Z"), now), "in 3h");
        assert_eq!(relative_label(at("2030-01-04T10:00:00Z"), now), "in 3d");
        assert_eq!(
            relative_label(at("2029-12-31T10:00:00Z"), now),
            "in under a minute"
        );
    }

    #[test]
    fn a_row_says_paused_listening_or_when_it_runs_next() {
        let now = at("2030-01-01T10:00:00Z");
        let mut t = task(TaskSchedule::Interval { every_ms: 900_000 });
        t.next_run_at = Some(at("2030-01-01T10:15:00Z"));
        assert_eq!(status_line(&t, None, now), "Every 15 min · Next run in 15m");
        t.enabled = false;
        assert_eq!(status_line(&t, None, now), "Every 15 min · Paused");
        t.enabled = true;
        t.next_run_at = None;
        assert_eq!(status_line(&t, None, now), "Every 15 min · Not scheduled");
        t.blocked_by_policy = Some("Webhook tasks are turned off.".into());
        assert_eq!(
            status_line(&t, None, now),
            "Every 15 min · Webhook tasks are turned off."
        );
        let hook = task(TaskSchedule::Webhook);
        assert_eq!(status_line(&hook, None, now), "On webhook · Listening");
    }

    fn filled(kind: ScheduleKind) -> TaskDraft {
        let mut draft = TaskDraft::new(EnvironmentId::new("env"), at("2030-01-01T10:00:00Z"));
        draft.title = " Check inbox ".into();
        draft.prompt = "Look.".into();
        draft.project_id = Some(ProjectId::new("project-1"));
        draft.model = Some(ModelSelection::new(
            super::super::ProviderKind::ClaudeAgent,
            "haiku",
        ));
        draft.kind = kind;
        draft
    }

    #[test]
    fn a_new_task_needs_a_title_prompt_project_and_model() {
        let now = at("2030-01-01T10:00:00Z");
        let mut draft = filled(ScheduleKind::Fixed);
        draft.title = "  ".into();
        assert_eq!(
            draft.to_upsert(now),
            Err("Add a title, prompt, project, and model.".into())
        );
        let mut draft = filled(ScheduleKind::Fixed);
        draft.model = None;
        assert!(draft.to_upsert(now).is_err());
    }

    #[test]
    fn a_daily_task_leaves_weekdays_out_and_a_weekly_one_lists_them() {
        let now = at("2030-01-01T10:00:00Z");
        let input = filled(ScheduleKind::Fixed).to_upsert(now).unwrap();
        assert_eq!(
            input["schedule"],
            json!({"type": "fixed_time", "timeOfDay": "09:00"})
        );
        assert_eq!(input["title"], "Check inbox");
        assert_eq!(input["threadMode"], "new_thread");
        assert_eq!(input["runtimeMode"], "full-access");
        assert_eq!(
            input["modelSelection"],
            json!({"instanceId": "claudeAgent", "model": "haiku"})
        );
        assert!(input.get("id").is_none());

        let mut weekly = filled(ScheduleKind::Fixed);
        weekly.time_of_day = "7:30".into();
        weekly.weekdays = [false, true, false, true, false, false, false];
        let input = weekly.to_upsert(now).unwrap();
        assert_eq!(
            input["schedule"],
            json!({"type": "fixed_time", "timeOfDay": "07:30", "weekdays": [1, 3]})
        );
        weekly.time_of_day = "25:00".into();
        assert_eq!(weekly.to_upsert(now), Err("Pick a time.".into()));
    }

    #[test]
    fn an_interval_is_whole_minutes_of_at_least_one() {
        let now = at("2030-01-01T10:00:00Z");
        let mut draft = filled(ScheduleKind::Interval);
        draft.interval_minutes = "2.5".into();
        assert_eq!(
            draft.to_upsert(now).unwrap()["schedule"],
            json!({"type": "interval", "everyMs": 150000})
        );
        for bad in ["0.5", "abc", ""] {
            draft.interval_minutes = bad.into();
            assert_eq!(
                draft.to_upsert(now),
                Err("Enter an interval of at least one minute.".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_one_time_task_is_read_in_the_local_zone_and_must_be_ahead() {
        let now = at("2030-01-01T10:00:00Z");
        let plus_two = FixedOffset::east_opt(2 * 3600).unwrap();
        let mut draft = filled(ScheduleKind::Once);
        draft.once_at = "2030-01-01 15:00".into();
        assert_eq!(
            draft.to_upsert_in(now, &plus_two).unwrap()["schedule"],
            json!({"type": "once", "runAt": "2030-01-01T13:00:00.000Z"})
        );
        draft.once_at = "2030-01-01 11:00".into();
        assert_eq!(
            draft.to_upsert_in(now, &plus_two),
            Err("The run time has passed. Pick a time in the future.".into())
        );
        draft.once_at = "tomorrow".into();
        assert!(
            draft
                .to_upsert_in(now, &plus_two)
                .unwrap_err()
                .starts_with("Pick a date and time")
        );
    }

    #[test]
    fn a_worktree_needs_its_base_and_a_checkout_its_path() {
        let now = at("2030-01-01T10:00:00Z");
        let mut draft = filled(ScheduleKind::Fixed);
        draft.workspace = WorkspaceKind::Worktree;
        assert_eq!(
            draft.to_upsert(now),
            Err("Enter the branch the worktree starts from.".into())
        );
        draft.base_ref = "main".into();
        assert_eq!(
            draft.to_upsert(now).unwrap()["workspaceStrategy"],
            json!({"type": "worktree", "baseRef": "main"})
        );
        draft.workspace = WorkspaceKind::Existing;
        assert_eq!(
            draft.to_upsert(now),
            Err("Enter the path of the checkout to run in.".into())
        );
        draft.checkout_path = "/work/tree".into();
        assert_eq!(
            draft.to_upsert(now).unwrap()["workspaceStrategy"],
            json!({"type": "existing_worktree", "worktreePath": "/work/tree"})
        );
    }

    #[test]
    fn an_edit_keeps_the_stored_model_modes_and_thread_and_refuses_a_deleted_task() {
        let now = at("2030-01-01T10:00:00Z");
        let mut stored = task(TaskSchedule::Interval { every_ms: 900_000 });
        stored.thread_mode = ThreadMode::Continue;
        stored.thread_id = Some(ThreadId::new("thread-9"));
        let mut draft = TaskDraft::edit(EnvironmentId::new("env"), &stored);
        assert_eq!(draft.interval_minutes, "15");
        draft.title = "Renamed".into();
        let input = draft.to_upsert(now).unwrap();
        assert_eq!(input["id"], "scheduled-task:a");
        assert_eq!(input["requireExisting"], true);
        assert_eq!(input["threadId"], "thread-9");
        assert_eq!(input["modelSelection"], stored.model_wire, "options kept");
        assert_eq!(input["runtimeMode"], "auto");
        assert_eq!(input["interactionMode"], "plan");

        // Another model replaces the stored selection; a new thread each run drops the thread.
        draft.model = Some(ModelSelection::new(
            super::super::ProviderKind::ClaudeAgent,
            "opus",
        ));
        draft.thread_mode = ThreadMode::NewThread;
        let input = draft.to_upsert(now).unwrap();
        assert_eq!(
            input["modelSelection"],
            json!({"instanceId": "claudeAgent", "model": "opus"})
        );
        assert!(input.get("threadId").is_none());
    }

    #[test]
    fn editing_shows_an_unpadded_time_padded_and_a_stored_week_as_toggles() {
        let stored = task(TaskSchedule::FixedTime {
            time_of_day: "9:05".into(),
            weekdays: vec![1, 3],
        });
        let draft = TaskDraft::edit(EnvironmentId::new("env"), &stored);
        assert_eq!(draft.time_of_day, "09:05");
        assert_eq!(
            draft.weekdays,
            [false, true, false, true, false, false, false]
        );
        let every_day = TaskDraft::edit(
            EnvironmentId::new("env"),
            &task(TaskSchedule::FixedTime {
                time_of_day: "09:00".into(),
                weekdays: vec![],
            }),
        );
        assert_eq!(every_day.weekdays, [true; 7]);
    }
}
