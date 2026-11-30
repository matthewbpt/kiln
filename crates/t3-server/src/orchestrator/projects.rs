//! `projects.mutate`: project create, update and delete. Projects are their own aggregate in the
//! event log (`project.created`, `project.meta-updated`, `project.deleted`).

use serde_json::{Value, json};
use t3_protocol::ids::{EventId, ProjectId};
use t3_protocol::orchestration::ProjectShell;
use t3_store::{AggregateKind, CommandReceipt, Commit, NewEvent, ProjectEvent, ProjectEventBody};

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

impl Orchestrator {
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
            return match (existing, kind.as_str()) {
                (Some(shell), _) => Ok(project_json(&shell, None)),
                (None, _) => Ok(Value::Null),
            };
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
                let path = std::path::Path::new(root);
                if !path.is_dir() {
                    if mutation["createWorkspaceRootIfMissing"] == json!(true) {
                        std::fs::create_dir_all(path)
                            .map_err(|e| fail(format!("Could not create {root}: {e}")))?;
                    } else {
                        return Err(fail(format!("Workspace root {root} is not a directory.")));
                    }
                }
                let shell: ProjectShell = serde_json::from_value(json!({
                    "id": project_id,
                    "title": mutation["title"],
                    "workspaceRoot": root,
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
                        object.insert(field.into(), if on { json!(stamp) } else { Value::Null });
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
                ProjectEventBody::Deleted {
                    deleted_at: stamp.clone(),
                }
            }
            other => return Err(fail(format!("Unknown project mutation {other:?}."))),
        };
        let event = ProjectEvent {
            id: EventId::new(format!(
                "event:project:{}:command:{}:{}",
                t3_protocol::ids::encode_part(&project_id),
                t3_protocol::ids::encode_part(&command_id),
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
