//! `workspace-file` assets: a thread's workspace file served through a signed `/api/assets` URL,
//! as T3 serves the images its file viewer draws (`AssetAccess.ts`, `finalizeWorkspaceFileAsset`).
//! Frames and error shapes were captured from a real T3 server
//! (`tests/workspace_assets_oracle.rs`).
//!
//! Only image files are served (T3 also serves HTML, fonts, documents; not built here). The
//! claims name the workspace root and the file's path in it, and are checked again when the URL
//! is fetched, so a file turned into a link out of the workspace stops being served.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::attachments::{AttachmentStore, ResolvedAsset, image_dimensions, now_ms};
use crate::orchestrator::Orchestrator;
use crate::rpc::RpcError;

const ASSET_TOKEN_TTL_MS: u64 = 60 * 60_000;
const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
const KIND: &str = "workspace-file-exact";

/// The image types of T3's `WORKSPACE_IMAGE_PREVIEW_EXTENSIONS` and their types.
fn image_mime(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "tif" | "tiff" => "image/tiff",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

fn failure(tag: &str, resource: &Value, cause: Option<Value>) -> RpcError {
    let mut error = json!({"_tag": tag, "resource": resource});
    if let Some(cause) = cause {
        error["cause"] = cause;
    }
    RpcError::Fail(error)
}

/// Resolves `assets.createUrl` for a `workspace-file`.
pub(crate) async fn create_url(
    orchestrator: &Orchestrator,
    store: &AttachmentStore,
    resource: &Value,
) -> Result<Value, RpcError> {
    let requested = resource["path"].as_str().unwrap_or_default().to_owned();
    let root = thread_root(orchestrator, resource).await?;
    let (store, resource) = (store.clone(), resource.clone());
    tokio::task::spawn_blocking(move || issue(&store, &resource, &root, &requested))
        .await
        .map_err(RpcError::defect)?
}

/// The folder of the thread a resource names (its worktree, else its project's root).
async fn thread_root(orchestrator: &Orchestrator, resource: &Value) -> Result<String, RpcError> {
    let thread_id = resource["threadId"].as_str().unwrap_or_default().to_owned();
    let snapshot = orchestrator
        .blocking(|store| store.shell_snapshot())
        .await
        .map_err(RpcError::defect)?;
    let Some(thread) = snapshot
        .threads
        .iter()
        .chain(snapshot.archived_threads.iter())
        .find(|t| t.id.as_str() == thread_id)
    else {
        return Err(failure(
            "AssetWorkspaceContextResolutionError",
            resource,
            Some(json!({
                "name": "OrchestratorProjectionError",
                "message": format!("Failed to load orchestration projection for thread {thread_id}."),
                "cause": {
                    "name": "ProjectionStoreThreadNotFoundError",
                    "message": format!("No orchestration projection exists for thread {thread_id}."),
                },
            })),
        ));
    };
    let Some(project) = snapshot.projects.iter().find(|p| p.id == thread.project_id) else {
        return Err(failure(
            "AssetWorkspaceContextNotFoundError",
            resource,
            None,
        ));
    };
    Ok(thread
        .worktree_path
        .clone()
        .unwrap_or_else(|| project.workspace_root.clone()))
}

const MEDIA_KIND: &str = "media-file-exact";

/// Resolves `assets.createUrl` for a `media-file`: an image a message names by path. Any image
/// file by absolute path (`~/` is the home folder), or a path relative to the thread's folder
/// (`AssetAccess.ts`, `finalizeAbsoluteMediaFileAsset`).
pub(crate) async fn create_media_url(
    orchestrator: &Orchestrator,
    store: &AttachmentStore,
    resource: &Value,
) -> Result<Value, RpcError> {
    let written = resource["path"].as_str().unwrap_or_default().to_owned();
    let root = thread_root(orchestrator, resource).await?;
    let (store, resource) = (store.clone(), resource.clone());
    tokio::task::spawn_blocking(move || issue_media(&store, &resource, &root, &written))
        .await
        .map_err(RpcError::defect)?
}

fn issue_media(
    store: &AttachmentStore,
    resource: &Value,
    root: &str,
    written: &str,
) -> Result<Value, RpcError> {
    let expanded = match written.strip_prefix("~/") {
        Some(rest) => dirs_home().map_or_else(|| PathBuf::from(written), |home| home.join(rest)),
        None => PathBuf::from(written),
    };
    let requested = if expanded.is_absolute() {
        expanded
    } else {
        Path::new(root).join(expanded)
    };
    let not_found = || {
        RpcError::Fail(json!({"_tag": "AssetWorkspaceAssetNotFoundError",
            "resource": resource, "checkedPath": written}))
    };
    let canonical = std::fs::canonicalize(&requested)
        .ok()
        .filter(|file| file.is_file())
        .ok_or_else(not_found)?;
    let Some(_) = image_mime(&canonical) else {
        return Err(failure("AssetPreviewTypeValidationError", resource, None));
    };
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut claims = json!({
        "version": 1, "kind": MEDIA_KIND,
        "filePath": canonical.to_string_lossy(),
        "expiresAt": now_ms() + ASSET_TOKEN_TTL_MS,
    });
    if let Some((device, inode)) = identity(&canonical) {
        claims["device"] = json!(device);
        claims["inode"] = json!(inode);
    }
    let mut result = json!({
        "relativeUrl": format!("/api/assets/{}/{}", store.token(&claims), crate::attachments::urlencode(&name)),
        "expiresAt": claims["expiresAt"],
    });
    if let Some((width, height)) = image_dimensions(&canonical) {
        result["imageDimensions"] = json!({"width": width, "height": height});
    }
    Ok(result)
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// The file's device and inode, as strings, so a replaced file is not served under an old URL.
fn identity(path: &Path) -> Option<(String, String)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev().to_string(), meta.ino().to_string()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// What a `GET /api/assets/{token}/{name}` for media claims serves, or `None`.
pub(crate) fn resolve_media(claims: &Value, name: &str) -> Option<ResolvedAsset> {
    let path = PathBuf::from(claims["filePath"].as_str()?);
    if path.file_name()?.to_string_lossy() != name {
        return None;
    }
    // Checked again: the path must still be that very file, and an image.
    if std::fs::canonicalize(&path).ok()? != path || !path.is_file() {
        return None;
    }
    if let Some(device) = claims["device"].as_str() {
        let (now_device, now_inode) = identity(&path)?;
        if now_device != device || claims["inode"].as_str() != Some(now_inode.as_str()) {
            return None;
        }
    }
    let mime = image_mime(&path)?;
    Some(ResolvedAsset {
        path,
        download: false,
        file_name: None,
        mime_type: None,
        content_type: Some(mime),
        content_security_policy: (mime == "image/svg+xml").then_some(SVG_CSP),
    })
}

fn issue(
    store: &AttachmentStore,
    resource: &Value,
    root: &str,
    requested: &str,
) -> Result<Value, RpcError> {
    let root_path = PathBuf::from(root);
    let canonical_root = std::fs::canonicalize(&root_path).map_err(|error| {
        failure(
            "AssetWorkspaceResolutionError",
            resource,
            Some(json!({"name": "Error", "message": error.to_string()})),
        )
    })?;
    let relative = if Path::new(requested).is_absolute() {
        [&root_path, &canonical_root]
            .iter()
            .map(|root| relative_to(root, Path::new(requested)))
            .find(|relative| !relative.starts_with(".."))
            .unwrap_or_else(|| relative_to(&root_path, Path::new(requested)))
    } else {
        requested.to_owned()
    };
    let Some(inside) = within_root(&relative) else {
        return Err(failure(
            "AssetWorkspacePathValidationError",
            resource,
            Some(json!({
                "name": "WorkspacePathOutsideRootError",
                "message": format!("Workspace file path must be relative to the project root: {relative}"),
            })),
        ));
    };
    let path = Path::new(&inside);
    if image_mime(path).is_none() {
        return Err(failure("AssetPreviewTypeValidationError", resource, None));
    }
    let Some(file) = canonical_file(&canonical_root, &inside) else {
        return Err(failure("AssetWorkspaceAssetNotFoundError", resource, None));
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let claims = json!({
        "version": 1, "kind": KIND,
        "workspaceRoot": canonical_root.to_string_lossy(), "relativePath": inside,
        "expiresAt": now_ms() + ASSET_TOKEN_TTL_MS,
    });
    let mut result = json!({
        "relativeUrl": format!("/api/assets/{}/{}", store.token(&claims), crate::attachments::urlencode(&name)),
        "expiresAt": claims["expiresAt"],
    });
    if let Some((width, height)) = image_dimensions(&file) {
        result["imageDimensions"] = json!({"width": width, "height": height});
    }
    Ok(result)
}

/// What a `GET /api/assets/{token}/{name}` for workspace claims serves, or `None`.
pub(crate) fn resolve(claims: &Value, name: &str) -> Option<ResolvedAsset> {
    let root = PathBuf::from(claims["workspaceRoot"].as_str()?);
    let relative = claims["relativePath"].as_str()?;
    if Path::new(relative).file_name()?.to_string_lossy() != name {
        return None;
    }
    // Checked again here: a link can be repointed after its URL was issued.
    let mime = image_mime(Path::new(relative))?;
    let file = canonical_file(
        &std::fs::canonicalize(&root).ok()?,
        within_root(relative)?.as_str(),
    )?;
    Some(ResolvedAsset {
        path: file,
        download: false,
        file_name: None,
        mime_type: None,
        content_type: Some(mime),
        content_security_policy: (mime == "image/svg+xml").then_some(SVG_CSP),
    })
}

/// `path` as a normalised path under the root (`/`-separated), or `None` when it is the root
/// itself or leaves it.
fn within_root(path: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The file at `relative` under `canonical_root`, when it is a regular file that really sits in
/// the root (a link out of it does not count).
fn canonical_file(canonical_root: &Path, relative: &str) -> Option<PathBuf> {
    let file = std::fs::canonicalize(canonical_root.join(relative)).ok()?;
    (file.starts_with(canonical_root) && file.is_file()).then_some(file)
}

/// `path.relative(root, target)` without touching the disk.
fn relative_to(root: &Path, target: &Path) -> String {
    let (root, target): (Vec<_>, Vec<_>) =
        (root.components().collect(), target.components().collect());
    let shared = root.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".to_owned(); root.len() - shared];
    parts.extend(
        target[shared..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}
