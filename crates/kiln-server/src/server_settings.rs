//! Kiln's own server settings, kept in `<home>/settings.json` next to the ones T3 defines. They
//! are read where they are used. `worktreeBranchPrefix` is never sent to clients;
//! `worktreeManager` is (see [`crate::settings_store`]), so Settings can switch it.

use std::path::Path;

use kiln_git::worktree::{DEFAULT_WORKTREE_BRANCH_PREFIX, WorktreeManager, Worktrunk};
use serde_json::Value;

/// `settings.json` key: the prefix of generated worktree branches (`kiln` makes `kiln/<hex>`).
pub const WORKTREE_BRANCH_PREFIX_KEY: &str = "worktreeBranchPrefix";

/// The prefix generated worktree branches get: `worktreeBranchPrefix` from `settings.json`
/// (a trailing `/` is dropped), or `kiln` when it is missing or not a plain branch-name part.
pub fn worktree_branch_prefix(home: &Path) -> String {
    let configured = setting(home, WORKTREE_BRANCH_PREFIX_KEY)
        .and_then(|value| value.as_str().map(str::to_owned));
    match configured {
        None => DEFAULT_WORKTREE_BRANCH_PREFIX.to_owned(),
        Some(raw) => {
            let prefix = raw.trim().trim_end_matches('/');
            if valid_prefix(prefix) {
                prefix.to_owned()
            } else {
                tracing::warn!(
                    "ignoring {WORKTREE_BRANCH_PREFIX_KEY} {raw:?}: use letters, digits, '.', '_' or '-'"
                );
                DEFAULT_WORKTREE_BRANCH_PREFIX.to_owned()
            }
        }
    }
}

/// `settings.json` key: what makes and removes worktrees, `"git"` (the default) or
/// `"worktrunk"` (the `wt` CLI, so worktrunk's path template and hooks apply).
pub const WORKTREE_MANAGER_KEY: &str = "worktreeManager";

/// The values `worktreeManager` takes, the default first.
pub const WORKTREE_MANAGERS: [&str; 2] = ["git", "worktrunk"];

/// The [`WorktreeManager`] `worktreeManager` in `settings.json` names; git when it is missing or
/// unknown.
pub fn worktree_manager(home: &Path) -> WorktreeManager {
    match setting(home, WORKTREE_MANAGER_KEY) {
        None => WorktreeManager::Git,
        Some(Value::String(name)) if name == "git" => WorktreeManager::Git,
        Some(Value::String(name)) if name == "worktrunk" => {
            WorktreeManager::Worktrunk(Worktrunk::default())
        }
        Some(other) => {
            tracing::warn!("ignoring {WORKTREE_MANAGER_KEY} {other}: use \"git\" or \"worktrunk\"");
            WorktreeManager::Git
        }
    }
}

/// `settings.json` key: MCP servers whose sign-in notice the user turned off.
pub const DISMISSED_MCP_SIGN_INS_KEY: &str = "dismissedMcpSignIns";

/// The MCP servers whose sign-in notice the user turned off (`dismissedMcpSignIns`).
pub fn dismissed_mcp_sign_ins(home: &Path) -> Vec<String> {
    setting(home, DISMISSED_MCP_SIGN_INS_KEY)
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// One key of `<home>/settings.json`, if the file holds it.
fn setting(home: &Path, key: &str) -> Option<Value> {
    let text = std::fs::read_to_string(home.join("settings.json")).ok()?;
    serde_json::from_str::<Value>(&text).ok()?.get(key).cloned()
}

fn valid_prefix(prefix: &str) -> bool {
    prefix
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !prefix.ends_with(".lock")
        && !prefix.contains("..")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_settings(text: &str) -> String {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("settings.json"), text).unwrap();
        worktree_branch_prefix(home.path())
    }

    #[test]
    fn defaults_to_kiln() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(worktree_branch_prefix(home.path()), "kiln");
        assert_eq!(
            with_settings(r#"{"sidebarAutoSettleAfterDays": 3}"#),
            "kiln"
        );
        assert_eq!(with_settings("not json"), "kiln");
    }

    #[test]
    fn the_setting_names_the_prefix() {
        assert_eq!(with_settings(r#"{"worktreeBranchPrefix": "t3"}"#), "t3");
        assert_eq!(
            with_settings(r#"{"worktreeBranchPrefix": "team/"}"#),
            "team"
        );
    }

    fn manager_with(text: &str) -> WorktreeManager {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("settings.json"), text).unwrap();
        worktree_manager(home.path())
    }

    #[test]
    fn worktrees_are_made_with_git_unless_worktrunk_is_chosen() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(worktree_manager(home.path()), WorktreeManager::Git);
        assert_eq!(
            manager_with(r#"{"worktreeManager": "git"}"#),
            WorktreeManager::Git
        );
        assert_eq!(
            manager_with(r#"{"worktreeManager": "worktrunk"}"#),
            WorktreeManager::Worktrunk(Worktrunk::default())
        );
        for unknown in [
            r#"{"worktreeManager": "jj"}"#,
            r#"{"worktreeManager": 1}"#,
            "nope",
        ] {
            assert_eq!(manager_with(unknown), WorktreeManager::Git, "{unknown}");
        }
    }

    #[test]
    fn an_unusable_prefix_falls_back() {
        for bad in ["", "/", "a/b", "-x", "x y", "a..b", "x.lock", "~x"] {
            let text = serde_json::json!({ "worktreeBranchPrefix": bad }).to_string();
            assert_eq!(with_settings(&text), "kiln", "{bad:?}");
        }
    }
}
