//! "Add project": turning a typed or picked folder into a project on an environment, the way
//! T3's web client does (`CommandPalette.tsx` `handleAddProjectForEnvironment`): the folder's
//! name becomes the title, a folder that already is a project opens that project instead, and
//! the new project is opened with a fresh thread once the server reports it.

use chrono::{DateTime, Utc};

use super::selection::{Cause, Destination, OpenDraft, SelectionOutcome};
use super::sidebar::project_group_key;
use super::{
    AppState, Command, ConnectionState, DraftTarget, EnvironmentId, EnvironmentKind, Project,
    ProjectId,
};

/// What adding a folder did.
// `Command` carries a whole thread launch, so the two-command variant is the large one; this is
// built once per add, not stored.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub enum AddProject {
    /// The folder already is a project here: its latest thread is selected, or a new-thread
    /// draft is open when it has none. Adding an archived project's folder brings the project
    /// back. The selection outcome holds the commands for both.
    Existing,
    /// Send this command. The project opens (with a new-thread draft) once the server reports it.
    Creating(Command),
}

pub(super) struct PendingProjectWorkspace {
    pub(super) workspace_id: Option<String>,
    /// The key assigned on the first report if repository identity was still unknown.
    title_key: Option<String>,
}

impl AppState {
    /// The connected environments, this computer's first.
    pub fn connected_environments(&self) -> Vec<&super::Environment> {
        let mut envs: Vec<&super::Environment> = self
            .environments
            .iter()
            .filter(|e| e.connection == ConnectionState::Connected)
            .collect();
        envs.sort_by_key(|e| e.kind != EnvironmentKind::Local);
        envs
    }

    /// Where "Add project" goes when the user has not said: the first connected environment.
    pub fn add_project_target(&self) -> Option<EnvironmentId> {
        self.connected_environments().first().map(|e| e.id.clone())
    }

    /// Adds the folder `raw_path` (as typed or picked) to `environment_id`.
    ///
    /// `Err` carries what to tell the user. A relative `./` or `../` path is resolved against
    /// the selected thread's project when it is in the same environment, as T3 does.
    pub fn add_project(
        &mut self,
        environment_id: &EnvironmentId,
        raw_path: &str,
        now: DateTime<Utc>,
    ) -> (Result<AddProject, String>, SelectionOutcome) {
        let mut outcome = SelectionOutcome::default();
        let added = self.add_project_folder(environment_id, raw_path, now, &mut outcome);
        (added, outcome)
    }

    fn add_project_folder(
        &mut self,
        environment_id: &EnvironmentId,
        raw_path: &str,
        now: DateTime<Utc>,
        outcome: &mut SelectionOutcome,
    ) -> Result<AddProject, String> {
        let Some(environment) = self.environments.iter().find(|e| &e.id == environment_id) else {
            return Err("The selected environment is not connected.".into());
        };
        if environment.connection != ConnectionState::Connected {
            return Err(format!("{} is not connected.", environment.label));
        }
        let current_root = self
            .selected_thread()
            .and_then(|t| self.project(&t.project_id))
            .filter(|p| &p.environment_id == environment_id)
            .map(|p| p.workspace_root.as_str());
        let path = resolve_project_path(raw_path, current_root)?;

        if let Some(existing) = self.find_project_by_path(environment_id, &path) {
            let project_id = existing.id.clone();
            let archived = existing.archived;
            let latest = self
                .threads
                .values()
                .filter(|t| t.project_id == project_id && !t.archived && self.is_listed(t))
                .max_by(|a, b| a.updated_at.cmp(&b.updated_at).then(b.id.cmp(&a.id)))
                .map(|t| t.id.clone());
            // Unarchived at once: the project is about to be opened.
            let unarchive = if archived {
                if let Some(project) = self.projects.iter_mut().find(|p| p.id == project_id) {
                    project.archived = false;
                }
                Some(Command::SetProjectArchived {
                    project_id: project_id.clone(),
                    archived: false,
                })
            } else {
                None
            };
            *outcome = match latest {
                Some(thread) => {
                    self.expand_project_group(&project_id);
                    let to = Destination::of(Some(thread), now);
                    self.move_selection(to, OpenDraft::SetAside, Cause::User)
                }
                None => self.start_draft(DraftTarget::Project(project_id)),
            };
            if let Some(unarchive) = unarchive {
                outcome.commands.insert(0, unarchive);
            }
            return Ok(AddProject::Existing);
        }

        let project_id = ProjectId::new(uuid::Uuid::new_v4().to_string());
        self.pending_project = Some(project_id.clone());
        self.pending_project_workspaces.insert(
            (environment_id.clone(), project_id.clone()),
            PendingProjectWorkspace {
                workspace_id: self.active_workspace().map(str::to_owned),
                title_key: None,
            },
        );
        Ok(AddProject::Creating(Command::CreateProject {
            environment_id: environment_id.clone(),
            project_id,
            title: project_title(&path),
            workspace_root: path,
        }))
    }

    /// The project on `environment_id` whose folder is `path`.
    pub fn find_project_by_path(
        &self,
        environment_id: &EnvironmentId,
        path: &str,
    ) -> Option<&Project> {
        let wanted = comparable(path);
        self.projects
            .iter()
            .filter(|p| &p.environment_id == environment_id)
            .find(|p| comparable(&p.workspace_root) == wanted)
    }

    /// Stops waiting to open the project being created (the user closed the dialog): it still
    /// appears in the sidebar, but nothing is opened on the user's behalf.
    pub fn forget_pending_project(&mut self) {
        self.pending_project = None;
    }

    /// Clears the pending project once it is in the list, handing back its id.
    pub(super) fn take_pending_project_if_present(&mut self) -> Option<ProjectId> {
        let pending = self.pending_project.as_ref()?;
        if self.projects.iter().any(|p| &p.id == pending) {
            self.pending_project.take()
        } else {
            None
        }
    }

    fn observe_project_membership(&mut self, project: &Project, assign_external: bool) -> bool {
        let key = (project.environment_id.clone(), project.id.clone());
        let unseen = self.seen_projects.insert(key.clone());
        if let Some(mut pending) = self.pending_project_workspaces.remove(&key) {
            let Some(workspace) = pending.workspace_id.as_deref() else {
                return false;
            };
            // A move or unassignment since the title was reported takes precedence.
            if pending
                .title_key
                .as_ref()
                .is_some_and(|title_key| self.project_workspace(title_key) != Some(workspace))
            {
                return false;
            }
            let group_key = project_group_key(project);
            let changed = (pending.title_key.is_none() || project.repository_key.is_some())
                && self.assign_project_workspace(&group_key, Some(workspace));
            if project.repository_key.is_none() {
                pending.title_key = Some(group_key);
                self.pending_project_workspaces.insert(key, pending);
            }
            return changed;
        }
        if unseen
            && assign_external
            && let Some(workspace) = self.active_workspace().map(str::to_owned)
        {
            let group_key = project_group_key(project);
            // Another checkout can join a group whose membership the user already chose.
            return self.project_workspace(&group_key).is_none()
                && self.assign_project_workspace(&group_key, Some(&workspace));
        }
        false
    }

    pub(super) fn refresh_snapshot_project_workspaces(&mut self, projects: &[Project]) -> bool {
        let mut changed = false;
        for project in projects {
            let reconnect = self
                .received_project_lists
                .contains(&project.environment_id);
            changed |= self.observe_project_membership(project, reconnect);
        }
        let updates = projects.iter().filter_map(|next| {
            self.projects
                .iter()
                .find(|previous| previous.id == next.id)
                .map(|previous| (previous, next))
        });
        changed
            | self
                .workspace_preferences
                .rekey_title_memberships(updates, projects)
    }

    pub(super) fn upsert_project(&mut self, project: Project, assign_external: bool) -> bool {
        let changed = self.observe_project_membership(&project, assign_external);
        let Some(index) = self.projects.iter().position(|p| p.id == project.id) else {
            self.projects.push(project);
            return changed;
        };
        let previous = std::mem::replace(&mut self.projects[index], project);
        changed
            | self
                .workspace_preferences
                .rekey_title_memberships([(&previous, &self.projects[index])], &self.projects)
    }
}

fn is_separator(c: char) -> bool {
    c == '/' || c == '\\'
}

/// `path` without trailing separators (a bare root stays as it is).
fn trim_trailing_separators(path: &str) -> &str {
    let trimmed = path.trim_end_matches(is_separator);
    if trimmed.is_empty() && !path.is_empty() {
        &path[..1]
    } else {
        trimmed
    }
}

pub(crate) fn comparable(path: &str) -> String {
    trim_trailing_separators(path.trim()).to_owned()
}

/// A folder's name: the last non-empty segment of its path (T3's `inferProjectTitleFromPath`).
pub fn project_title(path: &str) -> String {
    let path = trim_trailing_separators(path.trim());
    path.rsplit(is_separator)
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
        .to_owned()
}

fn is_windows_absolute(path: &str) -> bool {
    let mut chars = path.chars();
    let drive = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.next() == Some(':')
        && chars.next().is_some_and(is_separator);
    drive || path.starts_with("\\\\")
}

fn is_explicit_relative(path: &str) -> bool {
    matches!(path, "." | "..")
        || path.starts_with("./")
        || path.starts_with("../")
        || path.starts_with(".\\")
        || path.starts_with("..\\")
}

/// The path to send for what the user typed: absolute (or `~`-relative, which the server
/// expands), without trailing separators. `./` and `../` resolve against `current_root`.
pub fn resolve_project_path(raw: &str, current_root: Option<&str>) -> Result<String, String> {
    let path = raw.trim();
    if path.is_empty() {
        return Err("Enter the path of a folder.".into());
    }
    if is_explicit_relative(path) {
        let Some(root) = current_root.filter(|r| r.starts_with('/')) else {
            return Err("Relative paths require an active project.".into());
        };
        let mut segments: Vec<&str> = root.split('/').filter(|s| !s.is_empty()).collect();
        for segment in path.split(is_separator).filter(|s| !s.is_empty()) {
            match segment {
                "." => {}
                ".." => {
                    segments.pop();
                }
                other => segments.push(other),
            }
        }
        return Ok(format!("/{}", segments.join("/")));
    }
    if path.starts_with('/') || path == "~" || path.starts_with("~/") || is_windows_absolute(path) {
        return Ok(trim_trailing_separators(path).to_owned());
    }
    Err("Enter an absolute path, or one starting with ~/.".into())
}
