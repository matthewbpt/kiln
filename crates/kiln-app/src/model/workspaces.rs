//! The user's local workspaces, with membership shared across repository checkouts.

use std::collections::{HashSet, btree_map::Entry};

use super::sidebar::project_group_key;
use super::{AppState, Project, ProjectWorkspace, WorkspacePreferences};

impl WorkspacePreferences {
    /// A title key can change when a project is renamed or T3 resolves its repository identity.
    pub(super) fn rekey_title_memberships<'a>(
        &mut self,
        updates: impl IntoIterator<Item = (&'a Project, &'a Project)>,
        projects: &[Project],
    ) -> bool {
        if self.assignments.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut old_keys = HashSet::new();
        for (previous, next) in updates {
            if previous.repository_key.is_some()
                || previous.workspace_root != next.workspace_root
                || previous.environment_id != next.environment_id
            {
                continue;
            }
            let old = project_group_key(previous);
            let new = project_group_key(next);
            if old == new {
                continue;
            }
            let Some(workspace) = self.assignments.get(&old).cloned() else {
                continue;
            };
            // The destination group may already have an assignment.
            if let Entry::Vacant(entry) = self.assignments.entry(new) {
                entry.insert(workspace);
                changed = true;
            }
            old_keys.insert(old);
        }
        if !old_keys.is_empty() {
            for project in projects.iter().filter(|p| p.repository_key.is_none()) {
                old_keys.remove(&project_group_key(project));
            }
            for key in old_keys {
                self.assignments.remove(&key);
                changed = true;
            }
        }
        changed
    }
}

fn workspace_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a workspace name.".into());
    }
    Ok(name)
}

impl AppState {
    pub fn workspace_preferences(&self) -> &WorkspacePreferences {
        &self.workspace_preferences
    }

    pub fn restore_workspace_preferences(&mut self, prefs: WorkspacePreferences) {
        self.workspace_preferences = prefs;
    }

    /// Workspaces in display order.
    pub fn workspaces(&self) -> &[ProjectWorkspace] {
        &self.workspace_preferences.ordered
    }

    /// The active workspace id, or `None` for All projects.
    pub fn active_workspace(&self) -> Option<&str> {
        self.workspace_preferences.active.as_deref()
    }

    /// An unknown id selects All projects.
    pub fn set_active_workspace(&mut self, id: Option<&str>) -> bool {
        let prefs = &mut self.workspace_preferences;
        let id = id.filter(|id| prefs.contains(id));
        if prefs.active.as_deref() == id {
            return false;
        }
        prefs.active = id.map(str::to_owned);
        true
    }

    /// Appends a workspace and returns its id.
    pub fn create_workspace(&mut self, name: &str) -> Result<String, String> {
        let name = workspace_name(name)?;
        let id = uuid::Uuid::new_v4().to_string();
        self.workspace_preferences.ordered.push(ProjectWorkspace {
            id: id.clone(),
            name: name.into(),
        });
        Ok(id)
    }

    pub fn rename_workspace(&mut self, id: &str, name: &str) -> Result<bool, String> {
        let name = workspace_name(name)?;
        let Some(workspace) = self
            .workspace_preferences
            .ordered
            .iter_mut()
            .find(|workspace| workspace.id == id)
        else {
            return Err("The workspace no longer exists.".into());
        };
        if workspace.name == name {
            return Ok(false);
        }
        workspace.name = name.into();
        Ok(true)
    }

    pub fn delete_workspace(&mut self, id: &str) -> bool {
        let prefs = &mut self.workspace_preferences;
        if !prefs.contains(id) {
            return false;
        }
        prefs.ordered.retain(|workspace| workspace.id != id);
        prefs.assignments.retain(|_, workspace| workspace != id);
        for pending in self.pending_project_workspaces.values_mut() {
            if pending.workspace_id.as_deref() == Some(id) {
                pending.workspace_id = None;
            }
        }
        if prefs.active.as_deref() == Some(id) {
            prefs.active = None;
        }
        true
    }

    /// Moves a workspace to a zero-based display index.
    pub fn reorder_workspace(&mut self, id: &str, index: usize) -> bool {
        let ordered = &mut self.workspace_preferences.ordered;
        let Some(previous) = ordered.iter().position(|workspace| workspace.id == id) else {
            return false;
        };
        if index >= ordered.len() || index == previous {
            return false;
        }
        let workspace = ordered.remove(previous);
        ordered.insert(index, workspace);
        true
    }

    /// Assigns a project group (see [`super::sidebar::project_group_key`]), or unassigns it
    /// when `workspace_id` is `None`. Returns whether membership changed.
    pub fn assign_project_workspace(
        &mut self,
        group_key: &str,
        workspace_id: Option<&str>,
    ) -> bool {
        let prefs = &mut self.workspace_preferences;
        match workspace_id {
            Some(id)
                if !group_key.trim().is_empty()
                    && prefs.contains(id)
                    && prefs.assignments.get(group_key).map(String::as_str) != Some(id) =>
            {
                prefs.assignments.insert(group_key.into(), id.into());
                true
            }
            Some(_) => false,
            None => prefs.assignments.remove(group_key).is_some(),
        }
    }

    pub fn project_workspace(&self, group_key: &str) -> Option<&str> {
        self.workspace_preferences
            .assignments
            .get(group_key)
            .map(String::as_str)
    }

    /// Counts assigned project groups, including those on unavailable environments.
    pub fn workspace_project_count(&self, id: &str) -> usize {
        self.workspace_preferences
            .assignments
            .values()
            .filter(|workspace| *workspace == id)
            .count()
    }
}
