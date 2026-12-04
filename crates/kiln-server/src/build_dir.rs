//! The shared build folder: every git worktree of one repository builds Rust into one
//! `CARGO_TARGET_DIR`, `<home>/build/<repo>-<hash>`, instead of a `target/` of its own (several GB
//! each). Kiln sets it on what it starts in a linked worktree (agents, terminals, setup scripts)
//! unless the user's environment or a cargo config already picks a target dir, or the
//! `sharedBuildFolderEnabled` setting is off. A main checkout keeps its own `target/`, so the
//! user's builds there never wait on an agent's.
//!
//! Worktree removal never touches this folder; [`clear`] deletes it.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// `settings.json` key (Kiln only): whether worktrees share a build folder. On by default.
pub const ENABLED_KEY: &str = "sharedBuildFolderEnabled";

const TARGET_ENV: &str = "CARGO_TARGET_DIR";

/// Where the shared build folders live: `<home>/build`.
pub fn root(home: &Path) -> PathBuf {
    home.join("build")
}

/// The variables Kiln adds to a process it starts in `cwd`: `CARGO_TARGET_DIR` when the decision
/// below says so, reading the setting from `<home>/settings.json` and the server's environment.
pub fn spawn_env(home: &Path, cwd: &Path) -> Vec<(String, String)> {
    let enabled = crate::server_settings::shared_build_folder_enabled(home);
    let env = |name: &str| std::env::var(name).ok();
    cargo_target_dir(home, cwd, enabled, &env)
        .map(|dir| vec![(TARGET_ENV.to_owned(), dir.display().to_string())])
        .unwrap_or_default()
}

/// The shared target dir for a process started in `cwd`, or `None` to leave cargo alone: the
/// setting is off, `cwd` is not inside a linked worktree, or the target dir is already chosen
/// (`CARGO_TARGET_DIR` / `CARGO_BUILD_TARGET_DIR` in `env`, or `build.target-dir` in a
/// `.cargo/config[.toml]` cargo would read from `cwd`, including `$CARGO_HOME`'s).
pub fn cargo_target_dir(
    home: &Path,
    cwd: &Path,
    enabled: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    if !enabled {
        return None;
    }
    if ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
        .iter()
        .any(|name| env(name).is_some_and(|v| !v.is_empty()))
    {
        return None;
    }
    let common_dir = linked_worktree_common_dir(cwd)?;
    let cargo_home = env("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|home| Path::new(&home).join(".cargo")));
    let configs = cwd
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(cargo_home);
    for dir in configs {
        if ["config.toml", "config"]
            .iter()
            .any(|name| sets_target_dir(&dir.join(name)))
        {
            return None;
        }
    }
    Some(root(home).join(folder_name(&common_dir)))
}

/// The git common dir of the linked worktree `cwd` is in. A linked worktree's `.git` is a file
/// naming an admin dir that holds a `commondir` file; a main checkout (`.git` folder) or a
/// submodule (no `commondir`) is not one.
fn linked_worktree_common_dir(cwd: &Path) -> Option<PathBuf> {
    let top = cwd.ancestors().find(|dir| dir.join(".git").exists())?;
    let text = std::fs::read_to_string(top.join(".git")).ok()?;
    let admin = top.join(text.trim().strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(admin.join("commondir")).ok()?;
    let common = admin.join(common.trim());
    Some(std::fs::canonicalize(&common).unwrap_or(common))
}

/// `<repo name>-<16 hex of sha256(common dir)>`: readable, and distinct per repository.
fn folder_name(common_dir: &Path) -> String {
    let repo = if common_dir.file_name().is_some_and(|n| n == ".git") {
        common_dir.parent().unwrap_or(common_dir)
    } else {
        common_dir
    };
    let name: String = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .trim_end_matches(".git")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let hash = hex::encode(Sha256::digest(common_dir.as_os_str().as_encoded_bytes()));
    format!(
        "{}-{}",
        if name.is_empty() { "repo" } else { &name },
        &hash[..16]
    )
}

fn sets_target_dir(config: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(config) else {
        return false;
    };
    match text.parse::<toml::Table>() {
        Ok(table) => table
            .get("build")
            .and_then(|build| build.get("target-dir"))
            .is_some(),
        Err(error) => {
            tracing::warn!(config = %config.display(), %error, "unreadable cargo config");
            false
        }
    }
}

/// The bytes the shared build folders take up (0 when there are none).
pub fn size(home: &Path) -> u64 {
    fn walk(path: &Path) -> u64 {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return 0;
        };
        if !meta.is_dir() {
            return meta.len();
        }
        std::fs::read_dir(path)
            .map(|entries| entries.flatten().map(|e| walk(&e.path())).sum())
            .unwrap_or(0)
    }
    walk(&root(home))
}

/// Deletes every shared build folder (`<home>/build`) and nothing else. The next build starts
/// from scratch; a build running meanwhile fails.
pub fn clear(home: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(root(home)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A repository `demo` with one commit and a linked worktree `wt` beside it.
    struct Repo {
        _dir: tempfile::TempDir,
        main: PathBuf,
        worktree: PathBuf,
    }

    fn repo() -> Repo {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("demo");
        std::fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("README.md"), "hi\n").unwrap();
        git(&main, &["add", "."]);
        git(
            &main,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "commit",
                "-qm",
                "init",
            ],
        );
        let worktree = dir.path().join("wt");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "work",
                worktree.to_str().unwrap(),
            ],
        );
        Repo {
            _dir: dir,
            main,
            worktree,
        }
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    /// No variables, and a `$HOME` with no cargo config.
    fn clean_env(home: &Path) -> impl Fn(&str) -> Option<String> + use<> {
        let home = home.display().to_string();
        env_of(&[("HOME", home.as_str())])
    }

    #[test]
    fn a_worktree_builds_in_the_repositorys_shared_folder() {
        let repo = repo();
        let home = tempfile::tempdir().unwrap();
        let env = clean_env(home.path());
        let dir = cargo_target_dir(home.path(), &repo.worktree, true, &env).unwrap();
        assert_eq!(dir.parent().unwrap(), home.path().join("build"));
        let name = dir.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("demo-") && name.len() == "demo-".len() + 16,
            "{name}"
        );
        // A folder inside the worktree, and a second worktree, get the same one.
        let nested = repo.worktree.join("crates");
        std::fs::create_dir(&nested).unwrap();
        assert_eq!(
            cargo_target_dir(home.path(), &nested, true, &env),
            Some(dir.clone())
        );
        let second = repo.main.parent().unwrap().join("wt2");
        git(
            &repo.main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "two",
                second.to_str().unwrap(),
            ],
        );
        assert_eq!(
            cargo_target_dir(home.path(), &second, true, &env),
            Some(dir)
        );
    }

    #[test]
    fn another_repository_gets_another_folder() {
        let (a, b) = (repo(), repo());
        let home = tempfile::tempdir().unwrap();
        let env = clean_env(home.path());
        assert_ne!(
            cargo_target_dir(home.path(), &a.worktree, true, &env),
            cargo_target_dir(home.path(), &b.worktree, true, &env)
        );
    }

    #[test]
    fn the_main_checkout_and_plain_folders_keep_their_own_target() {
        let repo = repo();
        let home = tempfile::tempdir().unwrap();
        let env = clean_env(home.path());
        assert_eq!(cargo_target_dir(home.path(), &repo.main, true, &env), None);
        assert_eq!(cargo_target_dir(home.path(), home.path(), true, &env), None);
    }

    #[test]
    fn the_setting_off_leaves_cargo_alone() {
        let repo = repo();
        let home = tempfile::tempdir().unwrap();
        let env = clean_env(home.path());
        assert_eq!(
            cargo_target_dir(home.path(), &repo.worktree, false, &env),
            None
        );
    }

    #[test]
    fn a_target_dir_already_in_the_environment_wins() {
        let repo = repo();
        let home = tempfile::tempdir().unwrap();
        for name in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
            let env = env_of(&[(name, "/elsewhere")]);
            assert_eq!(
                cargo_target_dir(home.path(), &repo.worktree, true, &env),
                None,
                "{name}"
            );
        }
        // An empty value is no choice.
        let env = env_of(&[("CARGO_TARGET_DIR", "")]);
        assert!(cargo_target_dir(home.path(), &repo.worktree, true, &env).is_some());
    }

    #[test]
    fn a_cargo_config_that_sets_build_target_dir_wins() {
        let repo = repo();
        let home = tempfile::tempdir().unwrap();
        let env = clean_env(home.path());
        let cargo = repo.worktree.join(".cargo");
        std::fs::create_dir(&cargo).unwrap();
        // A config about something else changes nothing.
        std::fs::write(cargo.join("config.toml"), "[alias]\nb = \"build\"\n").unwrap();
        assert!(cargo_target_dir(home.path(), &repo.worktree, true, &env).is_some());
        std::fs::write(cargo.join("config.toml"), "[build]\ntarget-dir = \"out\"\n").unwrap();
        assert_eq!(
            cargo_target_dir(home.path(), &repo.worktree, true, &env),
            None
        );
        // The dotted form, in the legacy file name.
        std::fs::remove_file(cargo.join("config.toml")).unwrap();
        std::fs::write(cargo.join("config"), "build.target-dir = \"out\"\n").unwrap();
        assert_eq!(
            cargo_target_dir(home.path(), &repo.worktree, true, &env),
            None
        );
    }

    #[test]
    fn the_users_cargo_home_config_wins() {
        let repo = repo();
        let home = tempfile::tempdir().unwrap();
        let cargo_home = tempfile::tempdir().unwrap();
        std::fs::write(
            cargo_home.path().join("config.toml"),
            "[build]\ntarget-dir = \"/shared\"\n",
        )
        .unwrap();
        let cargo_home = cargo_home.path().display().to_string();
        let env = env_of(&[("CARGO_HOME", cargo_home.as_str())]);
        assert_eq!(
            cargo_target_dir(home.path(), &repo.worktree, true, &env),
            None
        );
        // `$HOME/.cargo` when CARGO_HOME is unset.
        let user = tempfile::tempdir().unwrap();
        std::fs::create_dir(user.path().join(".cargo")).unwrap();
        std::fs::write(
            user.path().join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"/shared\"\n",
        )
        .unwrap();
        let env = clean_env(user.path());
        assert_eq!(
            cargo_target_dir(home.path(), &repo.worktree, true, &env),
            None
        );
    }

    #[test]
    fn clearing_deletes_the_shared_folders_and_nothing_else() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(size(home.path()), 0);
        clear(home.path()).unwrap(); // nothing to clear is fine
        let folder = root(home.path()).join("demo-0123456789abcdef/debug");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.rlib"), vec![0u8; 1000]).unwrap();
        std::fs::write(folder.join("b.rlib"), vec![0u8; 24]).unwrap();
        std::fs::create_dir_all(home.path().join("worktrees/demo")).unwrap();
        std::fs::write(home.path().join("settings.json"), "{}").unwrap();
        assert_eq!(size(home.path()), 1024);
        clear(home.path()).unwrap();
        assert!(!root(home.path()).exists());
        assert_eq!(size(home.path()), 0);
        assert!(home.path().join("worktrees/demo").is_dir());
        assert!(home.path().join("settings.json").is_file());
    }
}
