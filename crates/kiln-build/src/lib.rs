//! Which build of Kiln this is. Every build has the same version, so the app and the server that
//! it finds running are told apart by git commit and build time.
//!
//! The build script runs again when the checked-out commit changes, and with `KILN_BUILD_TIME`
//! (seconds since 1970), which the packaging scripts set. So builds of uncommitted changes, made
//! without it, count as the same one. The app and the server built together share this crate, and
//! with it the build.

#[cfg(test)]
mod checkout;

use std::cmp::Ordering;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Build {
    pub version: String,
    /// `None`: not built from a git checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub built_at: DateTime<Utc>,
}

impl Build {
    /// The build this program is from.
    pub fn this() -> &'static Build {
        static THIS: LazyLock<Build> = LazyLock::new(|| Build {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            commit: option_env!("KILN_COMMIT").map(str::to_owned),
            built_at: env!("KILN_BUILT_AT")
                .parse()
                .ok()
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                .expect("the build script writes seconds"),
        });
        &THIS
    }

    /// [`Self::this`] as `--version` prints it.
    pub fn version_line() -> &'static str {
        static LINE: LazyLock<String> = LazyLock::new(|| Build::this().to_string());
        &LINE
    }

    /// By version, then by build time. Of two builds at most one is newer than the other.
    pub fn is_newer_than(&self, other: &Build) -> bool {
        let version = |build: &Build| semver::Version::parse(&build.version).ok();
        let versions = match (version(self), version(other)) {
            (Some(this), Some(other)) => this.cmp(&other),
            _ => Ordering::Equal,
        };
        versions.then(self.built_at.cmp(&other.built_at)) == Ordering::Greater
    }

    /// The build without its version: `66374e2c0, built 2026-12-28 22:10 UTC`.
    pub fn identity(&self) -> String {
        let built = self.built_at.format("built %Y-%m-%d %H:%M UTC");
        match &self.commit {
            Some(commit) => {
                let short = commit.get(..9).unwrap_or(commit);
                format!("{short}, {built}")
            }
            None => built.to_string(),
        }
    }
}

impl std::fmt::Display for Build {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.version, self.identity())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn build(version: &str, commit: &str, built_at: &str) -> Build {
        Build {
            version: version.into(),
            commit: Some(commit.into()),
            built_at: built_at.parse().unwrap(),
        }
    }

    #[test]
    fn the_later_build_is_newer_unless_its_version_is_lower() {
        let old = build("0.1.0", "aaaa", "2026-12-01T10:00:00Z");
        let new = build("0.1.0", "bbbb", "2026-12-02T10:00:00Z");
        assert!(new.is_newer_than(&old));
        assert!(!old.is_newer_than(&new));

        let patched = build("0.9.1", "cccc", "2026-12-03T10:00:00Z");
        let next = build("0.10.0", "dddd", "2026-12-02T10:00:00Z");
        assert!(next.is_newer_than(&patched));
        assert!(!patched.is_newer_than(&next));
    }

    /// So that of two builds, at most one takes the other for older.
    #[test]
    fn neither_of_two_builds_of_the_same_moment_is_newer() {
        let one = build("0.1.0", "aaaa", "2026-12-01T10:00:00Z");
        let other = build("0.1.0", "bbbb", "2026-12-01T10:00:00Z");
        assert!(!one.is_newer_than(&other) && !other.is_newer_than(&one));
    }

    #[test]
    fn a_build_reads_as_version_commit_and_time() {
        let mut build = build(
            "0.1.0",
            "66374e2c08a1f0de57bb1b2f6d6f1b1f5a3c9e10",
            "2026-12-28T22:10:31Z",
        );
        assert_eq!(
            build.to_string(),
            "0.1.0 (66374e2c0, built 2026-12-28 22:10 UTC)"
        );
        build.commit = None;
        assert_eq!(build.to_string(), "0.1.0 (built 2026-12-28 22:10 UTC)");
    }

    #[test]
    fn a_build_without_a_commit_is_written_and_read() {
        let text = r#"{"version":"0.1.0","builtAt":"2026-12-28T22:10:31Z"}"#;
        let build: Build = serde_json::from_str(text).unwrap();
        assert_eq!(build.commit, None);
        assert_eq!(serde_json::to_string(&build).unwrap(), text);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(dir: &Path) -> String {
        git(dir, &["commit", "-q", "--allow-empty", "-m", "c"]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn sources(root: &Path) -> std::path::PathBuf {
        let krate = root.join("crates/kiln-build");
        std::fs::create_dir_all(&krate).unwrap();
        krate
    }

    #[test]
    fn a_checkout_has_its_commit_and_notices_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        let krate = sources(dir.path());
        let first = commit(dir.path());
        let found = checkout::find(&krate).unwrap();
        assert_eq!(found.commit, first);

        let read = |files: &[std::path::PathBuf]| -> Vec<Vec<u8>> {
            files.iter().map(|f| std::fs::read(f).unwrap()).collect()
        };
        let before = read(&found.changes_with);
        let second = commit(dir.path());
        assert_ne!(read(&found.changes_with), before);
        assert_eq!(checkout::find(&krate).unwrap().commit, second);
    }

    #[test]
    fn sources_outside_a_checkout_have_no_commit() {
        let dir = tempfile::tempdir().unwrap();
        assert!(checkout::find(&sources(dir.path())).is_none());

        // Unpacked in another project's checkout: that commit says nothing about Kiln.
        git(dir.path(), &["init", "-q"]);
        commit(dir.path());
        let unpacked = dir.path().join("vendor/kiln");
        assert!(checkout::find(&sources(&unpacked)).is_none());
    }
}
