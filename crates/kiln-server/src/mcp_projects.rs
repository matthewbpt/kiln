//! Project tools over the same commands as the desktop client's projects.mutate RPC.

use kiln_mcp::{CallerContext, FailureCode, McpFailure, ToolResult};
use kiln_protocol::ids::ProjectId;
use kiln_protocol::orchestration::PendingBackgroundTaskKind;
use serde_json::{Value, json};

use crate::mcp_api::OrchestratorApi;
use crate::orchestrator::{Orchestrator, ProjectError, ProjectErrorKind};

fn unavailable() -> McpFailure {
    McpFailure::orchestration_error("The operation could not be completed.")
}

fn project_failure(error: ProjectError) -> McpFailure {
    McpFailure::invalid_request(match error.kind {
        ProjectErrorKind::Conflict => "The workspace is already registered to a project.",
        ProjectErrorKind::NotFound => "The project was not found.",
        ProjectErrorKind::NotEmpty => {
            "The project is not empty; force=true is required to delete it."
        }
        ProjectErrorKind::Invalid => &error.message,
        ProjectErrorKind::Operation => return unavailable(),
    })
}

pub(crate) async fn assert_live_caller(
    api: &OrchestratorApi,
    caller: &CallerContext,
) -> Result<(), McpFailure> {
    let Some(caller) = &caller.thread else {
        return Ok(());
    };
    let shell = api
        .shell(&caller.thread_id)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| {
            McpFailure::new(
                FailureCode::ThreadNotFound,
                "The calling thread was not found.",
            )
        })?;
    let instance = &shell.provider_instance_id;
    if shell.archived_at.is_none()
        && Orchestrator::provider_session_id(&shell.id, instance.as_str()).as_str()
            == caller.provider_session_id
        && (shell.active_run_id.is_some()
            || shell.pending_background_tasks.iter().flatten().any(|task| {
                task.kind == PendingBackgroundTaskKind::Subagent
                    && task.provider_instance_id.as_ref() == Some(instance)
            }))
    {
        return Ok(());
    }
    Err(McpFailure::new(
        FailureCode::ParentNotActive,
        "The calling provider no longer owns an active thread run.",
    ))
}

pub(crate) async fn mutate(orchestrator: &Orchestrator, mut mutation: Value) -> ToolResult {
    let command_id = format!("mcp:{}", uuid::Uuid::new_v4());
    mutation["commandId"] = json!(command_id);
    match mutation["type"].as_str() {
        Some("project.create") => {
            if mutation["workspaceRoot"].is_null() {
                if nonempty_array(&mutation["scripts"])
                    || nonempty_array(&mutation["trackedFolders"])
                    || mutation.get("createWorkspaceRootIfMissing").is_some()
                    || !mutation["defaultModelSelection"].is_null()
                {
                    return Err(McpFailure::invalid_request(
                        "A project started from its title takes only a title; set scripts or defaultModelSelection afterwards with t3_project_update.",
                    ));
                }
                let created = orchestrator
                    .create_named_project(mutation["title"].as_str().unwrap_or_default())
                    .await
                    .map_err(McpFailure::orchestration_error)?;
                let id = created.project_id;
                let shell = orchestrator
                    .blocking(move |store| store.project(&id))
                    .await
                    .map_err(|_| unavailable())?
                    .ok_or_else(unavailable)?;
                let mut result =
                    mcp_project(serde_json::to_value(shell).map_err(|_| unavailable())?);
                if let Some(message) = created.commit_error {
                    result["commitError"] = json!(message);
                }
                return Ok(result);
            }
            if !mutation["defaultModelSelection"].is_null() {
                return Err(McpFailure::invalid_request(
                    "Creating a project does not set its default model; set defaultModelSelection afterwards with t3_project_update.",
                ));
            }
            mutation["projectId"] = json!(command_id);
        }
        Some("project.delete") => {
            let id = ProjectId::new(mutation["projectId"].as_str().unwrap_or_default());
            if orchestrator.is_scratch_project(&id).await {
                return Err(McpFailure::invalid_request(
                    "\"No project\" is the built-in scratch project and cannot be deleted through MCP. The user can remove it in Settings.",
                ));
            }
            mutation["force"] = json!(mutation["force"] == true);
        }
        _ => {}
    }
    let project = orchestrator
        .mutate_project(mutation)
        .await
        .map_err(project_failure)?;
    Ok(mcp_project(project))
}

fn nonempty_array(value: &Value) -> bool {
    value.as_array().is_some_and(|array| !array.is_empty())
}

fn mcp_project(project: Value) -> Value {
    // The Project contract is narrower than the project shell sent to desktop clients.
    let updated = project
        .get("deletedAt")
        .filter(|date| !date.is_null())
        .unwrap_or(&project["updatedAt"]);
    json!({
        "id": project["id"],
        "title": project["title"],
        "workspaceRoot": project["workspaceRoot"],
        "repositoryIdentity": project["repositoryIdentity"],
        "faviconPath": project["faviconPath"],
        "projectIcon": project["projectIcon"],
        "defaultModelSelection": project["defaultModelSelection"],
        "defaultThreadEnvMode": project["defaultThreadEnvMode"],
        "autoPull": project["autoPull"].as_bool().unwrap_or(false),
        "scripts": project["scripts"],
        "trackedFolders": project["trackedFolders"].as_array().map(Vec::as_slice).unwrap_or_default(),
        "pinnedAt": project["pinnedAt"],
        "archivedAt": project["archivedAt"],
        "createdAt": project["createdAt"],
        "updatedAt": updated,
        "deletedAt": project["deletedAt"],
    })
}

pub(crate) async fn clone(input: kiln_mcp::input::ProjectCloneInput) -> ToolResult {
    let destination = crate::workspace::project_path(&input.destination_path).map_err(|_| {
        McpFailure::orchestration_error("The source control operation could not be completed.")
    })?;
    let parent = kiln_git::clone::prepare_destination(&destination)
        .await
        .map_err(McpFailure::orchestration_error)?;
    let info = match (&input.provider, &input.repository) {
        (Some(provider), Some(repository)) => {
            lookup_repository(parent, provider.trim(), repository.trim()).await?
        }
        _ => Value::Null,
    };
    let protocol = input.protocol.as_deref();
    let remote = if info.is_null() {
        input.remote_url.as_deref().map(str::trim)
    } else if protocol == Some("https") {
        info["url"].as_str()
    } else {
        info["sshUrl"].as_str()
    }
    .filter(|remote| !remote.is_empty())
    .ok_or_else(|| {
        McpFailure::orchestration_error("Enter a repository path or clone URL before cloning.")
    })?;
    let https = info["url"].as_str().filter(|url| *url != remote);
    let remote = kiln_git::clone::repository(&destination, remote, https, protocol != Some("ssh"))
        .await
        .map_err(McpFailure::orchestration_error)?;
    Ok(json!({"cwd": destination, "remoteUrl": remote, "repository": info}))
}

async fn lookup_repository(
    parent: &std::path::Path,
    provider: &str,
    repository: &str,
) -> ToolResult {
    let (info, fields) = match provider {
        "unknown" => {
            return Err(McpFailure::orchestration_error(
                "Choose a source control provider before continuing.",
            ));
        }
        "github" => (
            lookup_github(parent, repository).await?,
            ["nameWithOwner", "url", "sshUrl"],
        ),
        "gitlab" => (
            lookup_gitlab(parent, repository).await?,
            ["path_with_namespace", "web_url", "ssh_url_to_repo"],
        ),
        _ => return Err(source_control_unavailable()),
    };
    let [name, url, ssh] = fields.map(|field| info[field].as_str());
    match (name, url, ssh) {
        (Some(name), Some(url), Some(ssh)) => Ok(json!({
            "provider": provider, "nameWithOwner": name, "url": url, "sshUrl": ssh,
        })),
        _ => Err(source_control_unavailable()),
    }
}

fn source_control_unavailable() -> McpFailure {
    McpFailure::orchestration_error("The source control operation could not be completed.")
}

fn repository_not_found(repository: &str) -> McpFailure {
    let repository = if let Ok(mut url) = url::Url::parse(repository) {
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        url.to_string()
    } else {
        repository.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let repository: String = repository.chars().take(256).collect();
    McpFailure::orchestration_error(format!(
        "Repository {repository} was not found. Check the owner and name and try again."
    ))
}

async fn lookup_github(parent: &std::path::Path, repository: &str) -> ToolResult {
    use crate::pull_requests::{GhCli, SourceError};

    static GH: std::sync::LazyLock<GhCli> = std::sync::LazyLock::new(GhCli::default);
    let raw = GH
        .run(
            parent,
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner,url,sshUrl",
                "--",
                repository,
            ],
        )
        .await
        .map_err(|error| {
            if error == SourceError::NotFound {
                repository_not_found(repository)
            } else {
                source_control_unavailable()
            }
        })?;
    serde_json::from_str(&raw).map_err(|_| source_control_unavailable())
}

async fn lookup_gitlab(parent: &std::path::Path, repository: &str) -> ToolResult {
    use std::{process::Stdio, time::Duration};

    let mut command = tokio::process::Command::new("glab");
    command
        .arg("api")
        .current_dir(parent)
        .env("GLAB_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let mut project = repository;
    let parsed = url::Url::parse(repository);
    if let Ok(url) = &parsed
        && matches!(url.scheme(), "http" | "https")
        && let Some(host) = url.host_str()
    {
        let path = url
            .path()
            .split("/-/")
            .next()
            .unwrap_or_default()
            .trim_matches('/');
        if !path.is_empty() {
            command.args(["--hostname", host]);
            project = path.strip_suffix(".git").unwrap_or(path);
        }
    }
    let encoded = url::form_urlencoded::byte_serialize(project.as_bytes()).collect::<String>();
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        command.arg(format!("projects/{encoded}")).output(),
    )
    .await
    .map_err(|_| source_control_unavailable())?
    .map_err(|_| source_control_unavailable())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(if stderr.contains("404") {
            repository_not_found(repository)
        } else {
            source_control_unavailable()
        });
    }
    serde_json::from_slice(&output.stdout).map_err(|_| source_control_unavailable())
}
