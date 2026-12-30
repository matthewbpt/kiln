//! Tasks and subagents: the threads other agents drive.
//!
//! T3 keeps them out of thread lists. A subagent (a `delegate_task` child or one a provider
//! spawned itself) has `lineage.relationshipToParent == "subagent"`; side chats and workflow
//! steps are marked in the same `lineage`; a task a linked environment delegated here carries
//! `delegatedFrom`. All of them show inside their parent's view instead (`isListedThreadLineage`,
//! `isShownUnderParent`; see `docs/reference/orchestration.md` §1.4a).
//!
//! The parent's own projection lists them as `subagents` rows: one per delegated task or native
//! subagent, with its status, model and (for most) the child thread. Children the projection has
//! not told us about yet still show, built from their shell.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

use super::{
    AppState, Environment, EnvironmentId, ProviderKind, SessionStatus, ThreadId, ThreadShell,
    ThreadStatus,
};

#[cfg(test)]
mod tests;

/// How far along a task is. `Waiting` is a task that needs the user (an approval or question).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Working,
    Queued,
    Starting,
    Idle,
    Reverted,
    Waiting,
    Done,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "Running",
            Self::Queued => "Queued",
            Self::Starting => "Starting",
            Self::Idle => "Idle",
            Self::Reverted => "Reverted",
            Self::Waiting => "Waiting",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Cancelled => "Stopped",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Working | Self::Waiting | Self::Starting | Self::Queued
        )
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
    /// The provider instance `model` belongs to.
    pub instance_id: Option<String>,
    pub model: Option<String>,
    /// The model's display name; filled in by [`AppState::tasks`].
    pub model_label: Option<String>,
    pub status: TaskStatus,
    /// Started by the provider itself (Claude's Task tool, say) rather than by `delegate_task`.
    pub native: bool,
    /// The machine it runs on; filled in by [`AppState::tasks`].
    pub machine: Option<String>,
    pub tree: TaskTreeInfo,
    pub depth: usize,
    pub child_count: usize,
    pub remote: Option<RemoteTask>,
    pub started_at: Option<DateTime<Utc>>,
    /// What the projection's subagent row says, when the task came from one.
    pub detail: Option<TaskDetail>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskTreeInfo {
    pub parent_node: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub rolled_back: bool,
    pub branch: Option<String>,
    pub needs_input: Option<bool>,
}

impl Task {
    pub fn status_label(&self) -> &'static str {
        match self.tree.needs_input {
            Some(true) => "Needs input",
            Some(false) => "Needs approval",
            None => self.status.label(),
        }
    }

    fn sort_time(&self) -> Option<DateTime<Utc>> {
        self.started_at
            .max(self.tree.completed_at)
            .max(self.tree.updated_at)
    }
}

impl TaskStatus {
    /// The status of a task built from its child's shell, whose thread status is `status`.
    fn of_shell(shell: &ThreadShell, status: ThreadStatus) -> Self {
        if status != ThreadStatus::Waiting
            && let Some(status) = shell.activity.subagent_status
        {
            return status;
        }
        Self::sidebar_shell_status(shell, status)
    }

    fn sidebar_shell_status(shell: &ThreadShell, status: ThreadStatus) -> Self {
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
            // A provider's own subagent never has a run, so having none does not mean it is about
            // to start. While it works, the parent's `runningSubagentCount` says so.
            ThreadStatus::Idle if shell.lineage.provider_created => Self::Idle,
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

impl TaskCounts {
    pub fn of(rows: &[Task]) -> Self {
        Self {
            total: rows.len(),
            active: rows.iter().filter(|task| task.status.is_active()).count(),
        }
    }
}

impl Task {
    fn from_shell(shell: &ThreadShell, status: ThreadStatus) -> Self {
        Self {
            id: shell.id.as_str().to_owned(),
            title: shell.title.clone(),
            child: Some(shell.id.clone()),
            provider: Some(shell.model.provider),
            instance_id: Some(shell.model.instance_id.clone()),
            model: Some(shell.model.model.clone()),
            model_label: None,
            status: TaskStatus::of_shell(shell, status),
            native: shell.lineage.provider_created,
            machine: None,
            tree: TaskTreeInfo {
                updated_at: Some(shell.updated_at),
                completed_at: (!TaskStatus::of_shell(shell, status).is_active())
                    .then_some(shell.activity.run_completed_at)
                    .flatten(),
                ..Default::default()
            },
            depth: 0,
            child_count: 0,
            remote: None,
            started_at: if TaskStatus::of_shell(shell, status).is_active() {
                shell.activity.activity_run_started_at
            } else {
                shell.activity.run_started_at.or(Some(shell.created_at))
            },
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

fn preferred_task(candidate: &Task, current: &Task) -> bool {
    let running = |task: &Task| matches!(task.status, TaskStatus::Working | TaskStatus::Waiting);
    let time = |task: &Task| task.started_at.or(task.tree.updated_at);
    if candidate.remote.is_some() {
        let rank = |task: &Task| {
            if task.status.is_active() {
                if task.status == TaskStatus::Queued {
                    1
                } else {
                    2
                }
            } else {
                0
            }
        };
        (
            rank(candidate),
            time(candidate),
            candidate.tree.updated_at,
            &candidate.id,
        ) >= (
            rank(current),
            time(current),
            current.tree.updated_at,
            &current.id,
        )
    } else {
        (running(candidate), time(candidate)) >= (running(current), time(current))
    }
}

struct TreeEntry {
    task: Task,
    parent: ThreadId,
    launcher: Option<String>,
    sort_time: Option<DateTime<Utc>>,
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
                && self.visible_task_shell(child)
                && let Some(status) = self.thread_status(&child.id)
            {
                match TaskStatus::sidebar_shell_status(child, status) {
                    TaskStatus::Waiting => {
                        waiting.insert(&parent.id);
                    }
                    status
                        if status.is_active()
                            && parent.activity.running_subagent_count.is_none() =>
                    {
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
                .filter(|task| !task.tree.rolled_back)
                .map(|task| match task.status {
                    TaskStatus::Idle => TaskStatus::Working,
                    status => status,
                });
            let shells = self
                .shell_tasks(&parent.id)
                .map(|(child, status)| TaskStatus::sidebar_shell_status(child, status));
            for status in projected.chain(shells) {
                match status {
                    TaskStatus::Waiting => {
                        waiting.insert(&parent.id);
                    }
                    status
                        if status.is_active()
                            && parent.activity.running_subagent_count.is_none() =>
                    {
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

    /// The selected projection supplies its own agents. Further descendants come from the full
    /// shell stream, so opening the tree never subscribes to another thread's projection.
    pub fn tasks(&self, parent: &ThreadId) -> Vec<Task> {
        let projected = self.tasks.get(parent).map_or(&[][..], Vec::as_slice);
        let mut latest = HashMap::new();
        let mut rolled_back = HashSet::new();
        let mut entries = Vec::new();
        for task in projected {
            if task.tree.rolled_back {
                rolled_back.extend(task_thread(task));
            } else if let Some(key) = task_thread(task) {
                let current = latest.entry(key).or_insert(task);
                if preferred_task(task, current) {
                    *current = task;
                }
            } else {
                entries.push(self.tree_entry(task.clone(), parent, None, Some(task.id.clone())));
            }
        }
        for task in latest.values() {
            if self.task_thread_hidden(task) || task.child.as_ref() == Some(parent) {
                continue;
            }
            let shell = task.child.as_ref().and_then(|id| self.threads.get(id));
            entries.push(self.tree_entry((*task).clone(), parent, shell, Some(task.id.clone())));
        }

        // Index lineage once, then walk only the selected family. A projected child can arrive
        // before its shell and still acts as a parent for any descendants already in the stream.
        let mut children_by_owner = HashMap::<_, Vec<_>>::new();
        for shell in self
            .threads
            .values()
            .filter(|shell| self.visible_task_shell(shell))
        {
            let owner = if shell.lineage.subagent {
                shell.lineage.parent.as_ref()
            } else {
                self.task_parent(&shell.id).map(|owner| &owner.id)
            };
            let Some(owner) = owner.filter(|owner| *owner != &shell.id) else {
                continue;
            };
            let key = ("", shell.id.as_str());
            let shadowed_remote = owner == parent
                && shell.lineage.delegated_from.is_some()
                && self.environment_of(&shell.id).is_some_and(|env| {
                    let key = (env.id.as_str(), shell.id.as_str());
                    latest.contains_key(&key) || rolled_back.contains(&key)
                });
            if !latest.contains_key(&key) && !rolled_back.contains(&key) && !shadowed_remote {
                children_by_owner.entry(owner).or_default().push(shell);
            }
        }
        let mut owners = vec![parent.clone()];
        owners.extend(entries.iter().filter_map(|entry| entry.task.child.clone()));
        let mut seen: HashSet<_> = owners.iter().cloned().collect();
        let mut cursor = 0;
        while let Some(owner) = owners.get(cursor).cloned() {
            for shell in children_by_owner.remove(&owner).into_iter().flatten() {
                if seen.insert(shell.id.clone()) {
                    let status = self.thread_status(&shell.id).unwrap_or(ThreadStatus::Idle);
                    entries.push(self.tree_entry(
                        Task::from_shell(shell, status),
                        &owner,
                        Some(shell),
                        shell.lineage.launcher_node.clone(),
                    ));
                    owners.push(shell.id.clone());
                }
            }
            cursor += 1;
        }
        flatten_tree(entries, parent)
    }

    fn tree_entry(
        &self,
        mut task: Task,
        owner: &ThreadId,
        shell: Option<&ThreadShell>,
        launcher: Option<String>,
    ) -> TreeEntry {
        let mut sort_time = task.sort_time();
        if let Some(shell) = shell {
            let shell_title = display_title(shell.title.trim());
            if !shell_title.is_empty() {
                task.title = shell_title;
            }
            task.provider = task.provider.or(Some(shell.model.provider));
            if task.model.is_none() {
                task.instance_id = Some(shell.model.instance_id.clone());
                task.model = Some(shell.model.model.clone());
            }
            let own_branch = self
                .threads
                .get(owner)
                .and_then(|parent| parent.branch.as_ref());
            task.tree.branch = shell
                .branch
                .clone()
                .filter(|branch| Some(branch) != own_branch);
            sort_time = sort_time
                .max(Some(shell.created_at))
                .max(Some(shell.updated_at));
            let later_run = shell
                .activity
                .run_started_at
                .max(shell.activity.run_requested_at)
                > task
                    .tree
                    .completed_at
                    .or(task.tree.updated_at)
                    .or(task.started_at);
            if !task.status.is_active()
                && (shell.activity.run_active
                    || shell.activity.subagent_status == Some(TaskStatus::Queued)
                    || later_run)
            {
                let live = Task::from_shell(shell, shell.status());
                task.status = live.status;
                task.started_at = live.started_at;
                task.tree.completed_at = live.tree.completed_at;
                if let Some(detail) = &mut task.detail {
                    detail.progress = None;
                    detail.result = None;
                }
            }
            task.tree.needs_input = shell
                .activity
                .pending_request
                .as_ref()
                .map(|request| request.is_question)
                .or(shell.has_pending_approval.then_some(false));
            if task.tree.needs_input.is_some() {
                task.status = TaskStatus::Waiting;
            } else if self.pending_send.contains(&shell.id) {
                task.status = TaskStatus::Working;
                task.started_at = None;
                task.tree.completed_at = None;
            }
            task.tree.updated_at = Some(shell.updated_at);
        }
        if task.title.trim().is_empty() {
            task.title = "Subagent".into();
        }
        task.machine = self.task_machine(&task);
        task.model_label = self.task_model_label(&task, owner);
        TreeEntry {
            task,
            parent: owner.clone(),
            launcher,
            sort_time,
        }
    }

    pub fn active_task_count(&self, parent: &ThreadId) -> usize {
        self.task_counts(parent).active
    }

    pub fn task_counts(&self, parent: &ThreadId) -> TaskCounts {
        TaskCounts::of(&self.tasks(parent))
    }

    fn visible_task_shell(&self, shell: &ThreadShell) -> bool {
        !shell.archived && !shell.lineage.side_chat && !self.is_linked(&shell.id)
    }

    fn task_thread_hidden(&self, task: &Task) -> bool {
        if let Some(id) = &task.child {
            return self.removed_task_threads.contains_key(id)
                || self
                    .threads
                    .get(id)
                    .is_some_and(|shell| !self.visible_task_shell(shell));
        }
        let Some(remote) = &task.remote else {
            return false;
        };
        let id = ThreadId::new(&remote.thread_id);
        let same_environment = |env: &super::EnvironmentId| env.as_str() == remote.environment_id;
        self.removed_task_threads
            .get(&id)
            .and_then(Option::as_ref)
            .is_some_and(same_environment)
            || (self
                .environment_of(&id)
                .is_some_and(|env| same_environment(&env.id))
                && self
                    .threads
                    .get(&id)
                    .is_some_and(|shell| !self.visible_task_shell(shell)))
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
            .filter(|thread| self.visible_task_shell(thread))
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

    /// The task's model as the machine it runs on names it. A linked machine this client is not
    /// connected to has no list here, so its models get T3's readable form of the ID.
    fn task_model_label(&self, task: &Task, owner: &ThreadId) -> Option<String> {
        let model = task.model.as_deref().filter(|m| !m.trim().is_empty())?;
        let instance = task.instance_id.as_deref().unwrap_or_default();
        let environment = match &task.remote {
            Some(remote) => Some(EnvironmentId::new(&remote.environment_id)),
            None => (task.child.as_ref())
                .and_then(|child| self.environment_of(child))
                .or_else(|| self.environment_of(owner))
                .map(|env| env.id.clone()),
        };
        let catalog = match &environment {
            Some(environment) => self.catalog_for(environment),
            None => super::fallback_catalog(),
        };
        Some(catalog.model_name(instance, model))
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

/// How long an agent ran, or has been running.
pub fn elapsed_label(task: &Task, now: DateTime<Utc>) -> Option<String> {
    let started = task.started_at?;
    let end = if task.status.is_active() {
        now
    } else {
        task.tree.completed_at.or(task.tree.updated_at)?
    };
    Some(compact_duration((end - started).num_seconds().max(0)))
}

pub fn compact_duration(seconds: i64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=35999 => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}h", seconds / 3600),
    }
}

pub fn summarize_tasks(tasks: &[Task]) -> String {
    let mut counts = [0; 5];
    for task in tasks {
        let index = match task.status {
            TaskStatus::Queued
            | TaskStatus::Starting
            | TaskStatus::Working
            | TaskStatus::Waiting => 0,
            TaskStatus::Done => 1,
            TaskStatus::Failed => 2,
            TaskStatus::Cancelled | TaskStatus::Reverted => 3,
            TaskStatus::Idle => 4,
        };
        counts[index] += 1;
    }
    counts
        .into_iter()
        .zip(["working", "done", "failed", "stopped", "idle"])
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .chain(std::iter::once(format!(
            "{} subagent{}",
            tasks.len(),
            if tasks.len() == 1 { "" } else { "s" }
        )))
        .collect::<Vec<_>>()
        .join(" · ")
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
        self.task_detail_from(parent, &self.tasks(parent)).cloned()
    }

    pub fn task_detail_from<'a>(&self, parent: &ThreadId, tasks: &'a [Task]) -> Option<&'a Task> {
        let id = self.task_details.get(parent)?;
        tasks.iter().find(|task| &task.id == id)
    }
}

/// Resolve launcher and lineage edges, then aggregate and sort the branches bottom-up.
/// The traversal is iterative so deep families do not consume the call stack.
fn flatten_tree(entries: Vec<TreeEntry>, root: &ThreadId) -> Vec<Task> {
    let root_index = entries.len();
    let mut children = vec![Vec::new(); root_index + 1];
    let by_thread: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| Some((entry.task.child.as_ref()?, index)))
        .collect();
    let by_launcher: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| &entry.parent == root && entry.task.remote.is_none())
        .filter_map(|(index, entry)| Some((entry.launcher.as_deref()?, index)))
        .collect();
    for (index, entry) in entries.iter().enumerate() {
        let native_parent = entry
            .task
            .tree
            .parent_node
            .as_deref()
            .filter(|_| entry.task.native && entry.task.remote.is_none())
            .and_then(|id| by_launcher.get(id).copied())
            .filter(|&parent| index != parent);
        let lineage_parent = if &entry.parent == root {
            Some(root_index)
        } else {
            by_thread.get(&entry.parent).copied()
        };
        if let Some(parent) = native_parent.or(lineage_parent) {
            children[parent].push(index);
        }
    }

    let mut order = vec![root_index];
    let mut cursor = 0;
    while let Some(&index) = order.get(cursor) {
        order.extend(&children[index]);
        cursor += 1;
    }

    let mut active = vec![false; root_index];
    for index in order.into_iter().rev() {
        children[index].sort_by(|&a, &b| {
            let key = |n: usize| {
                let task = &entries[n].task;
                match (&task.child, &task.remote) {
                    (Some(child), _) => ("thread", "", child.as_str()),
                    (_, Some(remote)) => (
                        "remote",
                        remote.environment_id.as_str(),
                        remote.thread_id.as_str(),
                    ),
                    _ => ("subagent", "", task.id.as_str()),
                }
            };
            active[b]
                .cmp(&active[a])
                .then(entries[b].sort_time.cmp(&entries[a].sort_time))
                .then(key(a).cmp(&key(b)))
        });
        if index != root_index {
            active[index] = entries[index].task.status.is_active()
                || children[index].iter().any(|&child| active[child]);
        }
    }

    let mut entries: Vec<_> = entries.into_iter().map(|entry| Some(entry.task)).collect();
    let mut pending = vec![(root_index, 0)];
    let mut rows = Vec::new();
    while let Some((index, depth)) = pending.pop() {
        let depth = if index == root_index {
            depth
        } else {
            let mut row = entries[index].take().expect("each row has one parent");
            row.depth = depth;
            row.child_count = children[index].len();
            rows.push(row);
            depth + 1
        };
        pending.extend(children[index].iter().rev().map(|&child| (child, depth)));
    }
    rows
}
