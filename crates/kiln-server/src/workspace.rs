//! Browsing and editing a workspace's files: `filesystem.*` and the `projects.*` file methods.
//! Payloads and failure shapes were captured from a real T3 server; the gate (a workspace must
//! be a project, a tracked folder, a managed worktree or a thread's worktree) matches it too.

use std::path::{Component, Path, PathBuf};

use kiln_protocol::auth::AuthScope;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError};

const READ_MAX_BYTES: u64 = 1024 * 1024;
/// Directories never indexed or listed as content.
const SKIPPED_DIRS: &[&str] = &[".git", "node_modules", "target", ".next", ".turbo", "dist"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowseInput {
    partial_path: String,
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct MetadataInput {
    paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListInput {
    cwd: String,
    directory_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchInput {
    cwd: String,
    query: String,
    limit: usize,
    kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadInput {
    cwd: String,
    relative_path: String,
    allow_missing: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteInput {
    cwd: String,
    relative_path: String,
    contents: String,
}

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    let o = orchestrator.clone();
    registry.register_unary(
        "filesystem.browse",
        AuthScope::FilesystemRead,
        move |_, input: BrowseInput| {
            let o = o.clone();
            async move {
                browse(&o, input)
                    .await
                    .map_err(|(input, message)| browse_error(&input, &message))
            }
        },
    );
    registry.register_unary(
        "filesystem.getMetadata",
        AuthScope::FilesystemRead,
        |_, input: MetadataInput| async move {
            let entries = tokio::task::spawn_blocking(move || {
                input
                    .paths
                    .iter()
                    .map(|p| metadata(Path::new(p)))
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(RpcError::defect)?;
            Ok(json!({"entries": entries}))
        },
    );
    registry.register_unary(
        "projects.listEntries",
        AuthScope::FilesystemRead,
        move |_, input: ListInput| async move {
            let list_error = |message: String| {
                RpcError::Fail(json!({
                    "_tag": "ProjectListEntriesError", "cwd": input.cwd,
                    "directoryPath": input.directory_path, "message": message,
                }))
            };
            let root = readable_workspace(&input.cwd).await.map_err(list_error)?;
            let directory = input.directory_path.clone();
            let entries = tokio::task::spawn_blocking(move || match directory {
                Some(directory) => list_directory(&root, &directory),
                None => Ok(index(&root)),
            })
            .await
            .map_err(RpcError::defect)?
            .map_err(list_error)?;
            Ok(json!({"entries": entries, "truncated": false}))
        },
    );
    registry.register_unary(
        "projects.searchEntries",
        AuthScope::FilesystemRead,
        move |_, input: SearchInput| async move {
            let root = readable_workspace(&input.cwd).await.map_err(|message| {
                RpcError::Fail(json!({
                    "_tag": "ProjectSearchEntriesError", "cwd": input.cwd,
                    "queryLength": input.query.len(), "limit": input.limit, "message": message,
                }))
            })?;
            let (query, limit, kind) = (input.query, input.limit, input.kind);
            let (entries, truncated) = tokio::task::spawn_blocking(move || {
                search(&index(&root), &query, limit, kind.as_deref())
            })
            .await
            .map_err(RpcError::defect)?;
            Ok(json!({"entries": entries, "truncated": truncated}))
        },
    );
    registry.register_unary(
        "projects.readFile",
        AuthScope::FilesystemRead,
        move |_, input: ReadInput| async move {
            let outcome = async {
                let root = readable_workspace(&input.cwd)
                    .await
                    .map_err(|m| FileFailure::outside(&m))?;
                let (relative, allow_missing) = (
                    input.relative_path.clone(),
                    input.allow_missing == Some(true),
                );
                tokio::task::spawn_blocking(move || read_file(&root, &relative, allow_missing))
                    .await
                    .map_err(|e| FileFailure::failed("read", &e.to_string()))?
            }
            .await;
            outcome.map_err(|f| {
                f.into_error(
                    "ProjectReadFileError",
                    "read",
                    &input.cwd,
                    &input.relative_path,
                )
            })
        },
    );
    let o = orchestrator.clone();
    registry.register_unary(
        "projects.writeFile",
        AuthScope::FilesystemWrite,
        move |_, input: WriteInput| {
            let o = o.clone();
            async move {
                let outcome = async {
                    let root = known_workspace(&o, &input.cwd)
                        .await
                        .map_err(|m| FileFailure::outside(&m))?;
                    let (relative, contents) =
                        (input.relative_path.clone(), input.contents.clone());
                    tokio::task::spawn_blocking(move || write_file(&root, &relative, &contents))
                        .await
                        .map_err(|e| FileFailure::failed("write-file", &e.to_string()))?
                }
                .await;
                outcome.map_err(|f| {
                    f.into_error(
                        "ProjectWriteFileError",
                        "write",
                        &input.cwd,
                        &input.relative_path,
                    )
                })
            }
        },
    );
}

// ---- the workspace gate ------------------------------------------------------------------

/// Roots a client may read and write: projects, their tracked folders, managed worktrees and the
/// worktrees threads work in.
async fn known_roots(o: &Orchestrator) -> Vec<PathBuf> {
    let mut roots = vec![o.inner.worktrees_dir.clone()];
    if let Ok(snapshot) = o.blocking(|store| store.shell_snapshot()).await {
        for project in &snapshot.projects {
            roots.push(PathBuf::from(&project.workspace_root));
            for folder in project.tracked_folders.iter().flatten() {
                roots.push(PathBuf::from(&folder.path));
            }
        }
        for thread in snapshot
            .threads
            .iter()
            .chain(snapshot.archived_threads.iter())
        {
            if let Some(path) = &thread.worktree_path {
                roots.push(PathBuf::from(path));
            }
        }
    }
    roots
}

/// Reads cover the whole OS account (the scope says so), so any existing folder will do.
async fn readable_workspace(cwd: &str) -> Result<PathBuf, String> {
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        std::fs::canonicalize(&cwd).map_err(|e| format!("Cannot read workspace '{cwd}': {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The canonical `cwd` when it is (inside) a known workspace.
pub(crate) async fn known_workspace(o: &Orchestrator, cwd: &str) -> Result<PathBuf, String> {
    let roots = known_roots(o).await;
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        let target = std::fs::canonicalize(&cwd).map_err(|_| unknown_workspace(&cwd))?;
        roots
            .iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .any(|root| target.starts_with(root))
            .then_some(target)
            .ok_or_else(|| unknown_workspace(&cwd))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn unknown_workspace(cwd: &str) -> String {
    format!(
        "'{cwd}' is not a registered project, a tracked folder, a managed worktree, or a thread's worktree."
    )
}

// ---- file reads and writes ----------------------------------------------------------------

struct FileFailure {
    failure: &'static str,
    operation: Option<&'static str>,
    cause: String,
}

impl FileFailure {
    fn outside(message: &str) -> Self {
        FileFailure {
            failure: "workspace_path_outside_root",
            operation: None,
            cause: message.to_owned(),
        }
    }
    fn failed(operation: &'static str, cause: &str) -> Self {
        FileFailure {
            failure: "operation_failed",
            operation: Some(operation),
            cause: cause.to_owned(),
        }
    }
    fn into_error(self, tag: &str, verb: &str, cwd: &str, relative: &str) -> RpcError {
        let mut error = json!({
            "_tag": tag, "cwd": cwd, "relativePath": relative, "failure": self.failure,
            "message": format!("Failed to {verb} workspace file '{relative}' in '{cwd}'."),
            "cause": {"name": "Error", "message": self.cause},
        });
        if let Some(operation) = self.operation {
            error["operation"] = json!(operation);
        }
        RpcError::Fail(error)
    }
}

/// `relative` inside `root`, refusing absolute paths and `..`.
fn resolve_relative(root: &Path, relative: &str) -> Result<PathBuf, FileFailure> {
    let path = Path::new(relative);
    let escapes = path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::Prefix(_) | Component::RootDir
            )
        });
    if escapes || relative.is_empty() {
        return Err(FileFailure::outside(&format!(
            "Workspace file path must be relative to the project root: {relative}"
        )));
    }
    Ok(root.join(path))
}

fn read_file(root: &Path, relative: &str, allow_missing: bool) -> Result<Value, FileFailure> {
    let target = resolve_relative(root, relative)?;
    let resolved = match std::fs::canonicalize(&target) {
        Ok(resolved) => resolved,
        Err(_) if allow_missing => {
            return Ok(json!({
                "relativePath": relative, "contents": "", "byteLength": 0,
                "truncated": false, "exists": false,
            }));
        }
        Err(error) => return Err(FileFailure::failed("realpath-target", &error.to_string())),
    };
    if !resolved.starts_with(root) {
        return Err(FileFailure {
            failure: "resolved_path_outside_root",
            operation: None,
            cause: "The file resolves outside the workspace.".into(),
        });
    }
    let meta =
        std::fs::metadata(&resolved).map_err(|e| FileFailure::failed("stat", &e.to_string()))?;
    if !meta.is_file() {
        return Err(FileFailure {
            failure: "path_not_file",
            operation: None,
            cause: "Not a file.".into(),
        });
    }
    let bytes = {
        use std::io::Read;
        let mut buffer = Vec::new();
        std::fs::File::open(&resolved)
            .and_then(|f| f.take(READ_MAX_BYTES).read_to_end(&mut buffer))
            .map_err(|e| FileFailure::failed("read", &e.to_string()))?;
        buffer
    };
    if bytes.contains(&0) {
        return Err(FileFailure {
            failure: "binary_file",
            operation: None,
            cause: "Binary file.".into(),
        });
    }
    Ok(json!({
        "relativePath": relative,
        "contents": String::from_utf8_lossy(&bytes),
        "byteLength": meta.len(),
        "truncated": meta.len() > READ_MAX_BYTES,
    }))
}

fn outside(cause: &str) -> FileFailure {
    FileFailure {
        failure: "resolved_path_outside_root",
        operation: None,
        cause: cause.to_owned(),
    }
}

/// The nearest ancestor of `path` that exists, canonicalised.
fn existing_ancestor(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path;
    loop {
        match std::fs::canonicalize(current) {
            Ok(real) => return Ok(real),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                current = current.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn write_file(root: &Path, relative: &str, contents: &str) -> Result<Value, FileFailure> {
    let target = resolve_relative(root, relative)?;
    if let Some(parent) = target.parent() {
        // Nothing is created before every existing part of the path is known to stay inside.
        let anchor = existing_ancestor(parent)
            .map_err(|e| FileFailure::failed("realpath-target", &e.to_string()))?;
        if !anchor.starts_with(root) {
            return Err(outside("The file resolves outside the workspace."));
        }
        std::fs::create_dir_all(parent)
            .map_err(|e| FileFailure::failed("make-directory", &e.to_string()))?;
        let resolved = std::fs::canonicalize(parent)
            .map_err(|e| FileFailure::failed("realpath-target", &e.to_string()))?;
        if !resolved.starts_with(root) {
            return Err(outside("The file resolves outside the workspace."));
        }
    }
    // A symlink at the leaf would carry the write wherever it points.
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        let real = std::fs::canonicalize(&target)
            .map_err(|e| FileFailure::failed("realpath-target", &e.to_string()))?;
        if !real.starts_with(root) {
            return Err(outside("The file resolves outside the workspace."));
        }
    }
    std::fs::write(&target, contents)
        .map_err(|e| FileFailure::failed("write-file", &e.to_string()))?;
    Ok(json!({"relativePath": relative}))
}

// ---- directory listings ------------------------------------------------------------------

fn metadata(path: &Path) -> Value {
    let Ok(meta) = std::fs::metadata(path) else {
        return Value::Null;
    };
    if meta.is_dir() {
        json!({"kind": "directory"})
    } else if meta.is_file() {
        let mut entry = json!({"kind": "file", "byteLength": meta.len()});
        if let Some(mime) = mime_of(path) {
            entry["mimeType"] = json!(mime);
        }
        entry
    } else {
        json!({"kind": "other"})
    }
}

fn mime_of(path: &Path) -> Option<&'static str> {
    Some(match path.extension()?.to_str()?.to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        _ => return None,
    })
}

fn browse_error(input: &BrowseInput, message: &str) -> RpcError {
    RpcError::Fail(json!({
        "_tag": "FilesystemBrowseError", "partialPath": input.partial_path, "cwd": input.cwd,
        "message": message,
    }))
}

async fn browse(o: &Orchestrator, input: BrowseInput) -> Result<Value, (BrowseInput, String)> {
    let _ = o;
    let partial = input.partial_path.clone();
    let cwd = input.cwd.clone();
    let result =
        tokio::task::spawn_blocking(move || browse_blocking(&partial, cwd.as_deref())).await;
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(message)) => Err((input, message)),
        Err(error) => Err((input, error.to_string())),
    }
}

pub(crate) fn expand_home(path: &str) -> PathBuf {
    expand_home_in(path, std::env::home_dir().as_deref())
}

fn expand_home_in(path: &str, home: Option<&Path>) -> PathBuf {
    if (path == "~" || path.starts_with("~/"))
        && let Some(home) = home
    {
        return home.join(path.trim_start_matches('~').trim_start_matches('/'));
    }
    PathBuf::from(path)
}

fn browse_blocking(partial: &str, cwd: Option<&str>) -> Result<Value, String> {
    let expanded = expand_home(partial);
    let resolved = if expanded.is_absolute() {
        expanded
    } else {
        match cwd {
            Some(cwd) => Path::new(cwd).join(&expanded),
            None => {
                return Err(format!(
                    "A current project is required to browse relative workspace path '{partial}'."
                ));
            }
        }
    };
    let ends_with_separator = partial.ends_with('/') || partial.ends_with('\\') || partial == "~";
    let (parent, prefix) = if ends_with_separator {
        (normalize(&resolved), String::new())
    } else {
        let parent = resolved
            .parent()
            .map(normalize)
            .unwrap_or_else(|| PathBuf::from("/"));
        let prefix = resolved
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        (parent, prefix)
    };
    let show_hidden = ends_with_separator || prefix.starts_with('.');
    let lower = prefix.to_lowercase();
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    match std::fs::read_dir(&parent) {
        Ok(dir) => {
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.to_lowercase().starts_with(&lower)
                    || (!show_hidden && name.starts_with('.'))
                {
                    continue;
                }
                // A symlink to a directory browses as a directory.
                if std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
                    entries.push((name.clone(), parent.join(&name)));
                }
            }
        }
        Err(error) if matches!(error.kind(), std::io::ErrorKind::PermissionDenied) => {}
        Err(error) => return Err(format!("Unable to browse '{}': {error}", parent.display())),
    }
    entries.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    Ok(json!({
        "parentPath": parent.display().to_string(),
        "entries": entries.into_iter()
            .map(|(name, full)| json!({"name": name, "fullPath": full.display().to_string()}))
            .collect::<Vec<_>>(),
    }))
}

/// Resolves a project or clone destination on the server's filesystem.
pub(crate) fn project_path(path: &str) -> std::io::Result<PathBuf> {
    let path = expand_home(path.trim());
    Ok(normalize(&if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    }))
}

/// Drops `.` and trailing separators, resolving `..` lexically (as `path.resolve` does).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Case-insensitive with digit runs compared as numbers (`localeCompare(..., {numeric: true})`).
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, _) => return std::cmp::Ordering::Less,
            (_, None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut digits = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(c);
                        it.next();
                    }
                    digits.trim_start_matches('0').to_owned()
                };
                let (x, y) = (take(&mut a), take(&mut b));
                let order = x.len().cmp(&y.len()).then_with(|| x.cmp(&y));
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
                a.next();
                b.next();
            }
        }
    }
}

fn list_directory(root: &Path, directory: &str) -> Result<Vec<Value>, String> {
    let relative = directory.trim_matches('/');
    if Path::new(relative).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) || relative.split('/').any(|s| s == ".git")
    {
        return Err("Directory must be inside the workspace and not inside .git.".into());
    }
    let target = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let dir = std::fs::read_dir(&target).map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        let kind = if meta.is_dir() {
            "directory"
        } else if meta.is_file() {
            "file"
        } else {
            continue;
        };
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        entries.push((path, kind));
    }
    entries.sort();
    let ignored = ignored_among(
        root,
        &entries.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
    );
    Ok(entries
        .into_iter()
        .map(|(path, kind)| {
            let mut entry = json!({"path": path, "kind": kind});
            if ignored.contains(&path) {
                entry["ignored"] = json!(true);
            }
            entry
        })
        .collect())
}

/// Which of `paths` git ignores (empty outside a repository).
fn ignored_among(root: &Path, paths: &[String]) -> std::collections::HashSet<String> {
    use std::io::Write;
    let mut ignored = std::collections::HashSet::new();
    if paths.is_empty() {
        return ignored;
    }
    let Ok(mut child) = std::process::Command::new("git")
        .args([
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "-z",
            "--stdin",
        ])
        .current_dir(root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return ignored;
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Written beside the read below: a long list would otherwise fill both pipes.
        let input: String = paths.iter().map(|p| format!("{p}\0")).collect();
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
    }
    if let Ok(out) = child.wait_with_output() {
        for path in String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|p| !p.is_empty())
        {
            ignored.insert(path.to_owned());
        }
    }
    ignored
}

/// Every file and folder of the workspace, folders before their contents, minus `.git`.
fn index(root: &Path) -> Vec<Value> {
    let mut files: Vec<String> = git_files(root).unwrap_or_else(|| walk(root));
    files.sort();
    let mut seen = std::collections::BTreeSet::new();
    let mut entries: Vec<(String, &'static str)> = Vec::new();
    for file in files {
        let mut prefix = String::new();
        let segments: Vec<&str> = file.split('/').collect();
        for segment in &segments[..segments.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            if seen.insert(prefix.clone()) {
                entries.push((prefix.clone(), "directory"));
            }
        }
        entries.push((file, "file"));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .map(|(path, kind)| json!({"path": path, "kind": kind}))
        .collect()
}

fn git_files(root: &Path) -> Option<Vec<String>> {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|p| !p.is_empty() && root.join(p).is_file())
        .map(str::to_owned)
        .collect();
    files.dedup();
    Some(files)
}

fn walk(root: &Path) -> Vec<String> {
    fn visit(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                if !SKIPPED_DIRS.contains(&name.as_str()) {
                    visit(root, &path, out);
                }
            } else if meta.is_file()
                && let Ok(relative) = path.strip_prefix(root)
            {
                out.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    visit(root, root, &mut out);
    out
}

/// Entries whose path matches `query`, best matches first.
fn search(entries: &[Value], query: &str, limit: usize, kind: Option<&str>) -> (Vec<Value>, bool) {
    let query = query
        .trim()
        .trim_start_matches(['@', '.', '/'])
        .to_lowercase();
    let mut scored: Vec<(u8, usize, &Value)> = entries
        .iter()
        .filter(|e| kind.is_none_or(|k| e["kind"] == k))
        .filter_map(|entry| {
            let path = entry["path"].as_str()?.to_lowercase();
            let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
            let score = if query.is_empty() {
                3
            } else if name == query {
                0
            } else if name.starts_with(&query) {
                1
            } else if name.contains(&query) {
                2
            } else if path.contains(&query) {
                3
            } else if is_subsequence(&query, &path) {
                4
            } else {
                return None;
            };
            Some((score, path.len(), entry))
        })
        .collect();
    scored.sort_by_key(|(score, len, _)| (*score, *len));
    let truncated = scored.len() > limit;
    (
        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, e)| e.clone())
            .collect(),
        truncated,
    )
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|n| chars.any(|h| h == n))
}

/// Find independent Git repositories under a project root. Wrapper directories are searched
/// one level down, and linked worktrees and submodules follow their own repository.
pub(crate) async fn discover_project_repositories(
    root: &Path,
    real_root: &Path,
) -> Vec<kiln_protocol::orchestration::TrackedFolder> {
    async fn children(path: &Path) -> Vec<PathBuf> {
        let Ok(mut entries) = tokio::fs::read_dir(path).await else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with('.') && name != "node_modules" {
                paths.push(entry.path());
            }
        }
        paths.sort();
        paths
    }

    async fn owns_history(path: &Path) -> bool {
        tokio::fs::metadata(path.join(".git"))
            .await
            .is_ok_and(|metadata| metadata.is_dir())
    }

    let ignored: Vec<PathBuf> = kiln_git::project_file::load_t3_project_file(root)
        .await
        .and_then(|config| config.ignore_repositories)
        .unwrap_or_default()
        .into_iter()
        .map(|path| normalize(&root.join(path)))
        .collect();
    if ignored.iter().any(|path| root.starts_with(path)) {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for folder in children(root).await {
        if owns_history(&folder).await {
            candidates.push(folder);
        } else if !tokio::fs::try_exists(folder.join(".git"))
            .await
            .unwrap_or(false)
        {
            for nested in children(&folder).await {
                if owns_history(&nested).await {
                    candidates.push(nested);
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for path in candidates {
        if ignored.iter().any(|ignored| path.starts_with(ignored)) {
            continue;
        }
        let Ok(real) = tokio::fs::canonicalize(&path).await else {
            continue;
        };
        if !real.starts_with(real_root) || real == real_root || !seen.insert(real) {
            continue;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let name = name
            .trim()
            .chars()
            .scan(0, |length, ch| {
                *length += ch.len_utf16();
                (*length <= 128).then_some(ch)
            })
            .collect::<String>()
            .trim_end()
            .to_owned();
        if !name.is_empty() {
            found.push(kiln_protocol::orchestration::TrackedFolder {
                path: path.to_string_lossy().into_owned(),
                name,
                discovered: Some(true),
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::expand_home_in;

    #[test]
    fn a_leading_tilde_means_the_home_folder() {
        let home = Some(Path::new("/home/me"));
        assert_eq!(expand_home_in("~", home), Path::new("/home/me"));
        assert_eq!(
            expand_home_in("~/code/app", home),
            Path::new("/home/me/code/app")
        );
        assert_eq!(expand_home_in("/srv/app", home), Path::new("/srv/app"));
        assert_eq!(expand_home_in("~other/app", home), Path::new("~other/app"));
        assert_eq!(expand_home_in("~/app", None), Path::new("~/app"));
    }
}
