//! `projects.mutate`: project create, update and delete. Projects are their own aggregate in the
//! event log (`project.created`, `project.meta-updated`, `project.deleted`).

use std::collections::HashSet;
use std::path::Path;

use kiln_protocol::ids::{EventId, ProjectId};
use kiln_protocol::orchestration::{ProjectShell, TrackedFolder};
use kiln_store::{AggregateKind, CommandReceipt, Commit, NewEvent, ProjectEvent, ProjectEventBody};
use serde_json::{Value, json};

use super::{DispatchError, Orchestrator};

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct ProjectError {
    pub command_id: String,
    pub message: String,
    pub(crate) kind: ProjectErrorKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectErrorKind {
    Operation,
    Conflict,
    NotFound,
    NotEmpty,
    Invalid,
}

impl ProjectError {
    fn with_kind(self, kind: ProjectErrorKind) -> Self {
        Self { kind, ..self }
    }
}

fn error(command_id: &str, message: impl Into<String>) -> ProjectError {
    ProjectError {
        command_id: command_id.to_owned(),
        message: message.into(),
        kind: ProjectErrorKind::Operation,
    }
}

async fn reject_worktree_container(root: &Path, command_id: &str) -> Result<(), ProjectError> {
    if kiln_git::worktree::is_worktree_container(root).await {
        return Err(error(command_id, format!(
            "{} holds a repository's worktrees but is not a checkout itself. Add one of its worktrees as the project instead.",
            root.display()
        )).with_kind(ProjectErrorKind::Invalid));
    }
    Ok(())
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
    async fn require_workspace_available(
        &self,
        root: &str,
        own: &ProjectId,
        command_id: &str,
    ) -> Result<(), ProjectError> {
        let owner = self
            .blocking(|store| store.projects())
            .await
            .map_err(|e| error(command_id, e.to_string()))?
            .into_iter()
            .find(|p| p.workspace_root == root && &p.id != own);
        match owner {
            Some(owner) => Err(error(
                command_id,
                format!(
                    "Active project '{}' already exists for workspace root '{root}'.",
                    owner.id
                ),
            )
            .with_kind(ProjectErrorKind::Conflict)),
            None => Ok(()),
        }
    }

    /// A project's threads go with it.
    async fn delete_threads_of(
        &self,
        project: &ProjectId,
        command_id: &str,
        force: bool,
    ) -> Result<(), ProjectError> {
        let fail = |message: String| error(command_id, message);
        let snapshot = self
            .blocking(|store| store.shell_snapshot())
            .await
            .map_err(|e| fail(e.to_string()))?;
        let mut threads: Vec<_> = snapshot
            .threads
            .iter()
            .chain(snapshot.archived_threads.iter())
            .filter(|t| &t.project_id == project)
            .collect();
        if !force && !threads.is_empty() {
            return Err(fail(format!("Project {project} is not empty."))
                .with_kind(ProjectErrorKind::NotEmpty));
        }
        threads.sort_by_key(|thread| std::cmp::Reverse(thread.created_at));
        for thread in threads {
            let delete: kiln_protocol::orchestration::Command = serde_json::from_value(json!({
                "type": "thread.delete",
                "commandId": format!("{command_id}:delete-thread:{}", thread.id),
                "threadId": thread.id,
            }))
            .map_err(|e| fail(e.to_string()))?;
            self.dispatch(delete)
                .await
                .map_err(|e| fail(e.to_string()))?;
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

        let _guard = self.inner.project_locks.lock(&project_id).await;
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
        let normalized_root = mutation["workspaceRoot"]
            .as_str()
            .map(crate::workspace::project_path)
            .transpose()
            .map_err(|e| fail(e.to_string()))?;
        let _workspace_guard = match &normalized_root {
            Some(root) => Some(
                self.inner
                    .project_workspace_locks
                    .lock(&root.to_string_lossy())
                    .await,
            ),
            None => None,
        };
        let body = match kind.as_str() {
            "project.create" => {
                if existing.is_some() {
                    return Err(fail(format!("Project {project_id} already exists.")));
                }
                let Some(root) = normalized_root.as_ref() else {
                    return Err(fail("workspaceRoot is required.".into()));
                };
                if mutation["workspaceRoot"]
                    .as_str()
                    .is_some_and(|path| path.trim().is_empty())
                {
                    return Err(fail("workspaceRoot is required.".into()));
                }
                let root_text = root.to_string_lossy();
                self.ensure_directory(
                    &root_text,
                    mutation["createWorkspaceRootIfMissing"] == json!(true),
                )
                .await
                .map_err(fail)?;
                reject_worktree_container(root, &command_id).await?;
                validate_script_ids(mutation.get("scripts"), &[], &command_id)?;
                let tracked =
                    tracked_folders(root, mutation.get("trackedFolders"), &[], &command_id).await?;
                self.require_workspace_available(&root_text, &id, &command_id)
                    .await?;
                let shell: ProjectShell = serde_json::from_value(json!({
                    "id": project_id,
                    "title": mutation["title"],
                    "hasCustomTitle": false,
                    "workspaceRoot": root_text,
                    "repositoryIdentity": null,
                    "defaultThreadEnvMode": null,
                    "autoPull": false,
                    "faviconPath": null,
                    "projectIcon": null,
                    "trackedFolders": tracked,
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
                    return Err(fail(format!("Project {project_id} was not found."))
                        .with_kind(ProjectErrorKind::NotFound));
                };
                if let Some(root) = &normalized_root {
                    if root != Path::new(&shell.workspace_root) {
                        reject_worktree_container(root, &command_id).await?;
                    }
                    let root = root.to_string_lossy();
                    self.ensure_directory(&root, false).await.map_err(fail)?;
                    self.require_workspace_available(&root, &id, &command_id)
                        .await?;
                }
                let icon = &mutation["projectIcon"];
                if icon["kind"] == "monogram"
                    && icon["text"].as_str().is_some_and(|text| {
                        unicode_segmentation::UnicodeSegmentation::graphemes(text, true).count() > 2
                    })
                {
                    return Err(fail(
                        "Project monograms must contain at most two characters.".into(),
                    )
                    .with_kind(ProjectErrorKind::Invalid));
                }
                validate_script_ids(mutation.get("scripts"), &shell.scripts, &command_id)?;
                let prior_root = Path::new(&shell.workspace_root);
                let supplied = mutation.get("trackedFolders");
                let tracked = if supplied.is_some()
                    || normalized_root
                        .as_deref()
                        .is_some_and(|root| root != prior_root)
                {
                    let root = normalized_root.as_deref().unwrap_or(prior_root);
                    let known = shell.tracked_folders.as_deref().unwrap_or_default();
                    Some(tracked_folders(root, supplied, known, &command_id).await?)
                } else {
                    None
                };
                let mut value = serde_json::to_value(&shell).unwrap_or(Value::Null);
                let object = value.as_object_mut().expect("a project is an object");
                for key in [
                    "title",
                    "defaultModelSelection",
                    "scripts",
                    "autoPull",
                    "defaultThreadEnvMode",
                    "faviconPath",
                    "projectIcon",
                ] {
                    match mutation.get(key) {
                        Some(Value::Null) if matches!(key, "title" | "scripts" | "autoPull") => {}
                        Some(present) => {
                            object.insert(key.into(), present.clone());
                        }
                        None => {}
                    }
                }
                if let Some(tracked) = tracked {
                    object.insert("trackedFolders".into(), json!(tracked));
                }
                if let Some(root) = normalized_root {
                    object.insert("workspaceRoot".into(), json!(root));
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
                    return Err(fail(format!("Project {project_id} was not found."))
                        .with_kind(ProjectErrorKind::NotFound));
                }
                // Older Kiln clients omitted force when requesting a cascade.
                self.delete_threads_of(&id, &command_id, mutation["force"] != json!(false))
                    .await?;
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

/// Resolve added folders and retain existing ones even when their disks are temporarily offline.
async fn tracked_folders(
    root: &Path,
    input: Option<&Value>,
    known: &[TrackedFolder],
    command_id: &str,
) -> Result<Vec<TrackedFolder>, ProjectError> {
    let invalid = |message| error(command_id, message).with_kind(ProjectErrorKind::Invalid);
    let supplied: Vec<TrackedFolder> = match input {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| invalid(format!("Invalid project: {error}")))?,
        None => known.to_vec(),
    };
    let real_root = tokio::fs::canonicalize(root)
        .await
        .unwrap_or_else(|_| root.into());
    let mut added = Vec::new();
    let mut seen = HashSet::new();
    for folder in supplied
        .into_iter()
        .filter(|folder| folder.discovered != Some(true))
    {
        let path = Path::new(folder.path.trim());
        if !path.is_absolute() {
            return Err(invalid(format!(
                "Tracked folder '{}' must be an absolute path.",
                path.display()
            )));
        }
        let path = crate::workspace::project_path(folder.path.trim())
            .map_err(|cause| error(command_id, cause.to_string()))?;
        let real = tokio::fs::canonicalize(&path)
            .await
            .unwrap_or_else(|_| path.clone());
        if path == root || real == real_root {
            return Err(invalid(
                "The project's own folder is always part of it; track other folders.".into(),
            ));
        }
        if root.starts_with(&path) || real_root.starts_with(&real) {
            return Err(invalid(format!(
                "Tracked folder '{}' contains the project's own folder.",
                path.display()
            )));
        }
        if !seen.insert(real) {
            return Err(invalid(format!(
                "Tracked folder '{}' is listed twice.",
                path.display()
            )));
        }
        let path = path.to_string_lossy().into_owned();
        if !known.iter().any(|folder| folder.path == path)
            && !tokio::fs::metadata(&path)
                .await
                .is_ok_and(|metadata| metadata.is_dir())
        {
            return Err(invalid(format!(
                "'{path}' is not a folder on this machine."
            )));
        }
        added.push(TrackedFolder {
            path,
            name: folder.name.trim().to_owned(),
            discovered: None,
        });
    }
    const MAX_FOLDERS: usize = 128;
    if added.len() > MAX_FOLDERS {
        return Err(invalid(format!(
            "A project tracks at most {MAX_FOLDERS} added folders; {} were given.",
            added.len()
        )));
    }
    let mut discovered = crate::workspace::discover_project_repositories(root, &real_root).await;
    added.retain(|folder| !discovered.iter().any(|found| found.path == folder.path));
    discovered.truncate(MAX_FOLDERS - added.len());
    discovered.extend(added);
    Ok(discovered)
}

fn validate_script_ids(
    scripts: Option<&Value>,
    existing: &[kiln_protocol::orchestration::ProjectScript],
    command_id: &str,
) -> Result<(), ProjectError> {
    for script in scripts.and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = script["id"].as_str() else {
            continue;
        };
        let valid = id.len() <= 24
            && id
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if !valid && !existing.iter().any(|script| script.id == id) {
            return Err(error(command_id, format!(
                "Script IDs must be 1-24 lowercase letters, digits or hyphens, starting with a letter or digit (got {} characters).",
                id.encode_utf16().count()
            )).with_kind(ProjectErrorKind::Invalid));
        }
    }
    Ok(())
}
