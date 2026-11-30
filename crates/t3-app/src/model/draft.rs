//! The "new thread" draft: the page T3's web client shows before a thread exists.
//!
//! Starting a thread picks where it will live (a project on a machine, or no project) and opens
//! a draft: a composer plus pickers for the machine, the workspace (current checkout, a new
//! worktree, the project's previous worktree), the worktree's base branch and the runtime mode.
//! Nothing exists on the server until the first send, which becomes one
//! [`Command::LaunchThread`] (`orchestration.launchThread`) carrying those choices.

use super::projects::comparable;
use super::{
    AppState, Command, ConnectionState, Environment, EnvironmentId, EnvironmentKind, ItemId,
    ModelSelection, Project, ProjectId, RuntimeMode, ThreadId, ThreadShell, palette,
};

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
}

/// A project's refs as its machine reported them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefList {
    pub is_repo: bool,
    pub has_primary_remote: bool,
    pub refs: Vec<GitRef>,
}

impl RefList {
    /// The branch a new worktree starts from unless told otherwise: the default, else the current.
    fn default_base(&self) -> Option<&GitRef> {
        self.refs
            .iter()
            .find(|r| r.is_default)
            .or_else(|| self.refs.iter().find(|r| r.current))
    }

    fn current(&self) -> Option<&GitRef> {
        self.refs.iter().find(|r| r.current && !r.is_remote)
    }
}

/// The new-thread page's state.
#[derive(Clone, Debug, PartialEq)]
pub struct NewThreadDraft {
    pub environment_id: EnvironmentId,
    /// `None`: no project.
    pub project_id: Option<ProjectId>,
    pub text: String,
    pub model: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub workspace: WorkspaceMode,
    /// The base branch picked for a new worktree; the project's default branch until then.
    pub base_branch: Option<String>,
    pub start_from_origin: bool,
    /// The project's refs, once its machine has answered.
    pub refs: Option<RefList>,
    /// The thread being created for the message just sent.
    pub launching: Option<ThreadId>,
    /// Why the last send failed.
    pub error: Option<String>,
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
    pub choices: Vec<BranchChoice>,
    pub start_from_origin: bool,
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

    /// The rows of the project chooser: the current project first, then the others by recent
    /// activity, with "No project" right after the current one.
    pub fn new_thread_choices(&self) -> Vec<NewThreadChoice> {
        let current = self.current_target();
        let mut projects: Vec<&Project> = self
            .projects
            .iter()
            .filter(|p| !self.is_scratch(p))
            .filter(|p| {
                self.environment(&p.environment_id)
                    .is_some_and(|e| e.connection == ConnectionState::Connected)
            })
            .collect();
        let activity = |p: &Project| {
            self.threads
                .values()
                .filter(|t| t.project_id == p.id)
                .map(|t| t.updated_at)
                .max()
        };
        let local = |p: &Project| {
            self.environment(&p.environment_id)
                .is_none_or(|e| e.kind != EnvironmentKind::Local)
        };
        let is_current =
            |p: &Project| current.as_ref() == Some(&DraftTarget::Project(p.id.clone()));
        projects.sort_by(|a, b| {
            is_current(b)
                .cmp(&is_current(a))
                .then(local(a).cmp(&local(b)))
                .then(activity(b).cmp(&activity(a)))
                .then(a.name.cmp(&b.name))
        });
        let mut choices: Vec<NewThreadChoice> = projects
            .iter()
            .enumerate()
            .map(|(ix, project)| {
                let current = is_current(project);
                let machine = self
                    .environment(&project.environment_id)
                    .map(|e| e.label.as_str())
                    .unwrap_or_default();
                NewThreadChoice {
                    target: DraftTarget::Project(project.id.clone()),
                    title: project.name.clone(),
                    subtitle: format!(
                        "{}{machine} · {}",
                        if current { "Current · " } else { "" },
                        project.workspace_root
                    ),
                    current,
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
    pub fn start_draft(&mut self, target: DraftTarget) -> Option<Command> {
        let (environment_id, project_id) = match target {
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
        };
        let (model, runtime_mode) = self.initial_selection(project_id.as_ref(), &environment_id);
        if let Some(project) = &project_id {
            self.collapsed.remove(project);
        }
        self.selected = None;
        self.new_draft = Some(NewThreadDraft {
            environment_id,
            project_id,
            text: String::new(),
            model,
            runtime_mode,
            workspace: WorkspaceMode::default(),
            base_branch: None,
            start_from_origin: true,
            refs: None,
            launching: None,
            error: None,
        });
        self.refs_command()
    }

    /// Closes the new-thread page without sending anything.
    pub fn discard_draft(&mut self) {
        self.new_draft = None;
    }

    fn refs_command(&self) -> Option<Command> {
        let draft = self.new_draft.as_ref()?;
        let project = self.project(draft.project_id.as_ref()?)?;
        Some(Command::LoadRefs {
            environment_id: draft.environment_id.clone(),
            cwd: project.workspace_root.clone(),
        })
    }

    /// The model and mode a thread starts with: the project's last pick, else the user's default
    /// model, else what the open thread has, else the machine's first model.
    pub(super) fn initial_selection(
        &self,
        project: Option<&ProjectId>,
        environment: &EnvironmentId,
    ) -> (ModelSelection, RuntimeMode) {
        let inherited = self
            .selected
            .as_ref()
            .and_then(|id| self.composer_selection(id));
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

    /// The machines this draft can run on: every connected one with a project of the same name
    /// (or, with no project, one that keeps "No project" threads).
    pub fn draft_machines(&self) -> Vec<MachineChoice> {
        let Some(draft) = &self.new_draft else {
            return Vec::new();
        };
        let name = draft
            .project_id
            .as_ref()
            .and_then(|id| self.project(id))
            .map(|p| p.name.as_str());
        self.connected_environments()
            .into_iter()
            .filter(|e| match name {
                Some(name) => self
                    .projects
                    .iter()
                    .any(|p| p.environment_id == e.id && p.name == name),
                None => e.scratch_root.is_some(),
            })
            .map(|e| MachineChoice {
                environment_id: e.id.clone(),
                label: e.label.clone(),
                selected: e.id == draft.environment_id,
            })
            .collect()
    }

    /// Moves the draft to the same project on another machine.
    pub fn set_draft_machine(&mut self, environment_id: &EnvironmentId) -> Option<Command> {
        let draft = self.new_draft.as_ref()?;
        if &draft.environment_id == environment_id {
            return None;
        }
        let target = match &draft.project_id {
            Some(project) => {
                let name = &self.project(project)?.name;
                let there = self
                    .projects
                    .iter()
                    .find(|p| &p.environment_id == environment_id && &p.name == name)?;
                DraftTarget::Project(there.id.clone())
            }
            None => DraftTarget::NoProject(environment_id.clone()),
        };
        let text = draft.text.clone();
        let runtime_mode = draft.runtime_mode;
        let command = self.start_draft(target);
        if let Some(draft) = &mut self.new_draft {
            draft.text = text;
            draft.runtime_mode = runtime_mode;
        }
        command
    }

    /// The project's most recently used worktree: where "Previous worktree" goes.
    pub fn previous_worktree(&self) -> Option<(String, Option<String>)> {
        let project = self.new_draft.as_ref()?.project_id.as_ref()?;
        self.threads
            .values()
            .filter(|t| &t.project_id == project && !t.archived)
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
        options
    }

    pub fn set_draft_workspace(&mut self, mode: WorkspaceMode) {
        let allowed = self
            .draft_workspace_options()
            .iter()
            .any(|o| o.mode == mode);
        if let Some(draft) = &mut self.new_draft
            && allowed
        {
            draft.workspace = mode;
        }
    }

    /// The branch picker: where a new worktree starts from, or (current checkout) the checked-out
    /// branch. `None` when there is nothing to show.
    pub fn draft_branch_picker(&self) -> Option<BranchPicker> {
        let draft = self.new_draft.as_ref()?;
        if draft.workspace == WorkspaceMode::PreviousWorktree {
            let (_, branch) = self.previous_worktree()?;
            return Some(BranchPicker {
                label: branch?,
                editable: false,
                choices: Vec::new(),
                start_from_origin: false,
            });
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
                Some(BranchPicker {
                    label,
                    editable: true,
                    choices: refs
                        .refs
                        .iter()
                        .map(|r| BranchChoice {
                            name: r.name.clone(),
                            is_remote: r.is_remote,
                            selected: Some(r.name.as_str()) == base,
                        })
                        .collect(),
                    start_from_origin: draft.start_from_origin,
                })
            }
            WorkspaceMode::CurrentCheckout => {
                let current = refs.current()?;
                Some(BranchPicker {
                    label: current.name.clone(),
                    editable: false,
                    choices: Vec::new(),
                    start_from_origin: false,
                })
            }
            WorkspaceMode::PreviousWorktree => None,
        }
    }

    pub fn set_draft_base_branch(&mut self, name: &str) {
        if let Some(draft) = &mut self.new_draft {
            draft.base_branch = Some(name.to_owned());
        }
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
        result: Result<RefList, String>,
    ) {
        let wanted = self.refs_command();
        let Some(Command::LoadRefs {
            environment_id: wanted_env,
            cwd: wanted_cwd,
        }) = wanted
        else {
            return;
        };
        if &wanted_env != environment_id || wanted_cwd != cwd {
            return;
        }
        let Some(draft) = &mut self.new_draft else {
            return;
        };
        // A folder the machine cannot read refs from is treated as no repository.
        let list = result.unwrap_or_default();
        if !list.is_repo {
            draft.workspace = WorkspaceMode::CurrentCheckout;
        }
        draft.refs = Some(list);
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
                    start_from_origin: draft.start_from_origin,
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
        self.new_draft.as_ref().is_some_and(|d| {
            d.launching.is_none()
                && !d.text.trim().is_empty()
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
        let draft = self.new_draft.as_mut()?;
        let thread_id = ThreadId::new(uuid::Uuid::new_v4().to_string());
        draft.launching = Some(thread_id.clone());
        draft.error = None;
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
        };
        self.remember_model();
        Some(command)
    }

    /// The server reported `shell`: when it is the thread the draft launched, open it.
    pub(super) fn finish_launch(&mut self, shell: &ThreadShell) -> Option<ThreadId> {
        let launching = self.new_draft.as_ref()?.launching.as_ref()?;
        if *launching != shell.id {
            return None;
        }
        self.new_draft = None;
        self.collapsed.remove(&shell.project_id);
        self.selected = Some(shell.id.clone());
        Some(shell.id.clone())
    }

    /// A launch the server refused: the draft stays, with the reason.
    pub(super) fn fail_launch(&mut self, thread_id: &ThreadId, message: String) {
        if let Some(draft) = &mut self.new_draft
            && draft.launching.as_ref() == Some(thread_id)
        {
            draft.launching = None;
            draft.error = Some(message);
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
    }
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
