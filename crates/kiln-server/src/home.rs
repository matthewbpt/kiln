//! Where Kiln keeps its state, and the `KILN_*` environment variables, with the names from before
//! the rename (`~/.t3r`, `T3R_*`) still honoured.
//!
//! Never `~/.t3`: that is real T3 Code's home.

use std::path::{Path, PathBuf};

/// Environment variable naming the Kiln home directory.
pub const HOME_ENV: &str = "KILN_HOME";
/// The data folder's name under the user's home directory.
pub const HOME_DIR: &str = ".kiln";
/// The data folder's name before the rename, moved to [`HOME_DIR`] on first start.
pub const LEGACY_HOME_DIR: &str = ".t3r";

/// `$KILN_HOME` (or the deprecated `$T3R_HOME`), or `~/.kiln`, moved there from `~/.t3r` the
/// first time (see [`migrate_legacy_home`]).
pub fn default_home() -> PathBuf {
    if let Some(home) = env_var(HOME_ENV).filter(|h| !h.is_empty()) {
        return PathBuf::from(home);
    }
    migrate_legacy_home(&std::env::home_dir().unwrap_or_else(|| PathBuf::from(".")))
}

/// A `KILN_*` variable, or its deprecated `T3R_*` name (logged) when only that is set.
pub fn env_var(name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name) {
        return Some(value);
    }
    let legacy = legacy_env_name(name)?;
    let value = std::env::var(&legacy).ok()?;
    tracing::warn!("{legacy} is deprecated; set {name} instead");
    Some(value)
}

fn legacy_env_name(name: &str) -> Option<String> {
    name.strip_prefix("KILN_").map(|rest| format!("T3R_{rest}"))
}

/// `<user_home>/.kiln`. When it does not exist but `<user_home>/.t3r` (a real folder) does, that
/// one is renamed to `.kiln` (one atomic rename) and a `.t3r` → `.kiln` symlink is left behind,
/// so absolute paths recorded under the old folder (worktrees, scratch projects) keep resolving.
/// If the rename fails the old folder is used as it is.
pub fn migrate_legacy_home(user_home: &Path) -> PathBuf {
    let home = user_home.join(HOME_DIR);
    let legacy = user_home.join(LEGACY_HOME_DIR);
    let legacy_is_dir = std::fs::symlink_metadata(&legacy).is_ok_and(|meta| meta.is_dir());
    if home.exists() || !legacy_is_dir {
        return home;
    }
    if let Err(error) = std::fs::rename(&legacy, &home) {
        tracing::warn!(
            "could not move {} to {}: {error}; using the old folder",
            legacy.display(),
            home.display()
        );
        return legacy;
    }
    tracing::warn!(
        "moved the data folder {} to {} (Kiln was called t3r before)",
        legacy.display(),
        home.display()
    );
    #[cfg(unix)]
    if let Err(error) = std::os::unix::fs::symlink(HOME_DIR, &legacy) {
        tracing::warn!(
            "could not link {} to the new folder: {error}",
            legacy.display()
        );
    }
    home
}

/// Real T3 Code's home under the user's home directory. Kiln reads it (import) and never serves
/// from it: `~/.t3/userdata` is the user's live T3 install.
pub const T3_HOME_DIR: &str = ".t3";

/// Fails when `home` is real T3 Code's home (`<user_home>/.t3`) or inside it, symlinks followed.
pub fn refuse_t3_home(home: &Path, user_home: &Path) -> Result<(), String> {
    let t3 = resolve(&user_home.join(T3_HOME_DIR));
    if resolve(home).starts_with(&t3) {
        return Err(format!(
            "refusing to use {} as Kiln's home: it is inside {}, real T3 Code's data. \
             Set KILN_HOME to another folder (a temporary one for development).",
            home.display(),
            t3.display()
        ));
    }
    Ok(())
}

/// `path` made absolute with every existing prefix canonicalised as it is reached, so neither a
/// symlink nor `..` can hide where a folder that does not exist yet would be made.
fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut resolved = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => {
                resolved.push(other);
                if let Ok(real) = resolved.canonicalize() {
                    resolved = real;
                }
            }
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_machine_gets_dot_kiln_and_no_folder_is_made() {
        let user = tempfile::tempdir().unwrap();
        assert_eq!(migrate_legacy_home(user.path()), user.path().join(".kiln"));
        assert!(!user.path().join(".kiln").exists());
        assert!(!user.path().join(".t3r").exists());
    }

    #[test]
    fn an_old_t3r_folder_is_moved_and_linked() {
        let user = tempfile::tempdir().unwrap();
        let old = user.path().join(".t3r");
        std::fs::create_dir_all(old.join("worktrees/repo")).unwrap();
        std::fs::write(old.join("environment-id"), "env-1").unwrap();

        let home = migrate_legacy_home(user.path());

        assert_eq!(home, user.path().join(".kiln"));
        assert_eq!(
            std::fs::read_to_string(home.join("environment-id")).unwrap(),
            "env-1"
        );
        assert!(home.join("worktrees/repo").is_dir());
        // Paths recorded under the old folder still resolve, through the link.
        assert!(std::fs::symlink_metadata(&old).unwrap().is_symlink());
        assert_eq!(
            std::fs::read_to_string(old.join("environment-id")).unwrap(),
            "env-1"
        );
    }

    #[test]
    fn an_existing_kiln_folder_wins_and_the_old_one_is_left_alone() {
        let user = tempfile::tempdir().unwrap();
        std::fs::create_dir(user.path().join(".kiln")).unwrap();
        std::fs::create_dir(user.path().join(".t3r")).unwrap();
        std::fs::write(user.path().join(".t3r/environment-id"), "old").unwrap();

        assert_eq!(migrate_legacy_home(user.path()), user.path().join(".kiln"));
        assert!(user.path().join(".t3r/environment-id").is_file());
        assert!(!user.path().join(".kiln/environment-id").exists());
    }

    #[test]
    fn the_second_start_after_a_move_changes_nothing() {
        let user = tempfile::tempdir().unwrap();
        std::fs::create_dir(user.path().join(".t3r")).unwrap();
        migrate_legacy_home(user.path());
        assert_eq!(migrate_legacy_home(user.path()), user.path().join(".kiln"));
        assert!(user.path().join(".kiln").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_kiln_home_inside_real_t3s_is_refused() {
        let user = tempfile::tempdir().unwrap();
        let t3 = user.path().join(".t3");
        std::fs::create_dir_all(t3.join("userdata")).unwrap();
        std::os::unix::fs::symlink(&t3, user.path().join("alias")).unwrap();
        for home in [
            t3.clone(),
            t3.join("userdata"),
            t3.join("not-yet/made"),
            user.path().join("alias/kiln"),
            user.path().join(".kiln/../.t3/x"),
        ] {
            let refused = refuse_t3_home(&home, user.path());
            assert!(refused.is_err(), "{} was allowed", home.display());
        }
        for home in [
            user.path().join(".kiln"),
            user.path().join(".t3r"),
            user.path().join(".t3x"),
        ] {
            assert_eq!(
                refuse_t3_home(&home, user.path()),
                Ok(()),
                "{}",
                home.display()
            );
        }
    }

    #[test]
    fn real_t3s_home_is_never_touched() {
        let user = tempfile::tempdir().unwrap();
        std::fs::create_dir(user.path().join(".t3")).unwrap();
        assert_eq!(migrate_legacy_home(user.path()), user.path().join(".kiln"));
        assert!(user.path().join(".t3").is_dir());
        assert!(!user.path().join(".kiln").exists());
    }

    #[test]
    fn legacy_names_are_t3r() {
        assert_eq!(legacy_env_name("KILN_HOME").as_deref(), Some("T3R_HOME"));
        assert_eq!(
            legacy_env_name("KILN_WINDOW_DECORATIONS").as_deref(),
            Some("T3R_WINDOW_DECORATIONS")
        );
        assert_eq!(legacy_env_name("HOME"), None);
    }
}
