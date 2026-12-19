//! Tasks and subagents: the threads other agents drive.
//!
//! T3 keeps them out of thread lists. A subagent (a `delegate_task` child or one a provider
//! spawned itself) has `lineage.relationshipToParent == "subagent"`; side chats and workflow
//! steps are marked in the same `lineage`; a task a linked environment delegated here carries
//! `delegatedFrom`. All of them show inside their parent's view instead (`isListedThreadLineage`,
//! `isShownUnderParent`; see `fa800c2:docs/reference/orchestration.md` §1.4a).
//!
//! The parent's own projection lists them as `subagents` rows: one per delegated task or native
//! subagent, with its status, model and (for most) the child thread. Children the projection has
//! not told us about yet still show, built from their shell.

use std::collections::HashSet;

use chrono::{DateTime, Utc};

use super::{
    AppState, Environment, ProviderKind, SessionStatus, ThreadId, ThreadShell, ThreadStatus,
};

#[cfg(test)]
mod tests;

/// How far along a task is. `Waiting` is a task that needs the user (an approval or question).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Working,
    Waiting,
    Done,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::Waiting => "Waiting",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Working | Self::Waiting)
    }
}

/// A task a linked environment runs for us (`remoteChild`): its thread is not in this
/// environment, so it cannot be opened here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTask {
    pub environment_id: String,
    pub thread_id: String,
    pub label: Option<String>,
}

/// What a task's detail view shows beyond its row: the full prompt and what it reported
/// (`OrchestrationV2Subagent.prompt` / `progress` / `result`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskDetail {
    pub prompt: String,
    pub progress: Option<String>,
    pub result: Option<String>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// One entry of a thread's Tasks list.
#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    /// The subagent row's id (a node id), or the child thread's id for a row built from a shell.
    pub id: String,
    pub title: String,
    /// The thread the task runs in, when it has one here (what clicking the row opens).
    pub child: Option<ThreadId>,
    pub provider: Option<ProviderKind>,
    pub model: Option<String>,
    pub status: TaskStatus,
    /// Started by the provider itself (Claude's Task tool, say) rather than by `delegate_task`.
    pub native: bool,
    /// The machine it runs on; filled in by [`AppState::tasks`].
    pub machine: Option<String>,
    /// A later task on the same thread as an earlier one: the parent sent to its finished child
    /// again, which T3 records as a fresh task (`recordSubagentFollowup`,
    /// `RemoteDelegation.followUp`). Filled in by [`AppState::tasks`].
    pub follow_up: bool,
    pub remote: Option<RemoteTask>,
    pub started_at: Option<DateTime<Utc>>,
    /// The result, or how far it got.
    pub summary: Option<String>,
    /// What the projection's subagent row says, when the task came from one.
    pub detail: Option<TaskDetail>,
}

impl TaskStatus {
    /// The status of a task built from its child's shell, whose thread status is `status`.
    fn of_shell(shell: &ThreadShell, status: ThreadStatus) -> Self {
        match status {
            ThreadStatus::Running => Self::Working,
            ThreadStatus::Waiting => Self::Waiting,
            ThreadStatus::Error => Self::Failed,
            // Stopped by hand (or a restart): not going, and not finished either.
            ThreadStatus::Idle
                if matches!(
                    shell.session,
                    Some(SessionStatus::Interrupted | SessionStatus::Stopped)
                ) =>
            {
                Self::Cancelled
            }
            ThreadStatus::Idle if shell.activity.run_completed_at.is_some() => Self::Done,
            ThreadStatus::Idle => Self::Working,
        }
    }
}

/// How many tasks a thread has, and how many of them are still going.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskCounts {
    pub total: usize,
    pub active: usize,
}

impl Task {
    fn from_shell(shell: &ThreadShell, status: ThreadStatus) -> Self {
        Self {
            id: shell.id.as_str().to_owned(),
            title: shell.title.clone(),
            child: Some(shell.id.clone()),
            provider: Some(shell.model.provider),
            model: Some(shell.model.model.clone()),
            status: TaskStatus::of_shell(shell, status),
            native: false,
            machine: None,
            follow_up: false,
            remote: None,
            started_at: Some(shell.created_at),
            summary: None,
            detail: None,
        }
    }
}

/// The thread a task works in, here or on another machine.
fn task_thread(task: &Task) -> Option<(&str, &str)> {
    match (&task.child, &task.remote) {
        (Some(child), _) => Some(("", child.as_str())),
        (None, Some(remote)) => Some((&remote.environment_id, &remote.thread_id)),
        (None, None) => None,
    }
}

/// Marks every task but the first (earliest started) on each thread as a follow-up.
fn mark_follow_ups(tasks: &mut [Task]) {
    let earlier = |a: &Task, b: &Task| (a.started_at, &a.id) < (b.started_at, &b.id);
    let follow_ups: Vec<bool> = tasks
        .iter()
        .map(|task| {
            task_thread(task).is_some_and(|thread| {
                tasks
                    .iter()
                    .any(|other| task_thread(other) == Some(thread) && earlier(other, task))
            })
        })
        .collect();
    for (task, follow_up) in tasks.iter_mut().zip(follow_ups) {
        task.follow_up = follow_up;
    }
}

impl AppState {
    /// Parents with task work that can proceed without a known request for the user.
    pub(super) fn working_task_parents(&self) -> HashSet<&ThreadId> {
        let mut parents: HashSet<_> = self
            .threads
            .values()
            .filter(|thread| thread.activity.running_subagent_count.unwrap_or(0) > 0)
            .map(|thread| &thread.id)
            .collect();
        let mut waiting = HashSet::new();
        let selected = self.selected();
        for child in self.threads.values() {
            if let Some(parent) = self.task_parent(&child.id)
                && selected != Some(&parent.id)
                && !child.archived
                && !self.is_linked(&child.id)
                && let Some(status) = self.thread_status(&child.id)
            {
                match TaskStatus::of_shell(child, status) {
                    TaskStatus::Waiting => {
                        waiting.insert(&parent.id);
                    }
                    TaskStatus::Working if parent.activity.running_subagent_count.is_none() => {
                        parents.insert(&parent.id);
                    }
                    _ => {}
                }
            }
        }
        // Only the selected thread's projection is subscribed. The other cached task rows can
        // be stale, so they cannot keep a parent in Working.
        if let Some(parent) = self.selected_thread() {
            let projected = self
                .tasks
                .get(&parent.id)
                .into_iter()
                .flatten()
                .map(|task| task.status);
            let shells = self
                .shell_tasks(&parent.id)
                .filter(|(child, _)| !child.archived)
                .map(|(child, status)| TaskStatus::of_shell(child, status));
            for status in projected.chain(shells) {
                match status {
                    TaskStatus::Waiting => {
                        waiting.insert(&parent.id);
                    }
                    TaskStatus::Working if parent.activity.running_subagent_count.is_none() => {
                        parents.insert(&parent.id);
                    }
                    _ => {}
                }
            }
        }
        parents.retain(|parent| !waiting.contains(parent));
        parents
    }

    /// Replaces the subagent rows the thread's projection lists.
    pub(super) fn set_tasks(&mut self, thread: ThreadId, tasks: Vec<Task>) {
        if tasks.is_empty() {
            self.tasks.remove(&thread);
        } else {
            self.tasks.insert(thread, tasks);
        }
    }

    /// The tasks and subagents `parent` started: working ones first, then the newest.
    pub fn tasks(&self, parent: &ThreadId) -> Vec<Task> {
        let mut tasks = self.tasks.get(parent).cloned().unwrap_or_default();
        let from_shells: Vec<Task> = self
            .shell_tasks(parent)
            .map(|(shell, status)| Task::from_shell(shell, status))
            .collect();
        tasks.extend(from_shells);
        for task in &mut tasks {
            task.machine = self.task_machine(task);
        }
        mark_follow_ups(&mut tasks);
        tasks.sort_by(|a, b| {
            b.status
                .is_active()
                .cmp(&a.status.is_active())
                .then(b.started_at.cmp(&a.started_at))
                .then(a.id.cmp(&b.id))
        });
        tasks
    }

    /// How many tasks of `parent` are still going (the Tasks tab's badge).
    pub fn active_task_count(&self, parent: &ThreadId) -> usize {
        self.task_counts(parent).active
    }

    /// What [`Self::tasks`] counts, without building the list (the UI reads it every frame).
    pub fn task_counts(&self, parent: &ThreadId) -> TaskCounts {
        let rows = self.tasks.get(parent).map_or(&[][..], Vec::as_slice);
        let from_shells = self
            .shell_tasks(parent)
            .map(|(shell, status)| TaskStatus::of_shell(shell, status));
        rows.iter().map(|task| task.status).chain(from_shells).fold(
            TaskCounts::default(),
            |counts, status| TaskCounts {
                total: counts.total + 1,
                active: counts.active + usize::from(status.is_active()),
            },
        )
    }

    /// The children of `parent` its projection does not list (yet), with their thread status:
    /// its subagents, and the threads it delegated to a linked environment.
    fn shell_tasks<'a>(
        &'a self,
        parent: &'a ThreadId,
    ) -> impl Iterator<Item = (&'a ThreadShell, ThreadStatus)> + 'a {
        let rows = self.tasks.get(parent).map_or(&[][..], Vec::as_slice);
        let parent_env = self.environment_of(parent);
        self.threads
            .values()
            .filter(move |thread| {
                let lineage = &thread.lineage;
                (lineage.subagent && lineage.parent.as_ref() == Some(parent))
                    || lineage.delegated_from.as_ref().is_some_and(|from| {
                        &from.thread_id == parent
                            && parent_env.is_some_and(|env| env.id == from.environment_id)
                    })
            })
            // A projection row for the child wins.
            .filter(move |thread| !rows.iter().any(|t| t.child.as_ref() == Some(&thread.id)))
            // A read of a task on another machine is that task's row already.
            .filter(|thread| !self.is_linked(&thread.id))
            .map(|thread| {
                let status = self.thread_status(&thread.id).unwrap_or(ThreadStatus::Idle);
                (thread, status)
            })
    }

    pub(super) fn environment_of(&self, thread: &ThreadId) -> Option<&Environment> {
        let project = self.project(&self.threads.get(thread)?.project_id)?;
        self.environments
            .iter()
            .find(|env| env.id == project.environment_id)
    }

    fn task_machine(&self, task: &Task) -> Option<String> {
        if let Some(remote) = &task.remote {
            return remote.label.clone().or_else(|| {
                self.environments
                    .iter()
                    .find(|env| env.id.as_str() == remote.environment_id)
                    .map(|env| env.label.clone())
            });
        }
        task.child
            .as_ref()
            .and_then(|child| self.environment_of(child))
            .map(|env| env.label.clone())
    }

    /// The thread that started this one, when this is a task or subagent and the parent is
    /// known: where the way back leads.
    pub fn task_parent(&self, id: &ThreadId) -> Option<&ThreadShell> {
        let lineage = &self.threads.get(id)?.lineage;
        if lineage.subagent {
            return self.threads.get(lineage.parent.as_ref()?);
        }
        let from = lineage.delegated_from.as_ref()?;
        self.threads.get(&from.thread_id).filter(|parent| {
            self.environment_of(&parent.id)
                .is_some_and(|e| e.id == from.environment_id)
        })
    }

    /// Whether the thread has its own row in thread lists. Subagents, side chats and workflow
    /// steps never do; a task delegated from a linked environment is listed under its parent
    /// when this client has the parent, and keeps its own row otherwise, so its work is never
    /// out of reach (`isShownUnderParent`).
    pub fn is_listed(&self, thread: &ThreadShell) -> bool {
        if !thread.lineage.is_listed() {
            return false;
        }
        thread.lineage.delegated_from.is_none()
            || self
                .task_parent(&thread.id)
                .is_none_or(|parent| parent.archived)
    }

    /// The listed thread that represents `id` in the sidebar: the thread itself, or the nearest
    /// ancestor that has a row. A broken chain (missing parent, cycle) resolves to `id`.
    pub fn listed_ancestor(&self, id: &ThreadId) -> ThreadId {
        let mut seen = HashSet::new();
        let mut current = id.clone();
        loop {
            let Some(thread) = self.threads.get(&current) else {
                return id.clone();
            };
            if self.is_listed(thread) {
                return current;
            }
            let parent = thread
                .lineage
                .parent
                .clone()
                .or_else(|| self.task_parent(&current).map(|p| p.id.clone()));
            match parent {
                Some(parent) if seen.insert(current.clone()) => current = parent,
                _ => return id.clone(),
            }
        }
    }
}

// ---- a task's detail ---------------------------------------------------------------------------
//
// A native subagent (Claude's Task tool) has no thread to open: T3 shows it as a card in the
// transcript and, on hover, a small card of its title, model, status, how long it has run and a
// preview of what it last said (`SubagentTimelineTooltip`, `SubagentTooltipContent`). The Tasks
// view's detail pane is that card, with the prompt and what it reported in full.

/// T3's `formatSubagentDisplayTitle`: drops a `Subagent:` prefix and reads a `/root/…/name_here`
/// path as "Name Here".
pub fn display_title(title: &str) -> String {
    let stripped = {
        let lower = title.to_ascii_lowercase();
        match lower.strip_prefix("subagent:") {
            Some(_) => title["subagent:".len()..].trim_start(),
            None => title,
        }
    };
    let Some(rest) = stripped.strip_prefix("/root/") else {
        return stripped.to_owned();
    };
    let name = rest.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let words: Vec<String> = name
        .split(|c: char| c == '_' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        })
        .collect();
    if words.is_empty() {
        stripped.to_owned()
    } else {
        words.join(" ")
    }
}

/// T3's `subagentDetailPreview`: one line of what the task said, at most 280 characters. A task
/// still going shows its progress, a finished one its result; either stands in for the other.
pub fn detail_preview(
    status: TaskStatus,
    result: Option<&str>,
    progress: Option<&str>,
) -> Option<String> {
    let finished = !status.is_active();
    let (preferred, fallback) = if finished {
        (result, progress)
    } else {
        (progress, result)
    };
    let detail = [preferred, fallback]
        .into_iter()
        .flatten()
        .map(str::trim_start)
        .find(|text| !text.is_empty())?;
    let compact = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    if compact.chars().count() <= 280 {
        return Some(compact);
    }
    let cut: String = compact.chars().take(280).collect();
    Some(format!("{}…", cut.trim_end()))
}

/// The line a follow-up row shows: that it is one, and the first line of what was sent.
pub fn follow_up_label(task: &Task) -> Option<String> {
    if !task.follow_up {
        return None;
    }
    let sent = task
        .detail
        .as_ref()
        .and_then(|d| d.prompt.trim().lines().next())
        .map(str::trim)
        .filter(|line| !line.is_empty());
    Some(match sent {
        Some(line) => format!("Follow-up: {line}"),
        None => "Follow-up".to_owned(),
    })
}

/// How long a task ran, or has been running: "45s", "3m 12s", "1h 5m".
pub fn elapsed_label(task: &Task, now: DateTime<Utc>) -> Option<String> {
    let started = task.started_at?;
    let end = match task.status.is_active() {
        true => now,
        false => task
            .detail
            .as_ref()
            .and_then(|d| d.completed_at)
            .unwrap_or(now),
    };
    let seconds = (end - started).num_seconds().max(0);
    Some(match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
    })
}

impl AppState {
    /// Opens a task's detail pane in the Tasks view (a task with no thread to open).
    pub fn open_task_detail(&mut self, parent: &ThreadId, task: &str) {
        self.task_details.insert(parent.clone(), task.to_owned());
    }

    /// Back to the list.
    pub fn close_task_detail(&mut self, parent: &ThreadId) {
        self.task_details.remove(parent);
    }

    /// The task whose detail the Tasks view shows for `parent`, as it stands now.
    pub fn task_detail(&self, parent: &ThreadId) -> Option<Task> {
        let id = self.task_details.get(parent)?;
        self.tasks(parent).into_iter().find(|task| &task.id == id)
    }
}
