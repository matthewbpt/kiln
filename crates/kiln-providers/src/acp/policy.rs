//! Who answers an ACP `session/request_permission`: T3 itself or the user.
//!
//! ACP agents ask the client before acting; T3 answers from its runtime mode instead of
//! relaying every prompt (`clientPolicy.ts` `acpPermissionDisposition`). Only the parts of
//! the TS policy that apply when the runtime policy carries no Codex-shaped
//! `approvalPolicy`/`sandboxPolicy` are ported: `kiln-providers` never sets either, so those
//! branches are the live ones. The literal tables are in the tests of this module and
//! in [`crate::antigravity`].

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::provider::RuntimeMode;

/// What to do with a permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Approve it without asking (the `allow_once` option).
    Allow,
    /// Show it to the user.
    Ask,
    /// Reject it (the `reject_once` option).
    Deny,
}

/// The policy inputs a decision needs.
#[derive(Debug, Clone, Copy)]
pub struct PolicyContext<'a> {
    pub runtime_mode: RuntimeMode,
    /// The thread's working directory.
    pub cwd: &'a Path,
    /// The thread's other folders; file changes there stay "in the workspace" too.
    pub extra_roots: &'a [PathBuf],
}

/// Every path a tool call touches, or `Unknown` when any part of it could not be read.
/// An unknown change is never auto-approved by a folder check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedPaths {
    Known(Vec<String>),
    Unknown,
}

const MAX_CHANGED_PATHS: usize = 256;
const RAW_INPUT_PATH_KEYS: [&str; 3] = ["path", "filePath", "file_path"];

/// The one reading of which files a tool call changes: its `locations`, its diffs and the
/// path keys of its raw input (`acpChangedPathsOfToolCall`).
pub fn changed_paths_of_tool_call(tool_call: &Value) -> ChangedPaths {
    let mut found = Collector {
        paths: Vec::new(),
        complete: true,
    };
    match tool_call.get("locations") {
        Some(Value::Array(locations)) => {
            for location in locations {
                found.require(&location["path"]);
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => found.complete = false,
    }
    match tool_call.get("content") {
        Some(Value::Array(entries)) => {
            for entry in entries {
                match entry["type"].as_str() {
                    Some("content" | "terminal") => {}
                    Some("diff") => found.diff(entry),
                    _ => found.complete = false,
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => found.complete = false,
    }
    if let Some(input) = tool_call.get("rawInput").and_then(Value::as_object) {
        for key in RAW_INPUT_PATH_KEYS {
            if let Some(value) = input.get(key).filter(|v| !v.is_null()) {
                found.require(value);
            }
        }
    }
    if found.complete && found.paths.len() <= MAX_CHANGED_PATHS {
        ChangedPaths::Known(found.paths)
    } else {
        ChangedPaths::Unknown
    }
}

struct Collector {
    paths: Vec<String>,
    complete: bool,
}

impl Collector {
    fn require(&mut self, value: &Value) {
        match checkable_path(value) {
            Some(path) => {
                if !self.paths.contains(&path) {
                    self.paths.push(path);
                }
            }
            None => self.complete = false,
        }
    }

    fn diff(&mut self, entry: &Value) {
        match entry.get("changes") {
            None | Some(Value::Null) => self.require(&entry["path"]),
            Some(Value::Array(changes)) => {
                if !matches!(entry.get("path"), None | Some(Value::Null)) {
                    self.require(&entry["path"]);
                }
                for change in changes {
                    match change["operation"].as_str() {
                        Some("move") => {
                            self.require(&change["oldPath"]);
                            self.require(&change["path"]);
                        }
                        // A copy only reads its source.
                        Some("add" | "delete" | "modify" | "copy") => self.require(&change["path"]),
                        // An unknown operation may write where its fields do not show.
                        _ => self.complete = false,
                    }
                }
            }
            Some(_) => self.complete = false,
        }
    }
}

/// The path as given when policy can resolve it the way the agent will. Blank strings,
/// non-strings and NUL bytes name no file; a relative path that starts with `~`, has a URL
/// scheme or uses backslashes may mean another file to the agent than to a join with `cwd`.
fn checkable_path(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.trim().is_empty() || text.contains('\0') {
        return None;
    }
    if Path::new(text).is_absolute() {
        return Some(text.to_string());
    }
    let has_scheme = text.split_once(':').is_some_and(|(scheme, _)| {
        scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    if text.starts_with('~') || has_scheme || text.contains('\\') {
        return None;
    }
    Some(text.to_string())
}

fn is_read_kind(kind: &str) -> bool {
    matches!(kind, "read" | "search" | "think")
}

fn is_mutation_kind(kind: &str) -> bool {
    matches!(kind, "edit" | "delete" | "move")
}

/// `acpOperationDisposition` with no `approvalPolicy` and no `sandboxPolicy`.
pub fn acp_disposition(
    ctx: &PolicyContext<'_>,
    kind: Option<&str>,
    changed: &ChangedPaths,
) -> Disposition {
    let kind = kind.unwrap_or("other");
    if is_read_kind(kind) {
        return Disposition::Allow;
    }
    match ctx.runtime_mode {
        RuntimeMode::ApprovalRequired => Disposition::Ask,
        RuntimeMode::AutoAcceptEdits => {
            // Auto-accept covers file changes in the thread's own folders; the user decides the rest.
            if is_mutation_kind(kind) && stays_in_workspace(ctx, changed) {
                Disposition::Allow
            } else {
                Disposition::Ask
            }
        }
        RuntimeMode::Auto | RuntimeMode::FullAccess => Disposition::Allow,
    }
}

/// `acpPermissionDisposition` for one `session/request_permission` `toolCall`.
pub fn disposition_for_tool_call(ctx: &PolicyContext<'_>, tool_call: &Value) -> Disposition {
    acp_disposition(
        ctx,
        tool_call["kind"].as_str(),
        &changed_paths_of_tool_call(tool_call),
    )
}

/// True when the change names at least one path and every path is inside `cwd` or one of
/// the thread's extra roots, after resolving symlinks (`acpMutationStaysInWorkspace`).
fn stays_in_workspace(ctx: &PolicyContext<'_>, changed: &ChangedPaths) -> bool {
    let ChangedPaths::Known(paths) = changed else {
        return false;
    };
    if paths.is_empty() {
        return false;
    }
    let mut roots = Vec::new();
    if let Some(root) = canonical_for_containment(ctx.cwd) {
        roots.push(root);
    }
    for extra in ctx.extra_roots {
        let resolved = if extra.is_absolute() {
            extra.clone()
        } else {
            ctx.cwd.join(extra)
        };
        if let Some(root) = canonical_for_containment(&resolved) {
            roots.push(root);
        }
    }
    if roots.is_empty() {
        return false;
    }
    paths.iter().all(|path| {
        let path = Path::new(path);
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            ctx.cwd.join(path)
        };
        canonical_for_containment(&resolved)
            .is_some_and(|canonical| roots.iter().any(|root| canonical.starts_with(root)))
    })
}

/// Canonicalises the deepest existing ancestor and re-appends the missing tail, so a symlink
/// above not-yet-created files cannot escape. Fails closed (`None`) on any other error.
/// `..` is resolved by the filesystem walk, never lexically.
fn canonical_for_containment(path: &Path) -> Option<PathBuf> {
    let mut candidate = path.to_path_buf();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&candidate) {
            Ok(real) => {
                let mut result = real;
                for part in missing.iter().rev() {
                    result.push(part);
                }
                return Some(normalize_missing_tail(result));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        // A dangling symlink exists but cannot be canonicalised: not "missing".
        if std::fs::symlink_metadata(&candidate).is_ok() {
            return None;
        }
        let name = candidate.file_name()?.to_os_string();
        if name == ".." || name == "." {
            // `a/missing/../b`: the walk cannot resolve it, so refuse.
            return None;
        }
        missing.push(name);
        candidate = candidate.parent()?.to_path_buf();
    }
}

fn normalize_missing_tail(path: PathBuf) -> PathBuf {
    // Only needed for tails like `new/./x`; `..` components never reach here.
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn workspace() -> tempdir::Dir {
        tempdir::Dir::new()
    }

    /// A throwaway directory without a dev-dependency.
    mod tempdir {
        use std::path::{Path, PathBuf};

        pub struct Dir(PathBuf);
        impl Dir {
            pub fn new() -> Self {
                let path =
                    std::env::temp_dir().join(format!("kiln-policy-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&path).unwrap();
                Self(std::fs::canonicalize(path).unwrap())
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    fn ctx<'a>(mode: RuntimeMode, cwd: &'a Path) -> PolicyContext<'a> {
        PolicyContext {
            runtime_mode: mode,
            cwd,
            extra_roots: &[],
        }
    }

    fn edit(path: &str) -> Value {
        json!({"toolCallId": "t1", "kind": "edit", "locations": [{"path": path}]})
    }

    #[test]
    fn reads_are_allowed_in_every_mode() {
        let dir = workspace();
        for mode in [
            RuntimeMode::ApprovalRequired,
            RuntimeMode::AutoAcceptEdits,
            RuntimeMode::Auto,
            RuntimeMode::FullAccess,
        ] {
            for kind in ["read", "search", "think"] {
                let call = json!({"kind": kind});
                assert_eq!(
                    disposition_for_tool_call(&ctx(mode, dir.path()), &call),
                    Disposition::Allow,
                    "{mode:?} {kind}"
                );
            }
        }
    }

    #[test]
    fn approval_required_asks_for_everything_that_is_not_a_read() {
        let dir = workspace();
        let policy = ctx(RuntimeMode::ApprovalRequired, dir.path());
        for kind in ["execute", "edit", "delete", "move", "fetch", "other"] {
            let call = json!({"kind": kind});
            assert_eq!(
                disposition_for_tool_call(&policy, &call),
                Disposition::Ask,
                "{kind}"
            );
        }
        // A missing kind counts as "other".
        assert_eq!(
            disposition_for_tool_call(&policy, &json!({})),
            Disposition::Ask
        );
    }

    #[test]
    fn full_access_and_auto_allow_everything() {
        let dir = workspace();
        for mode in [RuntimeMode::FullAccess, RuntimeMode::Auto] {
            for kind in ["execute", "edit", "delete", "move", "fetch", "other"] {
                assert_eq!(
                    disposition_for_tool_call(&ctx(mode, dir.path()), &json!({"kind": kind})),
                    Disposition::Allow,
                    "{mode:?} {kind}"
                );
            }
        }
    }

    #[test]
    fn auto_accept_edits_allows_edits_inside_the_workspace_and_asks_for_the_rest() {
        let dir = workspace();
        let policy = ctx(RuntimeMode::AutoAcceptEdits, dir.path());
        let inside = dir.path().join("src/new.rs");
        assert_eq!(
            disposition_for_tool_call(&policy, &edit(inside.to_str().unwrap())),
            Disposition::Allow,
            "absolute path in a directory that does not exist yet"
        );
        assert_eq!(
            disposition_for_tool_call(&policy, &edit("src/lib.rs")),
            Disposition::Allow,
            "relative paths join the working directory"
        );
        for outside in ["/etc/hosts", "../escape.rs", "~/x", "file:///x"] {
            assert_eq!(
                disposition_for_tool_call(&policy, &edit(outside)),
                Disposition::Ask,
                "{outside}"
            );
        }
        // Commands, fetches and edits with no readable path are the user's call.
        for call in [
            json!({"kind": "execute", "rawInput": {"command": "ls"}}),
            json!({"kind": "fetch"}),
            json!({"kind": "edit"}),
            json!({"kind": "edit", "locations": [{"path": 5}]}),
        ] {
            assert_eq!(
                disposition_for_tool_call(&policy, &call),
                Disposition::Ask,
                "{call}"
            );
        }
    }

    #[test]
    fn auto_accept_edits_checks_every_path_of_a_change() {
        let dir = workspace();
        let policy = ctx(RuntimeMode::AutoAcceptEdits, dir.path());
        let inside = dir.path().join("a.rs");
        let call = json!({"kind": "edit", "locations": [{"path": inside}],
            "content": [{"type": "diff", "path": "/etc/passwd", "oldText": "", "newText": "x"}]});
        assert_eq!(disposition_for_tool_call(&policy, &call), Disposition::Ask);
        let call = json!({"kind": "move", "content": [{"type": "diff", "changes": [
            {"operation": "move", "oldPath": "a.rs", "path": "b.rs"}]}]});
        assert_eq!(
            disposition_for_tool_call(&policy, &call),
            Disposition::Allow
        );
        let call = json!({"kind": "edit", "content": [{"type": "diff", "changes": [
            {"operation": "teleport", "path": "a.rs"}]}]});
        assert_eq!(disposition_for_tool_call(&policy, &call), Disposition::Ask);
    }

    #[test]
    fn a_symlink_out_of_the_workspace_is_outside_it() {
        let dir = workspace();
        let outside = workspace();
        std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let policy = ctx(RuntimeMode::AutoAcceptEdits, dir.path());
        assert_eq!(
            disposition_for_tool_call(&policy, &edit("link/secret.txt")),
            Disposition::Ask
        );
        assert_eq!(
            disposition_for_tool_call(&policy, &edit("link/not-yet-created.txt")),
            Disposition::Ask
        );
    }

    #[test]
    fn extra_roots_count_as_workspace() {
        let dir = workspace();
        let extra = workspace();
        let roots = [extra.path().to_path_buf()];
        let policy = PolicyContext {
            runtime_mode: RuntimeMode::AutoAcceptEdits,
            cwd: dir.path(),
            extra_roots: &roots,
        };
        let target = extra.path().join("x.rs");
        assert_eq!(
            disposition_for_tool_call(&policy, &edit(target.to_str().unwrap())),
            Disposition::Allow
        );
    }

    #[test]
    fn raw_input_path_keys_are_changed_paths() {
        let call = json!({"kind": "edit", "rawInput": {"file_path": "a.rs"}});
        assert_eq!(
            changed_paths_of_tool_call(&call),
            ChangedPaths::Known(vec!["a.rs".into()])
        );
        let call = json!({"kind": "edit", "rawInput": {"filePath": "../a.rs", "path": "b.rs"}});
        assert_eq!(
            changed_paths_of_tool_call(&call),
            ChangedPaths::Known(vec!["b.rs".into(), "../a.rs".into()])
        );
        let call = json!({"kind": "edit", "rawInput": {"path": "C:\\x"}});
        assert_eq!(changed_paths_of_tool_call(&call), ChangedPaths::Unknown);
    }
}
