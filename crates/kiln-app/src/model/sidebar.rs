//! What the sidebar lists, after T3's `Sidebar.tsx` / `Sidebar.logic.ts` / `threadSort.ts`.
//!
//! Every visible thread lands in exactly one place (T3's `resolveSidebarThreadSection`: snoozed
//! beats settled beats pinned beats the rest):
//!
//! - **Snoozed**: hidden until its wake time, or until it needs the user (see [`super::snooze`]).
//!   A shelf under Working, collapsed by default, soonest wake first.
//! - **Settled**: `settledOverride == "settled"`. A shelf at the very bottom, collapsed by
//!   default. A thread is settled when the user says so (`thread.settle`) or, on the server, on
//!   its own after a week without activity (`thread.auto-settle`); any new message brings it
//!   back. This client only reads the state and sends the user's commands.
//! - **Pinned**: the user pinned it. A section above the list, in pin order.
//! - **Working**: a run or task is going (and for two seconds after it stops, so
//!   a run that ends just before its continuation starts does not flicker). A shelf pinned to
//!   the bottom of the list, collapsed by default. Plan-mode threads with a plan to act on are
//!   not working: they wait on the user.
//! - **The list**: everything else, newest activity first, shown in one of three layouts
//!   ([`SidebarListMode`]). In the by-project layout, pinned projects come first. A thread whose run finished while nobody was looking carries a green
//!   *Done* tag until the user opens it (the read watermark, `lastVisitedAt`, moves past the
//!   completion). Finishing also moves it to the top: the sort key is the latest run request or
//!   completion, as in T3's inbox.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use super::{
    AppState, Command, Environment, EnvironmentId, EnvironmentKind, Project, ProjectId,
    SessionStatus, SidebarListMode, ThreadId, ThreadShell, ThreadStatus,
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
    /// The controls the row shows in place of its age while the pointer is over it.
    pub triage: RowTriage,
}

/// What a row offers to do with its thread while the pointer is over it (T3's row controls).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowTriage {
    /// In the list, pinned or working: settle (when [`AppState::can_settle`]) and snooze (when
    /// [`ThreadShell::can_snooze`]).
    Open { settle: bool, snooze: bool },
    /// On the Settled shelf: un-settle.
    Settled,
    /// Snoozed (on its shelf, or back early because it needs the user): wake now.
    Snoozed,
    /// Archived: nothing.
    Archived,
}

pub struct SidebarGroup<'a> {
    pub key: GroupKey,
    pub label: String,
    /// The machine, for a machine group.
    pub environment: Option<&'a Environment>,
    /// The projects the group stands for: a machine's own, or one repository's across machines.
    pub projects: Vec<&'a Project>,
    pub collapsed: bool,
    /// Some project of the group is pinned: the group sorts first.
    pub pinned: bool,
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
    /// Pinned threads, above the groups.
    pub pinned: Vec<SidebarRow<'a>>,
    pub groups: Vec<SidebarGroup<'a>>,
    pub working: SidebarShelf<'a>,
    pub snoozed: SidebarShelf<'a>,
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

/// T3's `sortPinnedThreadsByOrderKey`: threads with an order key first, by key; the rest by
/// when they were pinned, newest first.
fn pinned_order(a: &ThreadShell, b: &ThreadShell) -> std::cmp::Ordering {
    match (&a.activity.pin_order_key, &b.activity.pin_order_key) {
        (Some(x), Some(y)) => x.cmp(y).then_with(|| a.id.cmp(&b.id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => b
            .activity
            .pinned_at
            .cmp(&a.activity.pinned_at)
            .then_with(|| a.id.cmp(&b.id)),
    }
}

/// How long a thread that stopped working keeps reading as working (T3's
/// `WORKING_EXIT_GRACE_MS`): an orchestrator run can end moments before its continuation starts.
const WORKING_EXIT_GRACE: Duration = Duration::seconds(2);

/// A run that ended this long ago has no continuation about to start, so its thread gets no
/// grace (work that ended while the app was closed). Wide, so a client clock ahead of the
/// server's does not cancel the grace.
const STALE_EXIT: Duration = Duration::seconds(60);

/// Where the thread sits in the sidebar apart from its run: when this changes the thread was
/// moved by hand, which ends its Working grace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Placement {
    archived: bool,
    pinned: bool,
    settled: bool,
    snoozed_until: Option<DateTime<Utc>>,
}

/// What the client remembers of a thread's run to give it its exit grace.
#[derive(Clone, Debug)]
pub(super) struct WorkingHold {
    working: bool,
    deadline: Option<DateTime<Utc>>,
    placement: Option<Placement>,
    ended_at: Option<DateTime<Utc>>,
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

    pub fn snoozed_expanded(&self) -> bool {
        self.snoozed_expanded
    }

    pub fn toggle_snoozed_expanded(&mut self) {
        self.snoozed_expanded = !self.snoozed_expanded;
    }

    // ---- the clock ----------------------------------------------------------------------

    /// T3's `isThreadWorking`: a run is going and the thread is not waiting on the user (an
    /// approval, a question, or a plan to act on). Reads the open transcript, which sees local
    /// approval answers before the server does.
    pub fn is_working(&self, id: &ThreadId) -> bool {
        self.threads.get(id).is_some_and(|thread| {
            self.thread_status(id) == Some(ThreadStatus::Running)
                && !(thread.activity.plan_ready && !thread.activity.run_active)
        })
    }

    fn working_on_tasks(&self, thread: &ThreadShell, parents: &HashSet<&ThreadId>) -> bool {
        parents.contains(&thread.id)
            && self.thread_status(&thread.id) == Some(ThreadStatus::Idle)
            && !thread.activity.plan_ready
            && thread.activity.pending_guest_messages == 0
    }

    /// Moves the sidebar's clock to `now`: threads that stopped working keep reading as working
    /// for a moment (T3's inbox return tracker), unless they need the user or were moved by
    /// hand. Call before reading the list; [`Self::next_wake`] says when to call again.
    pub fn tick(&mut self, now: DateTime<Utc>) {
        // Updated in place: this runs on every frame, and most threads already have a hold.
        let mut holds = std::mem::take(&mut self.working_holds);
        holds.retain(|id, _| self.threads.contains_key(id));
        let parents = self.working_task_parents();
        for thread in self.threads.values() {
            let previous = holds.get(&thread.id);
            let actual = self.is_working(&thread.id) || self.working_on_tasks(thread, &parents);
            let a = &thread.activity;
            let placement = (actual || previous.is_some_and(|p| p.working)).then(|| Placement {
                archived: thread.archived,
                pinned: a.pinned_at.is_some(),
                settled: a.settled,
                snoozed_until: a.snoozed_until,
            });
            let actionable = a.pending_request.is_some()
                || a.pending_guest_messages > 0
                || a.plan_ready
                || thread.last_error.is_some()
                || thread.session == Some(SessionStatus::Error);
            let moved = previous.is_some_and(|p| p.placement != placement);
            let excluded =
                thread.archived || a.pinned_at.is_some() || a.settled || thread.is_snoozed(now);
            let ended_long_ago = a.run_completed_at.is_some_and(|ended| {
                ended <= now - STALE_EXIT && previous.and_then(|p| p.ended_at) != Some(ended)
            });
            let deadline = (!actual
                && previous.is_some_and(|p| p.working)
                && !actionable
                && !moved
                && !excluded
                && !ended_long_ago)
                .then(|| {
                    previous
                        .and_then(|p| p.deadline)
                        .unwrap_or(now + WORKING_EXIT_GRACE)
                });
            let working = actual || deadline.is_some_and(|d| d > now);
            let hold = WorkingHold {
                working,
                deadline: if working { deadline } else { None },
                placement,
                ended_at: a.run_completed_at,
            };
            match holds.get_mut(&thread.id) {
                Some(slot) => *slot = hold,
                None => {
                    holds.insert(thread.id.clone(), hold);
                }
            }
        }
        self.working_holds = holds;
    }

    /// The next moment the list changes by itself: a thread's working grace ends, or a snooze
    /// wakes. `None` when nothing is pending.
    pub fn next_wake(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let graces = self.working_holds.values().filter_map(|h| h.deadline);
        let snoozes = self
            .threads
            .values()
            .filter(|t| !t.archived)
            .filter_map(|t| t.wake_time());
        // A wake completion also waits out its grace before it alerts.
        graces
            .chain(snoozes)
            .chain(self.watcher.next_wake())
            .filter(|at| *at > now)
            .min()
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

    /// The thread list as of now.
    pub fn sidebar_list(&self) -> SidebarList<'_> {
        self.sidebar_list_at(Utc::now())
    }

    /// The thread list at `now` (snoozes end by the clock): the pinned threads, groups for the
    /// chosen mode, then the Working, Snoozed and Settled shelves.
    pub fn sidebar_list_at(&self, now: DateTime<Utc>) -> SidebarList<'_> {
        let mode = self.list_mode;
        let machines = self.machines();
        let environment = |id: &EnvironmentId| machines.iter().copied().find(|e| &e.id == id);

        let mut archived_hidden = 0;
        let mut archived_projects = BTreeMap::new();
        let mut visible_projects: Vec<&Project> = Vec::new();
        let active = self.active_workspace();
        for project in &self.projects {
            if active
                .is_some_and(|id| self.project_workspace(&project_group_key(project)) != Some(id))
            {
                continue;
            }
            if project.archived && !self.show_archived {
                archived_hidden += 1;
                *archived_projects
                    .entry(&project.environment_id)
                    .or_insert(0) += 1;
            } else {
                visible_projects.push(project);
            }
        }

        let mut main: Vec<SidebarRow<'_>> = Vec::new();
        let mut pinned: Vec<SidebarRow<'_>> = Vec::new();
        let mut working: Vec<SidebarRow<'_>> = Vec::new();
        let mut snoozed: Vec<SidebarRow<'_>> = Vec::new();
        let mut settled: Vec<SidebarRow<'_>> = Vec::new();
        let parents = self.working_task_parents();
        for thread in self.threads.values() {
            // Tasks and subagents live in their parent's Tasks view, not in the list.
            if !self.is_listed(thread) {
                continue;
            }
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
            let working_on_tasks = self.working_on_tasks(thread, &parents);
            let status = if working_on_tasks {
                ThreadStatus::Running
            } else {
                self.thread_status(&thread.id).unwrap_or(ThreadStatus::Idle)
            };
            let triage = if thread.archived {
                RowTriage::Archived
            } else if thread
                .activity
                .snoozed_until
                .is_some_and(|until| until > now)
            {
                // Also a thread back in the list because it needs the user: it is still
                // snoozed, and its menu offers to wake it too.
                RowTriage::Snoozed
            } else if thread.activity.settled {
                RowTriage::Settled
            } else {
                RowTriage::Open {
                    settle: self.can_settle(&thread.id),
                    snooze: thread.can_snooze(now),
                }
            };
            let row = |subtitle: String| SidebarRow {
                thread,
                project,
                environment: env,
                status,
                done: status == ThreadStatus::Idle && thread.has_unseen_completion(),
                subtitle,
                triage,
            };
            // Shelf rows name both; `main` rows get their subtitle below, by mode.
            let both = || format!("{} · {}", project.name, env.label);
            if thread.archived {
                main.push(row(String::new()));
            } else if thread.is_snoozed(now) {
                snoozed.push(row(both()));
            } else if thread.activity.settled {
                settled.push(row(both()));
            } else if thread.activity.pinned_at.is_some() {
                pinned.push(row(both()));
            } else if working_on_tasks
                || self
                    .working_holds
                    .get(&thread.id)
                    .map_or_else(|| self.is_working(&thread.id), |hold| hold.working)
            {
                working.push(row(both()));
            } else {
                main.push(row(String::new()));
            }
        }
        sort_by_key_desc(&mut main, list_key);
        sort_by_key_desc(&mut working, working_key);
        sort_by_key_desc(&mut settled, settled_key);
        pinned.sort_by(|a, b| pinned_order(a.thread, b.thread));
        snoozed.sort_by(|a, b| {
            a.thread
                .activity
                .snoozed_until
                .cmp(&b.thread.activity.snoozed_until)
                .then_with(|| a.thread.id.cmp(&b.thread.id))
        });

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
                        archived_projects.get(&env.id).copied().unwrap_or_default(),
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
                // Pinned projects lead; then by name.
                groups.sort_by(|a, b| {
                    b.pinned
                        .cmp(&a.pinned)
                        .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
                        .then_with(|| a.label.cmp(&b.label))
                });
                groups
            }
        };

        SidebarList {
            mode,
            pinned,
            groups,
            working: self.shelf(working, self.working_expanded),
            snoozed: self.shelf(snoozed, self.snoozed_expanded),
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
            pinned: projects.iter().any(|p| p.pinned),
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
                .filter(|r| self.selected() == Some(&r.thread.id))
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
        list.pinned
            .iter()
            .chain(list.groups.iter().flat_map(|g| &g.rows))
            .chain(&list.working.rows)
            .chain(&list.snoozed.rows)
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
        self.visit(now, None)
    }

    /// [`Self::pending_visit`], with the search the thread was just opened from.
    pub(super) fn visit(&mut self, now: DateTime<Utc>, pick: Option<String>) -> Option<Command> {
        let Some(id) = self.selected().cloned() else {
            self.visit_opened = None;
            return None;
        };
        // Nobody opens a thread of another machine on the server: it has no record of it here.
        if self.is_linked(&id) {
            return None;
        }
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
        let search_query = pick.filter(|_| opened);
        Some(Command::VisitThread {
            thread_id: id,
            visited_at,
            opened,
            search_query,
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

    /// Whether *Settle* is offered (the row, the menu, the key and the palette): not for an
    /// archived thread, nor while a run goes or the agent waits on the user (the server refuses).
    pub fn can_settle(&self, id: &ThreadId) -> bool {
        self.threads.get(id).is_some_and(|t| !t.archived)
            && !matches!(
                self.thread_status(id),
                Some(ThreadStatus::Running | ThreadStatus::Waiting)
            )
    }

    /// T3's `thread.settle` key: settles the open thread, or brings it back when it is settled.
    pub fn toggle_selected_settled(&self) -> Option<Command> {
        let id = self.selected()?;
        let settled = self.threads.get(id)?.activity.settled;
        if !settled && !self.can_settle(id) {
            return None;
        }
        self.set_thread_settled(id, !settled)
    }
}

#[cfg(test)]
mod tests;
