//! What the sidebar lists, after T3's `Sidebar.tsx` / `Sidebar.logic.ts` / `threadSort.ts`.
//!
//! Every visible thread lands in exactly one place:
//!
//! - **Working**: a run is going (T3's `isThreadWorking`). A shelf pinned to the bottom of the
//!   list, collapsed by default.
//! - **Settled**: `settledOverride == "settled"`. A shelf under Working, collapsed by default.
//!   A thread is settled when the user says so (`thread.settle`) or, on a real T3 server, on
//!   its own after a week without activity or once its pull request merged (`thread.auto-settle`;
//!   ours does not do that yet); any new message brings it back. This client only reads the
//!   state and sends the user's commands.
//! - **The list**: everything else, newest activity first, shown in one of three layouts
//!   ([`SidebarListMode`]). A thread whose run finished while nobody was looking carries a green
//!   *Done* tag until the user opens it (the read watermark, `lastVisitedAt`, moves past the
//!   completion). Finishing also moves it to the top: the sort key is the latest run request or
//!   completion, as in T3's inbox.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::{
    AppState, Command, Environment, EnvironmentId, EnvironmentKind, Project, ProjectId,
    SidebarListMode, ThreadId, ThreadShell, ThreadStatus,
};

/// What identifies one collapsible group of the list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GroupKey {
    /// The merged list: one group with no header.
    All,
    Machine(EnvironmentId),
    /// Projects that are the same repository (or, lacking one, have the same title).
    Project(String),
}

/// One thread row, with everything the UI shows beside the title.
#[derive(Clone)]
pub struct SidebarRow<'a> {
    pub thread: &'a ThreadShell,
    pub project: &'a Project,
    pub environment: &'a Environment,
    pub status: ThreadStatus,
    /// The run finished since the user last looked: the green *Done* tag.
    pub done: bool,
    /// "project · machine", or the one of them the surrounding group does not already say.
    pub subtitle: String,
}

pub struct SidebarGroup<'a> {
    pub key: GroupKey,
    pub label: String,
    /// The machine, for a machine group.
    pub environment: Option<&'a Environment>,
    /// The projects the group stands for: a machine's own, or one repository's across machines.
    pub projects: Vec<&'a Project>,
    pub collapsed: bool,
    /// Threads in the group, whether or not it is collapsed.
    pub thread_count: usize,
    /// Visible threads, newest activity first (empty when collapsed).
    pub rows: Vec<SidebarRow<'a>>,
    /// Archived projects of this machine that the archived toggle hides.
    pub archived_projects: usize,
}

/// The Working and Settled shelves.
pub struct SidebarShelf<'a> {
    pub expanded: bool,
    pub count: usize,
    /// All the threads when expanded; collapsed, only the open thread (so it never vanishes).
    pub rows: Vec<SidebarRow<'a>>,
}

pub struct SidebarList<'a> {
    pub mode: SidebarListMode,
    pub groups: Vec<SidebarGroup<'a>>,
    pub working: SidebarShelf<'a>,
    pub settled: SidebarShelf<'a>,
    /// Archived projects and threads the archived toggle hides.
    pub archived_hidden: usize,
}

/// The key two projects share when they are the same thing on different machines.
pub fn project_group_key(project: &Project) -> String {
    match &project.repository_key {
        Some(key) => format!("repo:{key}"),
        None => format!("title:{}", project.name.trim().to_lowercase()),
    }
}

/// The latest of `times`.
fn latest(times: impl IntoIterator<Item = Option<DateTime<Utc>>>) -> Option<DateTime<Utc>> {
    times.into_iter().flatten().max()
}

/// T3's `sortInboxThreadsByReturn`: when the thread last came back to the user. Finishing a run
/// moves a thread to the top; so does sending to it, and bringing it back from Settled.
fn list_key(thread: &ThreadShell) -> DateTime<Utc> {
    let a = &thread.activity;
    latest([
        Some(thread.created_at),
        a.unsettled_at,
        a.run_requested_at,
        a.run_completed_at,
    ])
    .unwrap_or(thread.created_at)
}

/// T3's `sortWorkingThreadsBySend`: newest send first.
fn working_key(thread: &ThreadShell) -> DateTime<Utc> {
    let sent = thread
        .activity
        .last_user_message_at
        .or(thread.activity.run_requested_at);
    latest([Some(thread.created_at), sent]).unwrap_or(thread.created_at)
}

/// T3's `sortSettledThreads`: newest settle first, a thread without one by its last activity.
fn settled_key(thread: &ThreadShell) -> DateTime<Utc> {
    let a = &thread.activity;
    a.settled_at
        .or_else(|| {
            latest([
                a.last_user_message_at,
                a.run_requested_at,
                a.run_started_at,
                a.run_completed_at,
            ])
        })
        .unwrap_or(thread.updated_at)
}

fn sort_by_key_desc(rows: &mut [SidebarRow<'_>], key: fn(&ThreadShell) -> DateTime<Utc>) {
    rows.sort_by(|a, b| {
        key(b.thread)
            .cmp(&key(a.thread))
            .then_with(|| a.thread.id.cmp(&b.thread.id))
    });
}

impl AppState {
    pub fn list_mode(&self) -> SidebarListMode {
        self.list_mode
    }

    pub fn set_list_mode(&mut self, mode: SidebarListMode) {
        self.list_mode = mode;
    }

    pub fn toggle_group_collapsed(&mut self, key: &GroupKey) {
        if !self.collapsed.remove(key) {
            self.collapsed.insert(key.clone());
        }
    }

    /// Opens whatever group of the list holds `project` (a new thread there should be visible).
    pub(super) fn expand_project_group(&mut self, project: &ProjectId) {
        if let Some(project) = self.projects.iter().find(|p| &p.id == project) {
            self.collapsed
                .remove(&GroupKey::Machine(project.environment_id.clone()));
            self.collapsed
                .remove(&GroupKey::Project(project_group_key(project)));
        }
    }

    pub fn working_expanded(&self) -> bool {
        self.working_expanded
    }

    pub fn settled_expanded(&self) -> bool {
        self.settled_expanded
    }

    pub fn toggle_working_expanded(&mut self) {
        self.working_expanded = !self.working_expanded;
    }

    pub fn toggle_settled_expanded(&mut self) {
        self.settled_expanded = !self.settled_expanded;
    }

    /// Whether `environment` has any project (archived ones count).
    pub fn has_projects_on(&self, environment: &EnvironmentId) -> bool {
        self.projects
            .iter()
            .any(|p| &p.environment_id == environment)
    }

    /// Machines, this computer's first, then in the order they arrived.
    fn machines(&self) -> Vec<&Environment> {
        let mut envs: Vec<&Environment> = self.environments.iter().collect();
        envs.sort_by_key(|e| e.kind != EnvironmentKind::Local);
        envs
    }

    /// The thread list: groups for the chosen mode, then the Working and Settled shelves.
    pub fn sidebar_list(&self) -> SidebarList<'_> {
        let mode = self.list_mode;
        let machines = self.machines();
        let environment = |id: &EnvironmentId| machines.iter().copied().find(|e| &e.id == id);

        let mut archived_hidden = 0;
        let mut visible_projects: Vec<&Project> = Vec::new();
        for project in &self.projects {
            if project.archived && !self.show_archived {
                archived_hidden += 1;
            } else {
                visible_projects.push(project);
            }
        }

        let mut main: Vec<SidebarRow<'_>> = Vec::new();
        let mut working: Vec<SidebarRow<'_>> = Vec::new();
        let mut settled: Vec<SidebarRow<'_>> = Vec::new();
        for thread in self.threads.values() {
            let Some(project) = visible_projects.iter().find(|p| p.id == thread.project_id) else {
                continue;
            };
            let Some(env) = environment(&project.environment_id) else {
                continue;
            };
            if thread.archived && !self.show_archived {
                archived_hidden += 1;
                continue;
            }
            let status = self.thread_status(&thread.id).unwrap_or(ThreadStatus::Idle);
            let row = |subtitle: String| SidebarRow {
                thread,
                project,
                environment: env,
                status,
                done: status == ThreadStatus::Idle && thread.has_unseen_completion(),
                subtitle,
            };
            let both = format!("{} · {}", project.name, env.label);
            if thread.archived {
                main.push(row(String::new()));
            } else if thread.activity.settled {
                settled.push(row(both));
            } else if status == ThreadStatus::Running {
                working.push(row(both));
            } else {
                main.push(row(String::new()));
            }
        }
        sort_by_key_desc(&mut main, list_key);
        sort_by_key_desc(&mut working, working_key);
        sort_by_key_desc(&mut settled, settled_key);

        let subtitle_for = |row: &SidebarRow<'_>| match mode {
            SidebarListMode::Merged => format!("{} · {}", row.project.name, row.environment.label),
            SidebarListMode::ByMachine => row.project.name.clone(),
            SidebarListMode::ByProject => row.environment.label.clone(),
        };
        for row in &mut main {
            row.subtitle = subtitle_for(row);
        }

        let groups = match mode {
            SidebarListMode::Merged => vec![self.group(
                GroupKey::All,
                String::new(),
                None,
                visible_projects.clone(),
                main,
                0,
            )],
            SidebarListMode::ByMachine => machines
                .iter()
                .map(|env| {
                    let hidden = self
                        .projects
                        .iter()
                        .filter(|p| p.environment_id == env.id && p.archived)
                        .count();
                    let rows = main
                        .iter()
                        .filter(|r| r.environment.id == env.id)
                        .cloned()
                        .collect();
                    self.group(
                        GroupKey::Machine(env.id.clone()),
                        env.label.clone(),
                        Some(*env),
                        visible_projects
                            .iter()
                            .filter(|p| p.environment_id == env.id)
                            .copied()
                            .collect(),
                        rows,
                        if self.show_archived { 0 } else { hidden },
                    )
                })
                .collect(),
            SidebarListMode::ByProject => {
                let mut members: BTreeMap<String, Vec<&Project>> = BTreeMap::new();
                for project in &visible_projects {
                    members
                        .entry(project_group_key(project))
                        .or_default()
                        .push(project);
                }
                let mut groups: Vec<SidebarGroup<'_>> = members
                    .into_iter()
                    .map(|(key, mut projects)| {
                        // This computer's copy first: it names the group and takes new threads.
                        projects.sort_by(|a, b| {
                            let local = |p: &Project| {
                                environment(&p.environment_id)
                                    .is_none_or(|e| e.kind != EnvironmentKind::Local)
                            };
                            local(a)
                                .cmp(&local(b))
                                .then_with(|| a.name.cmp(&b.name))
                                .then_with(|| a.id.cmp(&b.id))
                        });
                        let rows = main
                            .iter()
                            .filter(|r| projects.iter().any(|p| p.id == r.project.id))
                            .cloned()
                            .collect();
                        let label = projects[0].name.clone();
                        self.group(GroupKey::Project(key), label, None, projects, rows, 0)
                    })
                    .collect();
                groups.sort_by(|a, b| {
                    a.label
                        .to_lowercase()
                        .cmp(&b.label.to_lowercase())
                        .then_with(|| a.label.cmp(&b.label))
                });
                groups
            }
        };

        SidebarList {
            mode,
            groups,
            working: self.shelf(working, self.working_expanded),
            settled: self.shelf(settled, self.settled_expanded),
            archived_hidden,
        }
    }

    fn group<'a>(
        &self,
        key: GroupKey,
        label: String,
        environment: Option<&'a Environment>,
        projects: Vec<&'a Project>,
        rows: Vec<SidebarRow<'a>>,
        archived_projects: usize,
    ) -> SidebarGroup<'a> {
        let collapsed = key != GroupKey::All && self.collapsed.contains(&key);
        let thread_count = rows.len();
        SidebarGroup {
            collapsed,
            thread_count,
            rows: if collapsed { Vec::new() } else { rows },
            key,
            label,
            environment,
            projects,
            archived_projects,
        }
    }

    fn shelf<'a>(&self, rows: Vec<SidebarRow<'a>>, expanded: bool) -> SidebarShelf<'a> {
        let count = rows.len();
        let rows = if expanded {
            rows
        } else {
            rows.into_iter()
                .filter(|r| self.selected.as_ref() == Some(&r.thread.id))
                .collect()
        };
        SidebarShelf {
            expanded,
            count,
            rows,
        }
    }

    /// Thread ids in visible sidebar order (keyboard navigation): the list, then Working, then
    /// Settled, each only as far as it is open.
    pub fn navigation_order(&self) -> Vec<ThreadId> {
        let list = self.sidebar_list();
        list.groups
            .iter()
            .flat_map(|g| &g.rows)
            .chain(&list.working.rows)
            .chain(&list.settled.rows)
            .map(|r| r.thread.id.clone())
            .collect()
    }

    // ---- reading and settling ---------------------------------------------------------

    /// The visit to report to the server for the open thread, if there is one to report: when it
    /// was just opened, or when a run finished while it is on screen. The read watermark moves
    /// here at once so the *Done* tag goes without waiting for the server.
    ///
    /// `now` is raised to the completion time, so a server clock ahead of this one cannot leave
    /// a thread looking unread. (T3's tracker follows the shell's own timestamps for the same
    /// reason.)
    pub fn pending_visit(&mut self, now: DateTime<Utc>) -> Option<Command> {
        let Some(id) = self.selected.clone() else {
            self.visit_opened = None;
            return None;
        };
        let opened = self.visit_opened.as_ref() != Some(&id);
        let shell = self.threads.get_mut(&id)?;
        if !opened && !shell.has_unseen_completion() {
            return None;
        }
        let visited_at = shell.activity.run_completed_at.map_or(now, |c| c.max(now));
        if shell
            .activity
            .last_visited_at
            .is_none_or(|v| v < visited_at)
        {
            shell.activity.last_visited_at = Some(visited_at);
        }
        self.visit_opened = Some(id.clone());
        Some(Command::VisitThread {
            thread_id: id,
            visited_at,
            opened,
        })
    }

    /// Moves a thread to Settled (`thread.settle`), or back (`thread.unsettle`). Nothing moves
    /// until the server answers: it refuses a thread that is running or waiting on the user.
    pub fn set_thread_settled(&self, id: &ThreadId, settled: bool) -> Option<Command> {
        let thread = self.threads.get(id)?;
        if thread.archived || thread.activity.settled == settled {
            return None;
        }
        Some(Command::SetThreadSettled {
            thread_id: id.clone(),
            settled,
        })
    }
}

#[cfg(test)]
mod tests;
