//! Which environment a scheduled task runs on: where tasks can be created and changed, and what
//! the form's project and model come to on the environment it is set to (T3's
//! `ScheduledTaskEditorDialog` and `scheduledTaskDefaultModel`).

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::catalog::{Catalog, ModelEntry, ProviderInstance};
use super::{
    AppState, ConnectionState, Environment, EnvironmentId, ModelSelection, Project, ProjectId,
    ScheduleKind, TaskDraft, TaskSupport,
};

/// Why an environment's tasks are read-only, where they are listed and in the form.
pub const TASKS_NOT_PERMITTED: &str = "This app's session there can't create or change scheduled tasks. Pair it again with full permissions.";
pub const RECONNECT_BEFORE_SAVING: &str = "Reconnect this environment before saving.";
pub const ONCE_NOT_SUPPORTED: &str = "This environment runs an older server. Update it to schedule a one-time task, or pick another schedule.";

impl AppState {
    /// Why this app may not change `environment`'s tasks. Only a session known to lack the scope
    /// is refused: until its scopes are read, the server decides.
    pub fn tasks_denied(&self, environment: &EnvironmentId) -> Option<&'static str> {
        self.tasks_denied
            .contains(environment)
            .then_some(TASKS_NOT_PERMITTED)
    }

    /// Why a task cannot be saved on `environment` now.
    pub fn task_save_blocker(&self, environment: &EnvironmentId) -> Option<&'static str> {
        let connected = self
            .environments()
            .iter()
            .any(|e| &e.id == environment && e.connection == ConnectionState::Connected);
        if connected {
            self.tasks_denied(environment)
        } else {
            Some(RECONNECT_BEFORE_SAVING)
        }
    }

    /// Where **New task** starts: the first connected environment (this computer's when it is
    /// connected) that lets this app create tasks.
    pub fn new_task_target(&self) -> Option<EnvironmentId> {
        self.connected_environments()
            .into_iter()
            .find(|e| self.tasks_denied(&e.id).is_none())
            .map(|e| e.id.clone())
    }

    pub fn task_support(&self, environment: &EnvironmentId) -> TaskSupport {
        self.environments()
            .iter()
            .find(|e| &e.id == environment)
            .map(|e| e.scheduled_tasks)
            .unwrap_or_default()
    }

    /// Whether the form offers *Once*: only where it can be saved, or for a task that already is.
    pub fn offers_once(&self, draft: &TaskDraft) -> bool {
        self.task_support(&draft.environment_id).once || draft.was_once
    }

    /// The models `environment` itself reports. Unlike the composer's catalog there is no
    /// built-in list to fall back on: a task must not name a model the environment lacks.
    pub fn task_catalog(&self, environment: &EnvironmentId) -> Option<&Catalog> {
        self.catalogs.get(environment)
    }

    /// The project `draft` runs in: the one picked, else the environment's first.
    pub fn task_project(&self, draft: &TaskDraft) -> Option<ProjectId> {
        draft.project_id.clone().or_else(|| {
            self.task_projects(&draft.environment_id)
                .first()
                .map(|p| p.id.clone())
        })
    }

    /// `environment`'s name, told apart from another machine of the same name by its id.
    pub fn task_environment_label(&self, environment: &Environment) -> String {
        let shared = self
            .environments()
            .iter()
            .any(|e| e.id != environment.id && e.label == environment.label);
        if shared {
            format!("{} ({})", environment.label, environment.id.as_str())
        } else {
            environment.label.clone()
        }
    }

    /// The model `draft` runs with: the one picked or stored while its provider is there and
    /// switched on (one that is failing just now may recover), else the environment's default.
    pub fn task_model(&self, draft: &TaskDraft) -> Option<ModelSelection> {
        let catalog = self
            .task_catalog(&draft.environment_id)
            .filter(|catalog| !catalog.is_empty());
        let picked = draft.model.as_ref().filter(|model| {
            catalog.is_none_or(|catalog| {
                catalog
                    .instance(&model.instance_id)
                    .is_some_and(|instance| instance.account.enabled)
            })
        });
        picked.cloned().or_else(|| self.default_task_model(draft))
    }

    /// The project's default model, else the app's, where the environment can run it; else the
    /// first default among the models it can run.
    fn default_task_model(&self, draft: &TaskDraft) -> Option<ModelSelection> {
        let catalog = self.task_catalog(&draft.environment_id)?;
        let project = self.task_project(draft);
        let project = project.and_then(|id| self.task_project_record(&draft.environment_id, &id));
        [
            project.and_then(|p| p.settings.default_model.as_ref()),
            self.default_model(),
        ]
        .into_iter()
        .flatten()
        .find_map(|wanted| {
            let model = available(catalog, wanted).filter(|m| !m.legacy)?;
            let mut selection = wanted.clone();
            selection.options.retain(|(id, value)| {
                model
                    .options
                    .iter()
                    .any(|o| o.id() == id && o.allows(value))
            });
            Some(selection)
        })
        .or_else(|| {
            let models: Vec<(&ProviderInstance, &ModelEntry)> = catalog
                .instances()
                .iter()
                .filter(|i| i.can_run())
                .flat_map(|i| i.models.iter().map(move |m| (i, m)))
                .filter(|(_, m)| !m.legacy)
                .collect();
            let (instance, model) = models
                .iter()
                .find(|(_, m)| m.is_default)
                .or(models.first())?;
            catalog.select_model(&instance.instance_id, &model.slug)
        })
    }

    fn task_project_record(&self, environment: &EnvironmentId, id: &ProjectId) -> Option<&Project> {
        self.projects
            .iter()
            .find(|p| &p.environment_id == environment && &p.id == id)
    }

    /// The `scheduledTasks.upsert` input for `draft`'s environment, or why it cannot be saved.
    pub fn task_input(&self, draft: &TaskDraft, now: DateTime<Utc>) -> Result<Value, String> {
        if let Some(blocker) = self.task_save_blocker(&draft.environment_id) {
            return Err(blocker.into());
        }
        let mut resolved = draft.clone();
        resolved.model = self.task_model(draft);
        resolved.project_id = self.task_project(draft).filter(|id| {
            draft.editing.is_some()
                || self
                    .task_project_record(&draft.environment_id, id)
                    .is_some()
        });
        let mut input = resolved.to_upsert(now)?;
        if draft.kind == ScheduleKind::Once && !self.offers_once(draft) {
            return Err(ONCE_NOT_SUPPORTED.into());
        }
        // A server without thread modes reads the destination off `threadId` alone.
        if !self.task_support(&draft.environment_id).thread_modes
            && let Some(input) = input.as_object_mut()
        {
            input.remove("threadMode");
        }
        Ok(input)
    }
}

/// `selection`'s model, when `catalog`'s environment has it and can run it.
fn available<'a>(catalog: &'a Catalog, selection: &ModelSelection) -> Option<&'a ModelEntry> {
    catalog
        .instance(&selection.instance_id)
        .filter(|i| i.can_run())?;
    catalog.model(&selection.instance_id, &selection.model)
}

#[cfg(test)]
mod tests;
