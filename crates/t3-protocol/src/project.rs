//! Project creation and folder browsing (`packages/contracts/src/project.ts` and
//! `filesystem.ts`): the wire shapes behind "Add project".

use serde::{Deserialize, Serialize};

use crate::ids::{CommandId, ProjectId};
use crate::orchestration::{ModelSelection, ProjectScript, ThreadEnvMode};
use crate::serde_util::double_option;

/// RPC method that creates, updates and deletes projects (`WS_METHODS.projectsMutate`).
pub const PROJECTS_MUTATE: &str = "projects.mutate";
/// RPC method that lists the folders under a partly typed path (`WS_METHODS.filesystemBrowse`).
pub const FILESYSTEM_BROWSE: &str = "filesystem.browse";

/// The `project.create` arm of `ProjectMutation`. Only the fields a client sets are modelled;
/// `scripts` and `trackedFolders` are left to the server's defaults.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "project.create", rename_all = "camelCase")]
pub struct ProjectCreate {
    pub command_id: CommandId,
    pub project_id: ProjectId,
    pub title: String,
    pub workspace_root: String,
    /// The server makes the folder when it does not exist yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_workspace_root_if_missing: Option<bool>,
    /// Explicit `null` when no default model is chosen, as T3's web client sends it.
    #[serde(default)]
    pub default_model_selection: Option<ModelSelection>,
}

/// The `project.update` arm of `ProjectMutation` (`ProjectUpdatePayload`). Only what a desktop
/// client edits is modelled: the title, archiving and pinning, and the project settings (default
/// model and thread mode, auto pull, scripts). A field left `None` is not sent, so the server
/// keeps it; the nullable ones (`Some(None)`) send an explicit `null` to clear the value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "project.update", rename_all = "camelCase")]
pub struct ProjectUpdate {
    pub command_id: CommandId,
    pub project_id: ProjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    /// Pinned projects lead pickers and the sidebar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub default_model_selection: Option<Option<ModelSelection>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub default_thread_env_mode: Option<Option<ThreadEnvMode>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_pull: Option<bool>,
    /// Replaces the whole list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scripts: Option<Vec<ProjectScript>>,
}

impl ProjectUpdate {
    /// An update that changes nothing yet.
    pub fn new(command_id: CommandId, project_id: ProjectId) -> Self {
        Self {
            command_id,
            project_id,
            title: None,
            archived: None,
            pinned: None,
            default_model_selection: None,
            default_thread_env_mode: None,
            auto_pull: None,
            scripts: None,
        }
    }
}

/// The `project.delete` arm of `ProjectMutation`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "project.delete", rename_all = "camelCase")]
pub struct ProjectDelete {
    pub command_id: CommandId,
    pub project_id: ProjectId,
    /// Delete the project's threads with it, as T3's "Remove project" does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
}

/// `FilesystemBrowseInput`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesystemBrowseInput {
    pub partial_path: String,
    /// What a relative `partial_path` is relative to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// `FilesystemBrowseEntry`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesystemBrowseEntry {
    pub name: String,
    pub full_path: String,
}

/// `FilesystemBrowseResult`: the folders in `parent_path` whose names start like the typed leaf.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FilesystemBrowseResult {
    pub parent_path: String,
    pub entries: Vec<FilesystemBrowseEntry>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn update() -> ProjectUpdate {
        ProjectUpdate::new(CommandId::new("c"), ProjectId::new("p"))
    }

    #[test]
    fn an_update_sends_only_what_it_changes() {
        assert_eq!(
            serde_json::to_value(update()).unwrap(),
            json!({"type": "project.update", "commandId": "c", "projectId": "p"})
        );
        let pin = ProjectUpdate {
            pinned: Some(true),
            ..update()
        };
        assert_eq!(
            serde_json::to_value(pin).unwrap(),
            json!({"type": "project.update", "commandId": "c", "projectId": "p", "pinned": true})
        );
    }

    #[test]
    fn clearing_a_default_sends_an_explicit_null_as_t3_does() {
        let clear = ProjectUpdate {
            default_model_selection: Some(None),
            default_thread_env_mode: Some(Some(ThreadEnvMode::Worktree)),
            auto_pull: Some(false),
            ..update()
        };
        let value = serde_json::to_value(&clear).unwrap();
        assert_eq!(value["defaultModelSelection"], serde_json::Value::Null);
        assert!(
            value
                .as_object()
                .unwrap()
                .contains_key("defaultModelSelection")
        );
        assert_eq!(value["defaultThreadEnvMode"], "worktree");
        assert_eq!(value["autoPull"], false);
        assert_eq!(
            serde_json::from_value::<ProjectUpdate>(value).unwrap(),
            clear
        );
    }
}
