#![allow(dead_code)]
use std::path::{Path, PathBuf};
use std::process::Command;

/// Run git synchronously in a test repo, panicking on failure.
pub fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A fresh repo with one commit on `main`. Returned path is *not* canonicalized, so on macOS it
/// goes through the `/var` → `/private/var` symlink like real temp dirs do.
pub fn init_repo(dir: &Path) -> PathBuf {
    let repo = dir.join("myrepo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    repo
}

pub fn realpath(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap()
}
