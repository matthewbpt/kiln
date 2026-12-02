//! `fs/read_text_file`: serving the agent's file reads from T3 (`AntigravityClientFiles.ts`).
//! Reads are confined to the session's allowed roots after resolving symlinks.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const INVALID_PARAMS: i64 = -32602;
const RESOURCE_NOT_FOUND: i64 = -32002;
const INTERNAL_ERROR: i64 = -32603;

/// A JSON-RPC error to answer the agent with.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FileError {
    pub code: i64,
    pub message: String,
}

fn invalid(message: String) -> FileError {
    FileError {
        code: INVALID_PARAMS,
        message,
    }
}

/// Resolves all symlinks (including the final component), canonicalising the deepest
/// existing ancestor so a link above missing directories cannot escape the roots.
fn resolve(cwd: &Path, roots: &[PathBuf], request_path: &str) -> Result<PathBuf, FileError> {
    let outside = || {
        invalid(format!(
            "Path '{request_path}' is outside the session workspace."
        ))
    };
    let requested = Path::new(request_path);
    let resolved = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        cwd.join(requested)
    };
    let mut candidate = resolved;
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let real = loop {
        match std::fs::canonicalize(&candidate) {
            Ok(real) => {
                let mut real = real;
                for part in missing.iter().rev() {
                    real.push(part);
                }
                break real;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(outside()),
        }
        // Walk up only past missing entries, never dangling or unreadable links.
        if std::fs::symlink_metadata(&candidate).is_ok() {
            return Err(outside());
        }
        let Some(name) = candidate.file_name().map(|n| n.to_os_string()) else {
            return Err(outside());
        };
        missing.push(name);
        let Some(parent) = candidate.parent() else {
            return Err(outside());
        };
        candidate = parent.to_path_buf();
    };
    let inside = roots.iter().any(|root| {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        real.starts_with(root)
    });
    if inside { Ok(real) } else { Err(outside()) }
}

/// Answers `fs/read_text_file {sessionId, path, line?, limit?}`.
pub(crate) fn read_text_file(
    params: &Value,
    cwd: &Path,
    allowed_roots: &[PathBuf],
) -> Result<Value, FileError> {
    let path = params["path"]
        .as_str()
        .ok_or_else(|| invalid("path is required".into()))?;
    let real = resolve(cwd, allowed_roots, path)?;
    let metadata = std::fs::metadata(&real).map_err(|_| FileError {
        code: RESOURCE_NOT_FOUND,
        message: format!("File '{path}' not found."),
    })?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(invalid(format!(
            "File '{path}' is not a readable text file under {MAX_BYTES} bytes."
        )));
    }
    let bytes = std::fs::read(&real).map_err(|_| FileError {
        code: INTERNAL_ERROR,
        message: format!("Could not read '{path}'."),
    })?;
    let text = String::from_utf8(bytes)
        .map_err(|_| invalid(format!("File '{path}' is not a UTF-8 text file.")))?;
    if text.contains('\0') {
        return Err(invalid(format!("File '{path}' contains binary data.")));
    }
    let line = params["line"].as_u64();
    let limit = params["limit"].as_u64();
    if line.is_none() && limit.is_none() {
        return Ok(json!({"content": text}));
    }
    // ACP lines are 1-indexed. `limit` is a line count.
    let lines: Vec<&str> = text.split('\n').collect();
    let start = (line.unwrap_or(1).max(1) - 1) as usize;
    let end = match limit {
        Some(limit) => lines.len().min(start.saturating_add(limit as usize)),
        None => lines.len(),
    };
    let content = lines.get(start..end.max(start)).unwrap_or(&[]).join("\n");
    Ok(json!({"content": content}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiln-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn reads_inside_the_workspace_with_line_and_limit() {
        let cwd = scratch();
        std::fs::write(cwd.join("a.txt"), "one\ntwo\nthree\nfour").unwrap();
        let roots = [cwd.clone()];
        let read = |params: Value| read_text_file(&params, &cwd, &roots);
        assert_eq!(
            read(json!({"path": "a.txt"})).unwrap(),
            json!({"content": "one\ntwo\nthree\nfour"})
        );
        assert_eq!(
            read(json!({"path": cwd.join("a.txt"), "line": 2, "limit": 2})).unwrap(),
            json!({"content": "two\nthree"})
        );
        assert_eq!(
            read(json!({"path": "a.txt", "line": 4})).unwrap(),
            json!({"content": "four"})
        );
        assert_eq!(
            read(json!({"path": "a.txt", "line": 9})).unwrap(),
            json!({"content": ""})
        );
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn refuses_paths_outside_the_roots_and_unreadable_files() {
        let cwd = scratch();
        let other = scratch();
        std::fs::write(other.join("secret.txt"), "x").unwrap();
        std::fs::write(cwd.join("bin"), [0u8, 159, 146, 150]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, cwd.join("link")).unwrap();
        let roots = [cwd.clone()];
        let read = |path: &str| read_text_file(&json!({"path": path}), &cwd, &roots);
        assert_eq!(
            read(other.join("secret.txt").to_str().unwrap())
                .unwrap_err()
                .code,
            INVALID_PARAMS
        );
        assert_eq!(read("../x").unwrap_err().code, INVALID_PARAMS);
        #[cfg(unix)]
        assert_eq!(read("link/secret.txt").unwrap_err().code, INVALID_PARAMS);
        assert_eq!(read("missing.txt").unwrap_err().code, RESOURCE_NOT_FOUND);
        assert_eq!(read("bin").unwrap_err().code, INVALID_PARAMS);
        let _ = std::fs::remove_dir_all(cwd);
        let _ = std::fs::remove_dir_all(other);
    }
}
