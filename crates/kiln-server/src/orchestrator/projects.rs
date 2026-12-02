//! `projects.mutate`: project create, update and delete. Projects are their own aggregate in the
//! event log (`project.created`, `project.meta-updated`, `project.deleted`).

use kiln_protocol::ids::{EventId, ProjectId};
use kiln_protocol::orchestration::ProjectShell;
use kiln_store::{AggregateKind, CommandReceipt, Commit, NewEvent, ProjectEvent, ProjectEventBody};
use serde_json::{Value, json};

use super::{DispatchError, Orchestrator};

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct ProjectError {
    pub command_id: String,
    pub message: String,
}

fn error(command_id: &str, message: impl Into<String>) -> ProjectError {
    ProjectError {
        command_id: command_id.to_owned(),
        message: message.into(),
    }
}

/// The wire `Project`: a project shell that also says whether it is deleted.
fn project_json(shell: &ProjectShell, deleted_at: Option<&str>) -> Value {
    let mut value = serde_json::to_value(shell).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("deletedAt".into(), json!(deleted_at));
    }
    value
}

/// A field of a shell as it serialises, if set.
fn value_of(shell: &ProjectShell, field: &str) -> Option<Value> {
    serde_json::to_value(shell)
        .ok()
        .and_then(|v| v.get(field).cloned())
        .filter(|v| !v.is_null())
}

impl Orchestrator {
    async fn ensure_directory(&self, root: &str, create: bool) -> Result<(), String> {
        let path = std::path::PathBuf::from(root);
        let shown = root.to_owned();
        tokio::task::spawn_blocking(move || {
            if path.is_dir() {
                Ok(())
            } else if create {
                std::fs::create_dir_all(&path).map_err(|e| format!("Could not create {shown}: {e}"))
            } else {
                Err(format!("Workspace root {shown} is not a directory."))
            }
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// One live project per workspace root.
    async fn require_workspace_available(&self, root: &str, own: &ProjectId) -> Result<(), String> {
        let owner = self
            .blocking(|store| store.projects())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|p| p.workspace_root == root && &p.id != own);
        match owner {
            Some(owner) => Err(format!(
                "Active project '{}' already exists for workspace root '{root}'.",
                owner.id
            )),
            None => Ok(()),
        }
    }

    /// A project's threads go with it.
    async fn delete_threads_of(&self, project: &ProjectId, command_id: &str) -> Result<(), String> {
        let snapshot = self
            .blocking(|store| store.shell_snapshot())
            .await
            .map_err(|e| e.to_string())?;
        for thread in snapshot
            .threads
            .iter()
            .chain(snapshot.archived_threads.iter())
            .filter(|t| &t.project_id == project)
        {
            let delete: kiln_protocol::orchestration::Command = serde_json::from_value(json!({
                "type": "thread.delete",
                "commandId": format!("{command_id}:delete-thread:{}", thread.id),
                "threadId": thread.id,
            }))
            .map_err(|e| e.to_string())?;
            self.dispatch(delete).await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// The project that owns `root`, or a new one: what "open this folder" means.
    pub(crate) async fn bootstrap_project(
        &self,
        command_id: &str,
        project_id: &str,
        title: &str,
        root: &str,
    ) -> Result<(ProjectShell, bool), ProjectError> {
        let fail = |message: String| error(command_id, message);
        // Check-then-create is one step: two callers must not both find the root free.
        let _guard = self.lock_thread("bootstrap-project").await;
        let wanted = root.to_owned();
        if let Some(existing) = self
            .blocking(|store| store.projects())
            .await
            .map_err(|e| fail(e.to_string()))?
            .into_iter()
            .find(|p| p.workspace_root == wanted)
        {
            return Ok((existing, false));
        }
        let created = self
            .mutate_project(json!({
                "type": "project.create", "commandId": command_id, "projectId": project_id,
                "title": title, "workspaceRoot": root,
            }))
            .await?;
        let shell: ProjectShell =
            serde_json::from_value(created).map_err(|e| fail(format!("Invalid project: {e}")))?;
        Ok((shell, true))
    }

    /// Applies a `ProjectMutation` and returns the resulting `Project`.
    pub async fn mutate_project(&self, mutation: Value) -> Result<Value, ProjectError> {
        let command_id = mutation["commandId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let project_id = mutation["projectId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let fail = |message: String| error(&command_id, message);
        if command_id.is_empty() || project_id.is_empty() {
            return Err(fail("commandId and projectId are required.".into()));
        }
        let kind = mutation["type"].as_str().unwrap_or_default().to_owned();
        let receipt = CommandReceipt {
            command_id: command_id.as_str().into(),
            aggregate_kind: AggregateKind::Project,
            aggregate_id: project_id.clone(),
            command_type: kind.clone(),
        };
        let id = ProjectId::new(project_id.clone());
        let internal = |e: DispatchError| error(&command_id, e.to_string());

        // The thread lock namespace is shared; projects lock on their own id.
        let _guard = self.lock_thread(&format!("project:{project_id}")).await;
        let replay = receipt.clone();
        let replayed = self
            .blocking(move |store| store.replay_command(&replay))
            .await
            .map_err(|e| fail(e.to_string()))?;
        let lookup = id.clone();
        let existing = self
            .blocking(move |store| store.project(&lookup))
            .await
            .map_err(internal)?;
        let before = existing.clone();
        if replayed.is_some() {
            // The answer to a delete is the project as it was deleted.
            let lookup = id.clone();
            let known = self
                .blocking(move |store| store.project_including_deleted(&lookup))
                .await
                .map_err(internal)?;
            return Ok(match known {
                Some((shell, deleted_at)) => project_json(&shell, deleted_at.as_deref()),
                None => Value::Null,
            });
        }
        let now = self.now();
        let stamp = now.to_string();
        let body = match kind.as_str() {
            "project.create" => {
                if existing.is_some() {
                    return Err(fail(format!("Project {project_id} already exists.")));
                }
                let root = mutation["workspaceRoot"]
                    .as_str()
                    .unwrap_or_default()
                    .trim();
                if root.is_empty() {
                    return Err(fail("workspaceRoot is required.".into()));
                }
                // A typed `~/code/app` means this machine's home, as on a real T3 server.
                let expanded = crate::workspace::expand_home(root).display().to_string();
                let root = expanded.as_str();
                self.ensure_directory(
                    root,
                    mutation["createWorkspaceRootIfMissing"] == json!(true),
                )
                .await
                .map_err(fail)?;
                self.require_workspace_available(root, &id)
                    .await
                    .map_err(fail)?;
                let shell: ProjectShell = serde_json::from_value(json!({
                    "id": project_id,
                    "title": mutation["title"],
                    "hasCustomTitle": false,
                    "workspaceRoot": root,
                    "repositoryIdentity": null,
                    "defaultThreadEnvMode": null,
                    "autoPull": false,
                    "faviconPath": null,
                    "projectIcon": null,
                    "trackedFolders": [],
                    "pinnedAt": null,
                    "archivedAt": null,
                    "defaultModelSelection": mutation.get("defaultModelSelection").cloned().unwrap_or(Value::Null),
                    "scripts": mutation["scripts"].as_array().cloned().unwrap_or_default(),
                    "createdAt": stamp,
                    "updatedAt": stamp,
                }))
                .map_err(|e| fail(format!("Invalid project: {e}")))?;
                ProjectEventBody::Created(Box::new(shell))
            }
            "project.update" => {
                let Some(shell) = existing else {
                    return Err(fail(format!("Project {project_id} was not found.")));
                };
                if let Some(root) = mutation["workspaceRoot"].as_str() {
                    self.require_workspace_available(root, &id)
                        .await
                        .map_err(fail)?;
                }
                let mut value = serde_json::to_value(&shell).unwrap_or(Value::Null);
                let object = value.as_object_mut().expect("a project is an object");
                for key in [
                    "title",
                    "workspaceRoot",
                    "defaultModelSelection",
                    "scripts",
                    "autoPull",
                    "defaultThreadEnvMode",
                    "faviconPath",
                    "projectIcon",
                    "trackedFolders",
                ] {
                    match mutation.get(key) {
                        Some(Value::Null)
                            if matches!(
                                key,
                                "title" | "workspaceRoot" | "scripts" | "autoPull"
                            ) => {}
                        Some(present) => {
                            object.insert(key.into(), present.clone());
                        }
                        None => {}
                    }
                }
                if mutation["title"].is_string() {
                    object.insert("hasCustomTitle".into(), json!(true));
                }
                for (flag, field) in [("pinned", "pinnedAt"), ("archived", "archivedAt")] {
                    if let Some(on) = mutation[flag].as_bool() {
                        // Repeating a pin or archive keeps the original time.
                        let kept = value_of(&shell, field);
                        let at = kept.unwrap_or_else(|| json!(stamp));
                        object.insert(field.into(), if on { at } else { Value::Null });
                    }
                }
                object.insert("updatedAt".into(), json!(stamp));
                let shell: ProjectShell = serde_json::from_value(value)
                    .map_err(|e| fail(format!("Invalid project: {e}")))?;
                ProjectEventBody::MetaUpdated(Box::new(shell))
            }
            "project.delete" => {
                if existing.is_none() {
                    return Err(fail(format!("Project {project_id} was not found.")));
                }
                self.delete_threads_of(&id, &command_id)
                    .await
                    .map_err(fail)?;
                ProjectEventBody::Deleted {
                    deleted_at: stamp.clone(),
                }
            }
            other => return Err(fail(format!("Unknown project mutation {other:?}."))),
        };
        let event = ProjectEvent {
            id: EventId::new(format!(
                "event:project:{}:command:{}:{}",
                kiln_protocol::ids::encode_part(&project_id),
                kiln_protocol::ids::encode_part(&command_id),
                uuid::Uuid::new_v4()
            )),
            project_id: id.clone(),
            occurred_at: now,
            body: body.clone(),
        };
        self.commit(Commit {
            command_receipt: Some(receipt),
            events: vec![NewEvent::Project(event)],
            ..Commit::default()
        })
        .await
        .map_err(internal)?;
        match body {
            ProjectEventBody::Created(shell) | ProjectEventBody::MetaUpdated(shell) => {
                Ok(project_json(&shell, None))
            }
            ProjectEventBody::Deleted { deleted_at } => Ok(project_json(
                &before.expect("a deleted project existed"),
                Some(&deleted_at),
            )),
        }
    }
}
