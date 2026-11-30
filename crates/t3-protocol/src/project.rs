//! Project creation and folder browsing (`packages/contracts/src/project.ts` and
//! `filesystem.ts`): the wire shapes behind "Add project".

use serde::{Deserialize, Serialize};

use crate::ids::{CommandId, ProjectId};
use crate::orchestration::ModelSelection;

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

/// The `project.update` arm of `ProjectMutation`. Only what the sidebar changes is modelled:
/// a rename (`title`) and archiving (`archived`; threads and files are kept). A field left
/// `None` is not sent, so the server keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "project.update", rename_all = "camelCase")]
pub struct ProjectUpdate {
    pub command_id: CommandId,
    pub project_id: ProjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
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
