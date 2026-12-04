//! Kiln's own server settings, kept in `<home>/settings.json` next to the ones T3 defines. They
//! are read where they are used. `worktreeBranchPrefix` is never sent to clients;
//! `sharedBuildFolderEnabled` is (see [`crate::settings_store`]), so Settings can switch it.

use std::path::Path;

use kiln_git::worktree::DEFAULT_WORKTREE_BRANCH_PREFIX;
use serde_json::Value;

/// `settings.json` key: the prefix of generated worktree branches (`kiln` makes `kiln/<hex>`).
pub const WORKTREE_BRANCH_PREFIX_KEY: &str = "worktreeBranchPrefix";

/// The prefix generated worktree branches get: `worktreeBranchPrefix` from `settings.json`
/// (a trailing `/` is dropped), or `kiln` when it is missing or not a plain branch-name part.
pub fn worktree_branch_prefix(home: &Path) -> String {
    let configured = std::fs::read_to_string(home.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|file| {
            file.get(WORKTREE_BRANCH_PREFIX_KEY)?
                .as_str()
                .map(str::to_owned)
        });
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

/// `sharedBuildFolderEnabled` from `settings.json`: whether worktrees share a build folder
/// ([`crate::build_dir`]). On unless the file says `false`.
pub fn shared_build_folder_enabled(home: &Path) -> bool {
    std::fs::read_to_string(home.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|file| file.get(crate::build_dir::ENABLED_KEY)?.as_bool())
        .unwrap_or(true)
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

    #[test]
    fn an_unusable_prefix_falls_back() {
        for bad in ["", "/", "a/b", "-x", "x y", "a..b", "x.lock", "~x"] {
            let text = serde_json::json!({ "worktreeBranchPrefix": bad }).to_string();
            assert_eq!(with_settings(&text), "kiln", "{bad:?}");
        }
    }
}
