//! The "new thread" draft: the page T3's web client shows before a thread exists.
//!
//! Starting a thread picks where it will live (a project on a machine, or no project) and opens
//! a draft: a composer plus pickers for the machine, the workspace (current checkout, a new
//! worktree, the project's previous worktree, or a chosen existing worktree), the base branch
//! and the runtime mode.
//! Nothing exists on the server until the first send, which becomes one
//! [`Command::LaunchThread`] (`orchestration.launchThread`) carrying those choices.
//!
//! Like T3's web client, the pickers treat checkouts of one repository on different machines as
//! one project (matched by the repository identity each server reports, as the sidebar does), remember
//! each project's last workspace and base-branch choice, and keep an unsent draft while the user
//! looks at another thread.

mod worktrees;
pub use worktrees::{WorktreeChoice, WorktreePicker, WorktreeSelection};

use super::projects::comparable;
use super::selection::{Cause, Destination, OpenDraft, SelectionOutcome};
use super::sidebar::project_group_key;
use super::{
    AppState, Command, ConnectionState, DefaultWorkspace, Environment, EnvironmentId,
    EnvironmentKind, ItemId, ModelSelection, Project, ProjectId, RuntimeMode, Surface, ThreadId,
    ThreadShell, palette,
};
use chrono::{DateTime, Utc};

/// Where a draft's thread will live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftTarget {
    Project(ProjectId),
    /// The environment's "No project" folder.
    NoProject(EnvironmentId),
}

/// What the workspace picker offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceMode {
    /// Work in the project's own folder.
    #[default]
    CurrentCheckout,
    /// A worktree made for the thread when it is first sent.
    NewWorktree,
    /// The project's most recently used worktree.
    PreviousWorktree,
    /// A linked checkout chosen explicitly for this draft.
    ExistingWorktree,
}

/// Where a launched thread gets its workspace (`workspaceStrategy` of `orchestration.launchThread`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspacePlan {
    Root {
        branch: Option<String>,
    },
    ExistingWorktree {
        worktree_path: String,
        branch: Option<String>,
    },
    Worktree {
        base_ref: String,
        branch: Option<String>,
        start_from_origin: bool,
    },
}

/// The project a launched thread goes into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchTarget {
    Project(ProjectId),
    /// The environment's "No project" project, made on first use.
    NoProject,
}

/// One git ref of a project (`vcs.listRefs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRef {
    pub name: String,
    pub is_remote: bool,
    pub current: bool,
    pub is_default: bool,
    pub worktree_path: Option<String>,
}

/// The most refs one `vcs.listRefs` page holds (what the picker asks for).
pub const REFS_PAGE_SIZE: u64 = 100;

/// A project's refs as its machine reported them, one page at a time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefList {
    pub is_repo: bool,
    pub has_primary_remote: bool,
    /// Every page so far.
    pub refs: Vec<GitRef>,
    /// Where the next page starts; `None` when there is no more.
    pub next_cursor: Option<u64>,
    /// How many refs match in all.
    pub total_count: u64,
}

impl RefList {
    /// The branch a new worktree starts from unless told otherwise: the default, else the current.
    fn default_base(&self) -> Option<&GitRef> {
        kiln_domain::new_thread::default_base(&self.refs, |r| r.is_default, |r| r.current)
    }

    fn current(&self) -> Option<&GitRef> {
        self.refs.iter().find(|r| r.current && !r.is_remote)
    }

    /// Adds the page that follows this one.
    fn append(&mut self, page: RefList) {
        self.refs.extend(page.refs);
        self.next_cursor = page.next_cursor;
        self.total_count = page.total_count;
    }
}

/// A branch search in the picker: what was typed and what the machine found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchSearch {
    pub query: String,
    pub results: Option<RefList>,
}

/// The new-thread page's state.
#[derive(Clone, Debug, PartialEq)]
pub struct NewThreadDraft {
    /// Images and files waiting to go with the first message.
    pub attachments: super::ComposerAttachments,
    pub environment_id: EnvironmentId,
    /// `None`: no project.
    pub project_id: Option<ProjectId>,
    pub text: String,
    pub model: ModelSelection,
    pub runtime_mode: RuntimeMode,
    /// Chat or Terminal, once the user has picked (see [`AppState::draft_surface`]).
    pub surface: Option<Surface>,
    pub workspace: WorkspaceMode,
    pub existing_worktree: Option<WorktreeSelection>,
    worktree_read: Option<worktrees::WorktreeRead>,
    /// Blocks first send while a restored worktree selection awaits a fresh listing.
    recheck_worktree: bool,
    /// The user picked the workspace (rather than it being the project's default).
    pub workspace_explicit: bool,
    /// The base branch picked for a new worktree; the project's default branch until then.
    pub base_branch: Option<String>,
    /// The optional name typed for this draft's new worktree branch.
    pub branch_name: String,
    pub start_from_origin: bool,
    /// The project's refs, once its machine has answered.
    pub refs: Option<RefList>,
    /// What is typed in the branch picker's search box (empty: the project's own refs).
    pub branch_search: Option<BranchSearch>,
    /// The refs pages asked for and not yet answered: `(query, cursor)`.
    pub refs_pending: Vec<(String, u64)>,
    /// Why the last search or page failed.
    pub refs_error: Option<String>,
    /// The thread being created for the message just sent.
    pub launching: Option<ThreadId>,
    /// Why the last send failed.
    pub error: Option<String>,
}

impl NewThreadDraft {
    /// Whether a page of the list the picker shows (the search's, or the project's) is awaited.
    fn is_loading_refs(&self) -> bool {
        let shown = self.branch_search.as_ref().map_or("", |s| s.query.as_str());
        self.refs_pending.iter().any(|(q, _)| q == shown)
    }

    /// A page was answered: it is no longer awaited. `false` if it was not (a stale answer).
    fn finish_refs(&mut self, query: &str, cursor: u64) -> bool {
        let before = self.refs_pending.len();
        self.refs_pending
            .retain(|(q, c)| !(q == query && *c == cursor));
        self.refs_pending.len() != before
    }
}

/// A row of the workspace picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceOption {
    pub mode: WorkspaceMode,
    pub label: String,
    /// Dimmer text: the previous worktree's branch.
    pub detail: Option<String>,
    pub selected: bool,
}

/// The base-branch picker (or, in the current checkout, just the branch that is checked out).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchPicker {
    pub label: String,
    /// `false` in the current checkout, where the branch is only shown.
    pub editable: bool,
    /// The refs that match the search (all of them with none), as far as they are loaded.
    pub choices: Vec<BranchChoice>,
    pub start_from_origin: bool,
    /// What the search box holds.
    pub query: String,
    /// More refs match than are loaded: ask for the next page.
    pub has_more: bool,
    /// A page is on its way.
    pub loading: bool,
    /// How many refs match in all, once known.
    pub total: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchChoice {
    pub name: String,
    pub is_remote: bool,
    pub selected: bool,
}

/// A machine the draft's project (or "No project") can be started on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineChoice {
    pub environment_id: EnvironmentId,
    pub label: String,
    /// Where the project lives on that machine (`None` for "No project").
    pub path: Option<String>,
    pub selected: bool,
}

/// One row of the "new thread" project chooser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewThreadChoice {
    pub target: DraftTarget,
    pub title: String,
    /// `Current · machine · path`.
    pub subtitle: String,
    pub current: bool,
    /// ⌘1…⌘9 (1-based), for projects only.
    pub number: Option<usize>,
}

/// The longest title a thread takes from its first message (`truncate` in `@t3tools/shared`).
const TITLE_LENGTH: usize = 50;

/// A thread's title as taken from its first message.
pub fn title_from(text: &str) -> String {
    // A quoted response reads as its words, not as its link.
    let text = &kiln_protocol::assistant_citation::to_plain_text(text);
    let first_line = text.lines().map(str::trim).find(|l| !l.is_empty());
    let text = first_line.unwrap_or("New thread");
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= TITLE_LENGTH {
        return text.to_owned();
    }
    let head: String = characters[..TITLE_LENGTH].iter().collect();
    format!("{}...", head.trim_end())
}

impl AppState {
    // ---- reads ---------------------------------------------------------------------

    /// The draft being edited, if the new-thread page is up.
    pub fn new_thread_draft(&self) -> Option<&NewThreadDraft> {
        self.new_draft.as_ref()
    }

    pub fn is_drafting(&self) -> bool {
        self.new_draft.is_some()
    }

    fn environment(&self, id: &EnvironmentId) -> Option<&Environment> {
        self.environments.iter().find(|e| &e.id == id)
    }

    /// Whether `project` is its machine's "No project" project.
    pub fn is_scratch(&self, project: &Project) -> bool {
        self.environment(&project.environment_id)
            .and_then(|e| e.scratch_root.as_deref())
            .is_some_and(|root| comparable(root) == comparable(&project.workspace_root))
    }

    /// Where "new thread in the current project" goes: the open thread's project, or the draft's.
    pub fn current_target(&self) -> Option<DraftTarget> {
        if let Some(draft) = &self.new_draft {
            return Some(match &draft.project_id {
                Some(project) => DraftTarget::Project(project.clone()),
                None => DraftTarget::NoProject(draft.environment_id.clone()),
            });
        }
        let project = self.project(&self.selected_thread()?.project_id)?;
        Some(if self.is_scratch(project) {
            DraftTarget::NoProject(project.environment_id.clone())
        } else {
            DraftTarget::Project(project.id.clone())
        })
    }

    /// A machine that can start a thread without a project: the current one, else this computer.
    pub fn no_project_target(&self) -> Option<EnvironmentId> {
        let can = |e: &&Environment| {
            e.connection == ConnectionState::Connected && e.scratch_root.is_some()
        };
        let current = self.current_target().and_then(|t| match t {
            DraftTarget::NoProject(env) => Some(env),
            DraftTarget::Project(p) => self.project(&p).map(|p| p.environment_id.clone()),
        });
        current
            .and_then(|env| self.environment(&env).filter(can).map(|e| e.id.clone()))
            .or_else(|| {
                self.connected_environments()
                    .into_iter()
                    .find(can)
                    .map(|e| e.id.clone())
            })
    }

    /// The projects the pickers offer, one group per repository: checkouts of one repository on
    /// several machines are a single entry (matched by the identity each server reports, so the
    /// folders and even their names may differ); a project with no identity stands alone. Each
    /// group's members are listed in machine order (this computer first).
    fn project_groups(&self) -> Vec<Vec<&Project>> {
        let mut groups: Vec<(String, Vec<&Project>)> = Vec::new();
        for project in self
            .connected_environments()
            .into_iter()
            .flat_map(|e| {
                self.projects
                    .iter()
                    .filter(move |p| p.environment_id == e.id)
            })
            .filter(|p| !p.archived && !self.is_scratch(p))
        {
            let key = project_group_key(project);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, members)) => members.push(project),
                None => groups.push((key, vec![project])),
            }
        }
        groups.into_iter().map(|(_, members)| members).collect()
    }

    /// The group's member on `environment`: `prefer` if it is there, else the repository's top
    /// level, else the first.
    fn member_on<'a>(
        members: &[&'a Project],
        environment: &EnvironmentId,
        prefer: Option<&ProjectId>,
    ) -> Option<&'a Project> {
        let here = || {
            members
                .iter()
                .copied()
                .filter(|p| &p.environment_id == environment)
        };
        here()
            .find(|p| Some(&p.id) == prefer)
            .or_else(|| here().find(|p| p.repository_at_root))
            .or_else(|| here().next())
    }

    /// The rows of the project chooser: the current project first, then the others by recent
    /// activity, with "No project" right after the current one. A repository that lives on
    /// several machines is one row.
    pub fn new_thread_choices(&self) -> Vec<NewThreadChoice> {
        let current = self.current_target();
        let current_project = match &current {
            Some(DraftTarget::Project(id)) => Some(id),
            _ => None,
        };
        let activity = |members: &[&Project]| {
            self.threads
                .values()
                .filter(|t| members.iter().any(|p| p.id == t.project_id))
                .map(|t| t.updated_at)
                .max()
        };
        let not_local = |p: &Project| {
            self.environment(&p.environment_id)
                .is_none_or(|e| e.kind != EnvironmentKind::Local)
        };
        // The row's target: the open project if it is in the group, else this computer's
        // checkout, else the most recently used one.
        let target_of = |members: &[&'_ Project]| -> usize {
            let mut order: Vec<usize> = (0..members.len()).collect();
            order.sort_by_key(|&ix| {
                let p = members[ix];
                (
                    Some(&p.id) != current_project,
                    not_local(p),
                    std::cmp::Reverse(activity(&[p])),
                )
            });
            order[0]
        };
        struct Row<'a> {
            target: &'a Project,
            members: Vec<&'a Project>,
            is_current: bool,
            activity: Option<chrono::DateTime<chrono::Utc>>,
        }
        let mut rows: Vec<Row> = self
            .project_groups()
            .into_iter()
            .map(|members| {
                let target = members[target_of(&members)];
                Row {
                    is_current: members.iter().any(|p| Some(&p.id) == current_project),
                    activity: activity(&members),
                    target,
                    members,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then(not_local(a.target).cmp(&not_local(b.target)))
                .then(b.activity.cmp(&a.activity))
                .then(group_title(&a.members, a.target).cmp(&group_title(&b.members, b.target)))
        });
        let label_of = |p: &Project| {
            self.environment(&p.environment_id)
                .map(|e| e.label.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let mut choices: Vec<NewThreadChoice> = rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let mut also: Vec<String> = Vec::new();
                for member in &row.members {
                    let label = label_of(member);
                    if member.environment_id != row.target.environment_id && !also.contains(&label)
                    {
                        also.push(label);
                    }
                }
                NewThreadChoice {
                    target: DraftTarget::Project(row.target.id.clone()),
                    title: group_title(&row.members, row.target),
                    subtitle: format!(
                        "{}{} · {}{}",
                        if row.is_current { "Current · " } else { "" },
                        label_of(row.target),
                        row.target.workspace_root,
                        if also.is_empty() {
                            String::new()
                        } else {
                            format!(" · also on {}", also.join(", "))
                        }
                    ),
                    current: row.is_current,
                    number: (ix < 9).then_some(ix + 1),
                }
            })
            .collect();
        if let Some(environment) = self.no_project_target() {
            let at = usize::from(choices.first().is_some_and(|c| c.current));
            let current = matches!(&current, Some(DraftTarget::NoProject(_)));
            choices.insert(
                at,
                NewThreadChoice {
                    target: DraftTarget::NoProject(environment),
                    title: "No project".into(),
                    subtitle: String::new(),
                    current,
                    number: None,
                },
            );
        }
        choices
    }

    /// The chooser as palette rows. `shortcut("1")` spells ⌘1; `shortcut("⌥N")` spells ⌥⌘N.
    pub fn new_thread_palette_items(
        &self,
        shortcut: &dyn Fn(&str) -> String,
    ) -> Vec<palette::PaletteItem> {
        self.new_thread_choices()
            .into_iter()
            .map(|choice| palette::PaletteItem {
                group: palette::PaletteGroup::Project,
                target: match &choice.target {
                    DraftTarget::Project(project) => {
                        palette::PaletteTarget::NewThreadIn(project.clone())
                    }
                    DraftTarget::NoProject(environment) => {
                        palette::PaletteTarget::NewThreadWithoutProject(environment.clone())
                    }
                },
                hint: match (choice.number, &choice.target) {
                    (Some(n), _) => shortcut(&n.to_string()),
                    (None, DraftTarget::NoProject(_)) => shortcut("⌥N"),
                    _ => String::new(),
                },
                title: choice.title,
                subtitle: choice.subtitle,
            })
            .collect()
    }

    // ---- starting a draft ----------------------------------------------------------

    /// Opens the new-thread page for `target`. The command (if any) asks the project's machine
    /// for its refs; the draft is open (see [`AppState::is_drafting`]) whether or not there is one.
    ///
    /// An unsent draft for the same project (or repository, on any machine) comes back as it was
    /// left; a draft left empty is not kept.
    pub fn start_draft(&mut self, target: DraftTarget) -> SelectionOutcome {
        let Some((environment_id, project_id)) = self.draft_destination(target) else {
            return SelectionOutcome::default();
        };
        let key = self.draft_key(&environment_id, project_id.as_ref());
        if self.new_draft.as_ref().map(|d| self.key_of(d)) == Some(key.clone()) {
            // Already on it.
            return SelectionOutcome::sending(self.refs_command());
        }
        self.stash_draft();
        if let Some(mut draft) = self.stashed_drafts.remove(&key)
            && self.draft_is_valid(&draft)
        {
            if let Some(project) = &draft.project_id {
                self.expand_project_group(project);
            }
            let mut outcome = self.leave_for_draft();
            draft.recheck_worktree = draft.existing_worktree.is_some();
            if draft.recheck_worktree {
                draft.refs_pending.push((String::new(), 0));
            }
            self.new_draft = Some(draft);
            outcome.commands.extend(self.refs_command());
            return outcome;
        }
        let (model, runtime_mode) = self.initial_selection(project_id.as_ref(), &environment_id);
        if let Some(project) = &project_id {
            self.expand_project_group(project);
        }
        let mut outcome = self.leave_for_draft();
        let project = project_id.as_ref().and_then(|id| self.project(id));
        let workspace = project.map_or(WorkspaceMode::CurrentCheckout, |p| {
            self.default_workspace(p)
        });
        let base_branch =
            project.and_then(|p| self.last_base_branch.get(&project_group_key(p)).cloned());
        self.new_draft = Some(NewThreadDraft {
            attachments: Default::default(),
            environment_id,
            project_id,
            text: String::new(),
            model,
            runtime_mode,
            surface: None,
            workspace,
            workspace_explicit: false,
            existing_worktree: None,
            worktree_read: None,
            recheck_worktree: false,
            base_branch,
            branch_name: String::new(),
            start_from_origin: true,
            refs: None,
            branch_search: None,
            refs_pending: Vec::new(),
            refs_error: None,
            launching: None,
            error: None,
        });
        // A remembered previous worktree may be gone by now.
        let allowed = self
            .draft_workspace_options()
            .iter()
            .any(|o| o.mode == workspace);
        if !allowed && let Some(draft) = &mut self.new_draft {
            draft.workspace = WorkspaceMode::CurrentCheckout;
        }
        outcome.commands.extend(self.refs_command());
        outcome
    }

    /// The machine and project a draft for `target` would be on, if it can start one.
    fn draft_destination(&self, target: DraftTarget) -> Option<(EnvironmentId, Option<ProjectId>)> {
        Some(match target {
            DraftTarget::Project(id) => {
                let project = self.project(&id)?;
                if self.is_scratch(project) {
                    (project.environment_id.clone(), None)
                } else {
                    (project.environment_id.clone(), Some(id))
                }
            }
            DraftTarget::NoProject(environment) => {
                self.environment(&environment)
                    .filter(|e| e.scratch_root.is_some())?;
                (environment, None)
            }
        })
    }

    /// Leaves the open thread for a draft about to be put up.
    fn leave_for_draft(&mut self) -> SelectionOutcome {
        let mut outcome =
            self.move_selection(Destination::Nothing, OpenDraft::SetAside, Cause::User);
        // Another draft even with no thread left.
        outcome.composer_retargeted = true;
        outcome
    }

    /// The key an unsent draft is kept under: its repository (or project), or "No project" on
    /// its machine.
    fn draft_key(&self, environment: &EnvironmentId, project: Option<&ProjectId>) -> String {
        match project.and_then(|id| self.project(id)) {
            Some(project) => project_group_key(project),
            None => format!("none:{}", environment.as_str()),
        }
    }

    fn key_of(&self, draft: &NewThreadDraft) -> String {
        self.draft_key(&draft.environment_id, draft.project_id.as_ref())
    }

    /// Keeps the draft when the user leaves it for a thread or another project and it holds
    /// a message, attachments, a branch name or an existing worktree. It comes back with [`AppState::start_draft`].
    pub(super) fn stash_draft(&mut self) {
        let Some(mut draft) = self.new_draft.take() else {
            return;
        };
        if draft.text.trim().is_empty()
            && draft.branch_name.is_empty()
            && draft.attachments.is_empty()
            && draft.launching.is_none()
            && draft.existing_worktree.is_none()
        {
            return;
        }
        // Answers that arrive while it is set aside are dropped, so nothing may stay awaited; the
        // picker's search starts over.
        draft.refs_pending.clear();
        draft.branch_search = None;
        draft.worktree_read = None;
        let key = self.key_of(&draft);
        self.stashed_drafts.insert(key, draft);
    }

    /// How many unsent drafts are set aside.
    pub fn stashed_draft_count(&self) -> usize {
        self.stashed_drafts.len()
    }

    fn draft_is_valid(&self, draft: &NewThreadDraft) -> bool {
        self.environment(&draft.environment_id).is_some()
            && draft
                .project_id
                .as_ref()
                .is_none_or(|p| self.project(p).is_some_and(|p| !p.archived))
    }

    /// Where a new thread in `project` starts: the user's last pick for it, else the project's
    /// own default (`defaultThreadEnvMode`), else its checkout.
    fn default_workspace(&self, project: &Project) -> WorkspaceMode {
        self.last_workspace
            .get(&project_group_key(project))
            .copied()
            .unwrap_or(match project.default_workspace {
                Some(DefaultWorkspace::Worktree) => WorkspaceMode::NewWorktree,
                _ => WorkspaceMode::CurrentCheckout,
            })
    }

    fn refs_command(&self) -> Option<Command> {
        let draft = self.new_draft.as_ref()?;
        let project = self.project(draft.project_id.as_ref()?)?;
        Some(Command::LoadRefs {
            environment_id: draft.environment_id.clone(),
            cwd: project.workspace_root.clone(),
            query: String::new(),
            cursor: 0,
        })
    }

    /// The model and mode a thread starts with: the project's last pick, else the user's default
    /// model, else what the open thread has, else the machine's first model.
    pub(super) fn initial_selection(
        &self,
        project: Option<&ProjectId>,
        environment: &EnvironmentId,
    ) -> (ModelSelection, RuntimeMode) {
        let inherited = self.selected().and_then(|id| self.composer_selection(id));
        let remembered = project
            .and_then(|p| self.last_model.get(p))
            .or(self.default_model.as_ref())
            .cloned();
        match (remembered, inherited) {
            (Some(model), Some((_, mode))) => (model, mode),
            (Some(model), None) => (model, RuntimeMode::default()),
            (None, Some(selection)) => selection,
            (None, None) => (
                self.catalog_of_environment(environment)
                    .default_selection()
                    .unwrap_or_else(super::default_model),
                RuntimeMode::default(),
            ),
        }
    }

    // ---- the pickers ---------------------------------------------------------------

    /// The machines this draft can run on: every connected one with a checkout of the same
    /// repository (each with its own folder), or, with no project, one that keeps "No project"
    /// threads.
    pub fn draft_machines(&self) -> Vec<MachineChoice> {
        let Some(draft) = &self.new_draft else {
            return Vec::new();
        };
        let Some(project) = draft.project_id.as_ref().and_then(|id| self.project(id)) else {
            return self
                .connected_environments()
                .into_iter()
                .filter(|e| e.scratch_root.is_some())
                .map(|e| MachineChoice {
                    environment_id: e.id.clone(),
                    label: e.label.clone(),
                    path: None,
                    selected: e.id == draft.environment_id,
                })
                .collect();
        };
        let key = project_group_key(project);
        let members: Vec<&Project> = self
            .project_groups()
            .into_iter()
            .find(|members| members.iter().any(|p| project_group_key(p) == key))
            .unwrap_or_default();
        self.connected_environments()
            .into_iter()
            .filter_map(|e| {
                let member = Self::member_on(&members, &e.id, draft.project_id.as_ref())?;
                Some(MachineChoice {
                    environment_id: e.id.clone(),
                    label: e.label.clone(),
                    path: Some(member.workspace_root.clone()),
                    selected: e.id == draft.environment_id,
                })
            })
            .collect()
    }

    /// Moves the draft to the same repository on another machine, keeping the message, its
    /// attachments, the runtime mode and a workspace the user picked.
    pub fn set_draft_machine(&mut self, environment_id: &EnvironmentId) -> SelectionOutcome {
        let Some(target) = self.target_on_machine(environment_id) else {
            return SelectionOutcome::default();
        };
        // Taken out first, so that nothing is set aside.
        let Some(mut moved) = self.new_draft.take() else {
            return SelectionOutcome::default();
        };
        let mut outcome = self.start_draft(target);
        // The same message goes on: its text, caret and focus stay as they are.
        outcome.composer_retargeted = false;
        if let Some(draft) = &mut self.new_draft {
            draft.text = std::mem::take(&mut moved.text);
            draft.branch_name = std::mem::take(&mut moved.branch_name);
            // A draft set aside on that machine keeps its files unless this one brings some.
            if !moved.attachments.is_empty() {
                draft.attachments = moved.attachments;
            }
            draft.runtime_mode = moved.runtime_mode;
            draft.surface = moved.surface.or(draft.surface);
            if moved.workspace == WorkspaceMode::ExistingWorktree {
                draft.workspace = WorkspaceMode::CurrentCheckout;
                draft.workspace_explicit = false;
                draft.existing_worktree = None;
                draft.worktree_read = None;
            } else if moved.workspace_explicit && moved.workspace != WorkspaceMode::PreviousWorktree
            {
                draft.workspace = moved.workspace;
                draft.workspace_explicit = true;
            }
        }
        outcome
    }

    /// The open draft's target on another machine, if there is one.
    fn target_on_machine(&self, environment_id: &EnvironmentId) -> Option<DraftTarget> {
        let draft = self.new_draft.as_ref()?;
        if &draft.environment_id == environment_id {
            return None;
        }
        Some(match &draft.project_id {
            Some(_) => {
                let machine = self
                    .draft_machines()
                    .into_iter()
                    .find(|m| &m.environment_id == environment_id)?;
                let project = self.project_groups().into_iter().flatten().find(|p| {
                    &p.environment_id == environment_id
                        && Some(&p.workspace_root) == machine.path.as_ref()
                })?;
                DraftTarget::Project(project.id.clone())
            }
            None => DraftTarget::NoProject(environment_id.clone()),
        })
    }

    /// The project's most recently used worktree: where "Previous worktree" goes.
    fn previous_worktree(&self) -> Option<(String, Option<String>)> {
        let project = self.new_draft.as_ref()?.project_id.as_ref()?;
        self.threads
            .values()
            .filter(|t| &t.project_id == project && !t.archived && self.is_listed(t))
            .filter_map(|t| Some((t, t.worktree_path.clone()?)))
            .max_by(|(a, _), (b, _)| a.updated_at.cmp(&b.updated_at).then(b.id.cmp(&a.id)))
            .map(|(t, path)| (path, t.branch.clone()))
    }

    /// What the workspace picker lists: none for "No project" (and for a folder that is not a
    /// git repository, only its checkout).
    pub fn draft_workspace_options(&self) -> Vec<WorkspaceOption> {
        let Some(draft) = &self.new_draft else {
            return Vec::new();
        };
        if draft.project_id.is_none() {
            return Vec::new();
        }
        let option = |mode, label: &str, detail: Option<String>| WorkspaceOption {
            mode,
            label: label.to_owned(),
            detail,
            selected: draft.workspace == mode,
        };
        let mut options = vec![option(
            WorkspaceMode::CurrentCheckout,
            "Current checkout",
            None,
        )];
        if draft.refs.as_ref().is_none_or(|r| r.is_repo) {
            options.push(option(WorkspaceMode::NewWorktree, "New worktree", None));
            if let Some((path, branch)) = self.previous_worktree() {
                options.push(option(
                    WorkspaceMode::PreviousWorktree,
                    "Previous worktree",
                    Some(branch.unwrap_or(path)),
                ));
            }
        }
        if draft.refs.as_ref().is_some_and(|r| r.is_repo) {
            options.push(option(
                WorkspaceMode::ExistingWorktree,
                "Existing worktree…",
                None,
            ));
        }
        options
    }

    /// The user's pick: remembered for the project's next draft.
    pub fn set_draft_workspace(&mut self, mode: WorkspaceMode) {
        let allowed = self
            .draft_workspace_options()
            .iter()
            .any(|o| o.mode == mode);
        if !allowed || mode == WorkspaceMode::ExistingWorktree {
            return;
        }
        let key = self.draft_project().map(project_group_key);
        if let Some(draft) = &mut self.new_draft {
            draft.workspace = mode;
            draft.existing_worktree = None;
            draft.worktree_read = None;
            draft.workspace_explicit = true;
        }
        if let Some(key) = key {
            self.last_workspace.insert(key, mode);
        }
    }

    fn draft_project(&self) -> Option<&Project> {
        self.project(self.new_draft.as_ref()?.project_id.as_ref()?)
    }

    /// The branch picker: where a new worktree starts from, or (current checkout) the checked-out
    /// branch. `None` when there is nothing to show.
    pub fn draft_branch_picker(&self) -> Option<BranchPicker> {
        let draft = self.new_draft.as_ref()?;
        let fixed = |label: String| BranchPicker {
            label,
            editable: false,
            choices: Vec::new(),
            start_from_origin: false,
            query: String::new(),
            has_more: false,
            loading: false,
            total: None,
            error: None,
        };
        if draft.workspace == WorkspaceMode::PreviousWorktree {
            let (_, branch) = self.previous_worktree()?;
            return Some(fixed(branch?));
        }
        if let Some(pick) = &draft.existing_worktree {
            return Some(fixed(pick.branch.clone()));
        }
        let refs = draft.refs.as_ref().filter(|r| r.is_repo)?;
        match draft.workspace {
            WorkspaceMode::NewWorktree => {
                let base = draft_base(draft, refs);
                let remote = base
                    .and_then(|name| refs.refs.iter().find(|r| r.name == name))
                    .is_some_and(|r| r.is_remote);
                let label = match base {
                    None => "Select ref".to_owned(),
                    Some(name) if draft.start_from_origin && !remote => {
                        format!("From {name} (remote)")
                    }
                    Some(name) => format!("From {name}"),
                };
                let query = draft
                    .branch_search
                    .as_ref()
                    .map(|s| s.query.clone())
                    .unwrap_or_default();
                let shown = match &draft.branch_search {
                    Some(search) => search.results.as_ref(),
                    None => Some(refs),
                };
                Some(BranchPicker {
                    label,
                    editable: true,
                    choices: shown
                        .map(|list| {
                            list.refs
                                .iter()
                                .map(|r| BranchChoice {
                                    name: r.name.clone(),
                                    is_remote: r.is_remote,
                                    selected: Some(r.name.as_str()) == base,
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    start_from_origin: draft.start_from_origin,
                    query,
                    has_more: shown.is_some_and(|l| l.next_cursor.is_some()),
                    loading: draft.is_loading_refs(),
                    total: shown.map(|l| l.total_count),
                    error: draft.refs_error.clone(),
                })
            }
            WorkspaceMode::CurrentCheckout => Some(fixed(refs.current()?.name.clone())),
            WorkspaceMode::PreviousWorktree | WorkspaceMode::ExistingWorktree => None,
        }
    }

    /// The text of the picker's search box changed. The machine is asked for the matching refs;
    /// an empty query goes back to the project's own list.
    pub fn set_draft_branch_query(&mut self, query: &str) -> Option<Command> {
        let query = query.trim();
        let Some(Command::LoadRefs {
            environment_id,
            cwd,
            ..
        }) = self.refs_command()
        else {
            return None;
        };
        let draft = self.new_draft.as_mut()?;
        let current = draft
            .branch_search
            .as_ref()
            .map_or("", |s| s.query.as_str());
        if current == query {
            return None;
        }
        draft.refs_error = None;
        if query.is_empty() {
            draft.branch_search = None;
            // A search's answers are no longer wanted; the project list's own page stays awaited.
            draft.refs_pending.retain(|(q, _)| q.is_empty());
            return None;
        }
        draft.branch_search = Some(BranchSearch {
            query: query.to_owned(),
            results: None,
        });
        draft.refs_pending.push((query.to_owned(), 0));
        Some(Command::LoadRefs {
            environment_id,
            cwd,
            query: query.to_owned(),
            cursor: 0,
        })
    }

    /// The picker scrolled to its end: asks for the next page of what it lists.
    pub fn load_more_draft_refs(&mut self) -> Option<Command> {
        let Some(Command::LoadRefs {
            environment_id,
            cwd,
            ..
        }) = self.refs_command()
        else {
            return None;
        };
        let draft = self.new_draft.as_mut()?;
        if draft.is_loading_refs() {
            return None;
        }
        let (query, list) = match &draft.branch_search {
            Some(search) => (search.query.clone(), search.results.as_ref()?),
            None => (String::new(), draft.refs.as_ref()?),
        };
        let cursor = list.next_cursor?;
        draft.refs_pending.push((query.clone(), cursor));
        draft.refs_error = None;
        Some(Command::LoadRefs {
            environment_id,
            cwd,
            query,
            cursor,
        })
    }

    /// The user's pick: remembered for the project's next draft.
    pub fn set_draft_base_branch(&mut self, name: &str) {
        let key = self.draft_project().map(project_group_key);
        if let Some(draft) = &mut self.new_draft {
            draft.base_branch = Some(name.to_owned());
        }
        if let Some(key) = key {
            self.last_base_branch.insert(key, name.to_owned());
        }
    }

    pub fn draft_branch_name_applies(&self) -> bool {
        self.new_draft.as_ref().is_some_and(|draft| {
            draft.project_id.is_some()
                && draft.workspace == WorkspaceMode::NewWorktree
                && draft.refs.as_ref().is_some_and(|refs| refs.is_repo)
        })
    }

    pub fn set_draft_branch_name(&mut self, name: &str) {
        if self.draft_branch_name_applies()
            && let Some(draft) = &mut self.new_draft
            && draft.launching.is_none()
        {
            draft.branch_name = name.to_owned();
        }
    }

    /// Matches T3's sanitizeNewRefName. Git allows Unicode whitespace in a ref.
    pub fn draft_effective_branch_name(&self) -> Option<String> {
        if !self.draft_branch_name_applies() {
            return None;
        }
        let name = &self.new_draft.as_ref()?.branch_name;
        let normalized = name
            .split([' ', '\t', '\n', '\r', '\x0b', '\x0c'])
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        (!normalized.is_empty()).then_some(normalized)
    }

    pub fn set_draft_start_from_origin(&mut self, on: bool) {
        if let Some(draft) = &mut self.new_draft {
            draft.start_from_origin = on;
        }
    }

    pub(super) fn apply_refs(
        &mut self,
        environment_id: &EnvironmentId,
        cwd: &str,
        query: &str,
        cursor: u64,
        result: Result<RefList, String>,
    ) -> Option<Command> {
        let Some(Command::LoadRefs {
            environment_id: wanted_env,
            cwd: wanted_cwd,
            ..
        }) = self.refs_command()
        else {
            return None;
        };
        if &wanted_env != environment_id || wanted_cwd != cwd {
            return None;
        }
        let draft = self.new_draft.as_mut()?;
        let searching = draft.branch_search.as_ref().map(|s| s.query.as_str());
        if query.is_empty() {
            let awaited = draft.finish_refs(query, cursor);
            let restore_selection = cursor == 0
                && awaited
                && draft.recheck_worktree
                && draft.existing_worktree.is_some()
                && draft.worktree_read.is_none();
            let page = match result {
                Ok(page) => page,
                Err(_) if restore_selection => return self.read_draft_worktrees(false),
                // A folder the machine cannot read refs from is treated as no repository.
                Err(_) if cursor == 0 => RefList::default(),
                Err(message) => {
                    // Only the list on show has anything to say about it.
                    if awaited && draft.branch_search.is_none() {
                        draft.refs_error = Some(message);
                    }
                    return None;
                }
            };
            if cursor == 0 {
                if !page.is_repo {
                    draft.workspace = WorkspaceMode::CurrentCheckout;
                    draft.existing_worktree = None;
                    draft.worktree_read = None;
                    draft.recheck_worktree = false;
                }
                // A remembered base branch this repository does not have is forgotten (when the
                // whole list is in hand, so it cannot be hiding on a later page).
                if page.next_cursor.is_none()
                    && let Some(base) = &draft.base_branch
                    && !page.refs.iter().any(|r| &r.name == base)
                {
                    draft.base_branch = None;
                }
                draft.refs = Some(page);
                if restore_selection && draft.existing_worktree.is_some() {
                    return self.read_draft_worktrees(false);
                }
            } else if let Some(list) = &mut draft.refs
                && list.refs.len() as u64 == cursor
            {
                list.append(page);
            }
        } else if searching == Some(query) {
            draft.finish_refs(query, cursor);
            match result {
                Ok(page) => {
                    if let Some(search) = &mut draft.branch_search {
                        match &mut search.results {
                            Some(list) if cursor > 0 && list.refs.len() as u64 == cursor => {
                                list.append(page)
                            }
                            slot if cursor == 0 => *slot = Some(page),
                            _ => {}
                        }
                    }
                }
                Err(message) => draft.refs_error = Some(message),
            }
        }
        None
    }

    // ---- sending -------------------------------------------------------------------

    /// What the draft's workspace choice asks the server for, or `None` while it cannot be
    /// resolved (a new worktree with no base branch known yet).
    fn draft_workspace_plan(&self) -> Option<WorkspacePlan> {
        let draft = self.new_draft.as_ref()?;
        if draft.project_id.is_none() {
            return Some(WorkspacePlan::Root { branch: None });
        }
        match draft.workspace {
            WorkspaceMode::CurrentCheckout => Some(WorkspacePlan::Root {
                branch: draft
                    .refs
                    .as_ref()
                    .and_then(RefList::current)
                    .map(|r| r.name.clone()),
            }),
            WorkspaceMode::NewWorktree => {
                let refs = draft.refs.as_ref()?;
                Some(WorkspacePlan::Worktree {
                    base_ref: draft_base(draft, refs)?.to_owned(),
                    branch: self.draft_effective_branch_name(),
                    start_from_origin: draft.start_from_origin,
                })
            }
            WorkspaceMode::ExistingWorktree => {
                if draft.recheck_worktree {
                    return None;
                }
                let pick = draft.existing_worktree.as_ref()?;
                Some(WorkspacePlan::ExistingWorktree {
                    worktree_path: pick.path.clone(),
                    branch: Some(pick.branch.clone()),
                })
            }
            WorkspaceMode::PreviousWorktree => {
                let (worktree_path, branch) = self.previous_worktree()?;
                Some(WorkspacePlan::ExistingWorktree {
                    worktree_path,
                    branch,
                })
            }
        }
    }

    pub(super) fn draft_can_send(&self) -> bool {
        // Its CLI can open at an empty prompt.
        let in_terminal = self.draft_surface() == Some(Surface::Terminal);
        self.new_draft.as_ref().is_some_and(|d| {
            d.launching.is_none()
                && !d
                    .refs_pending
                    .iter()
                    .any(|(query, cursor)| query.is_empty() && *cursor == 0)
                && (!d.text.trim().is_empty() || !d.attachments.is_empty() || in_terminal)
                && self.draft_surface_problem().is_none()
                && self.draft_workspace_plan().is_some()
        })
    }

    /// The first send: the thread is created (and, in a new worktree, prepared) by the server.
    /// The draft stays up, and the thread is opened when the server reports it.
    pub(super) fn submit_draft(&mut self) -> Option<Command> {
        if !self.draft_can_send() {
            return None;
        }
        let workspace = self.draft_workspace_plan()?;
        let surface = self.draft_surface().unwrap_or_default();
        let draft = self.new_draft.as_mut()?;
        let thread_id = ThreadId::new(uuid::Uuid::new_v4().to_string());
        if surface == Surface::Terminal {
            self.terminal_threads.launch(&thread_id);
        }
        draft.launching = Some(thread_id.clone());
        draft.error = None;
        // Kept until the server has the thread: a refused launch leaves the draft to resend.
        let attachments = draft.attachments.outgoing();
        let command = Command::LaunchThread {
            thread_id,
            message_id: ItemId::new(uuid::Uuid::new_v4().to_string()),
            environment_id: draft.environment_id.clone(),
            target: match &draft.project_id {
                Some(project) => LaunchTarget::Project(project.clone()),
                None => LaunchTarget::NoProject,
            },
            text: draft.text.trim().to_owned(),
            model: draft.model.clone(),
            runtime_mode: draft.runtime_mode,
            workspace,
            attachments,
            surface,
        };
        Some(command)
    }

    /// The server reported `shell`: when it is the thread the draft launched, open it.
    pub(super) fn finish_launch(
        &mut self,
        shell: &ThreadShell,
        now: DateTime<Utc>,
    ) -> Option<SelectionOutcome> {
        self.forget_launched_stash(shell);
        let launching = self.new_draft.as_ref()?.launching.as_ref()?;
        if *launching != shell.id {
            return None;
        }
        self.expand_project_group(&shell.project_id);
        let to = Destination::of(Some(shell.id.clone()), now);
        // Discarded, not set aside: a launching draft would count as worth keeping.
        Some(self.move_selection(to, OpenDraft::Discard, Cause::User))
    }

    /// The server reported `shell`: a set-aside draft that launched it is done with.
    pub(super) fn forget_launched_stash(&mut self, shell: &ThreadShell) {
        self.stashed_drafts
            .retain(|_, d| d.launching.as_ref() != Some(&shell.id));
    }

    /// A launch the server refused: the draft stays, with the reason.
    pub(super) fn fail_launch(&mut self, thread_id: &ThreadId, message: String) {
        for draft in self
            .new_draft
            .iter_mut()
            .chain(self.stashed_drafts.values_mut())
        {
            if draft.launching.as_ref() == Some(thread_id) {
                draft.launching = None;
                draft.error = Some(message.clone());
            }
        }
    }

    /// Drops the draft when the machine or project it was for is gone.
    pub(super) fn drop_orphaned_draft(&mut self) {
        let orphaned = self.new_draft.as_ref().is_some_and(|d| {
            self.environment(&d.environment_id).is_none()
                || d.project_id
                    .as_ref()
                    .is_some_and(|p| self.project(p).is_none())
        });
        if orphaned {
            self.new_draft = None;
        }
        let stale: Vec<String> = self
            .stashed_drafts
            .iter()
            .filter(|(_, d)| !self.draft_is_valid(d))
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale {
            self.stashed_drafts.remove(&key);
        }
    }
}

/// What a group of checkouts is called: their shared name, else the repository's.
fn group_title(members: &[&Project], target: &Project) -> String {
    let same_name = members.iter().all(|p| p.name == target.name);
    if same_name {
        return target.name.clone();
    }
    members
        .iter()
        .find_map(|p| p.repository_name.clone())
        .unwrap_or_else(|| target.name.clone())
}

/// The base branch a new worktree starts from: the picked one, else the default.
fn draft_base<'a>(draft: &'a NewThreadDraft, refs: &'a RefList) -> Option<&'a str> {
    draft
        .base_branch
        .as_deref()
        .or_else(|| refs.default_base().map(|r| r.name.as_str()))
}

#[cfg(test)]
mod tests;
