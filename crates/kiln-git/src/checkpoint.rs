//! Checkpoints: snapshots of a workspace stored as commits under hidden refs
//! (`apps/server/src/orchestration-v2/CheckpointService.ts`, `apps/server/src/vcs/GitVcsDriver.ts`).
//!
//! A capture builds the tree in a scratch index (`GIT_INDEX_FILE`), so the user's index, HEAD
//! and branch never change.

use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::error::{GitError, Result};
use crate::git::{Git, line};

pub const CHECKPOINT_REFS_PREFIX: &str = "refs/t3/orchestration-v2/checkpoints";

const AUTHOR_NAME: &str = "T3 Code";
const AUTHOR_EMAIL: &str = "t3code@users.noreply.github.com";

/// Config that keeps a scratch-index write from disturbing the real index.
const INDEX_CONFIG: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "sparse.expectFilesOutsideOfPatterns=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
    "-c",
    "core.ignorestat=false",
];

/// `refs/t3/orchestration-v2/checkpoints/<base64url(hex(sha256(scopeId))[0:32])>/ordinal/<n>`.
/// Ordinal `n-1` is the baseline taken before run `n`; ordinal `n` is captured after it.
pub fn checkpoint_ref(scope_id: &str, ordinal_within_scope: u32) -> String {
    let digest = hex::encode(Sha256::digest(scope_id.as_bytes()));
    let scope_key = URL_SAFE_NO_PAD.encode(&digest.as_bytes()[..32]);
    format!("{CHECKPOINT_REFS_PREFIX}/{scope_key}/ordinal/{ordinal_within_scope}")
}

/// Per-file line counts of a diff (`TurnDiffFileSummary`). Binary files count as 0/0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFileSummary {
    pub path: String,
    pub previous_path: Option<String>,
    pub additions: u64,
    pub deletions: u64,
}

/// A diff between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointDiff {
    /// Unified diff with `a/` and `b/` prefixes.
    pub patch: String,
    /// Sorted by path.
    pub files: Vec<DiffFileSummary>,
}

/// `parseTurnDiffFilesFromNumstat`: parse `git diff --numstat -z` output.
pub fn parse_numstat(numstat: &str) -> Vec<DiffFileSummary> {
    let records: Vec<&str> = numstat.split('\0').collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < records.len() {
        let record = records[i];
        i += 1;
        let mut parts = record.splitn(3, '\t');
        let (Some(add), Some(del), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let count = |s: &str| -> Option<u64> {
            if s == "-" {
                Some(0)
            } else if s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty() {
                s.parse().ok()
            } else {
                None
            }
        };
        let (Some(additions), Some(deletions)) = (count(add), count(del)) else {
            continue;
        };
        let (path, previous_path) = if rest.is_empty() {
            // A rename: the old and new paths follow as their own records.
            let previous = records.get(i).map(|s| s.to_string());
            let path = records.get(i + 1).copied().unwrap_or("").to_string();
            i += 2;
            (path, previous)
        } else {
            (rest.to_string(), None)
        };
        if path.is_empty() {
            continue;
        }
        files.push(DiffFileSummary {
            path,
            previous_path,
            additions,
            deletions,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

fn identity_env(git: Git) -> Git {
    git.env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
}

async fn head_commit(git: &Git) -> Result<Option<String>> {
    let out = git
        .output(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], None)
        .await?;
    Ok(out.success().then(|| out.stdout.trim().to_string()))
}

/// A scratch index file, removed on drop.
struct ScratchIndex(PathBuf);

impl ScratchIndex {
    async fn new(cwd: &Path) -> Result<Self> {
        let git_dir = Git::new(cwd)
            .run(["rev-parse", "--absolute-git-dir"])
            .await?;
        let name = format!("t3-checkpoint-{}.index", uuid::Uuid::new_v4());
        Ok(Self(Path::new(line(&git_dir)).join(name)))
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("index.lock"));
    }
}

fn args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    INDEX_CONFIG
        .iter()
        .copied()
        .chain(extra.iter().copied())
        .collect()
}

/// Write the tree of everything under `cwd` (tracked and untracked, not ignored) on top of HEAD.
async fn snapshot_tree(cwd: &Path) -> Result<(String, Option<String>)> {
    let head = head_commit(&Git::new(cwd)).await?;
    let scratch = ScratchIndex::new(cwd).await?;
    let git = Git::new(cwd).env("GIT_INDEX_FILE", scratch.0.to_string_lossy().into_owned());
    if head.is_some() {
        git.run(args(&["read-tree", "HEAD"])).await?;
    }
    git.run(args(&["-c", "core.safecrlf=false", "add", "-A", "--", "."]))
        .await?;
    let tree = git.run(args(&["write-tree"])).await?;
    let tree = tree.trim().to_string();
    if tree.is_empty() {
        return Err(GitError::Invalid(
            "git write-tree returned an empty tree oid".into(),
        ));
    }
    Ok((tree, head))
}

/// Snapshot the workspace at `cwd` into `checkpoint_ref` and return the commit oid. The commit's
/// parent is HEAD (when there is one).
///
/// Not yet ported: nested-scope exclusions, the clean-HEAD shortcut, sparse checkouts and the
/// `T3-Head-Moved-At` trailer.
pub async fn capture_checkpoint(cwd: &Path, checkpoint_ref: &str) -> Result<String> {
    let message = format!("t3 checkpoint ref={checkpoint_ref}");
    let commit = snapshot_checkpoint(cwd, &message).await?;
    point_checkpoint_at(cwd, checkpoint_ref, &commit).await?;
    Ok(commit)
}

/// Capture a checkpoint commit before its ref is known.
pub async fn snapshot_checkpoint(cwd: &Path, message: &str) -> Result<String> {
    let (tree, head) = snapshot_tree(cwd).await?;
    let mut commit_args = vec!["commit-tree", tree.as_str()];
    if let Some(head) = head.as_deref() {
        commit_args.extend(["-p", head]);
    }
    commit_args.extend(["-m", message]);
    let commit = identity_env(Git::new(cwd)).run(&commit_args).await?;
    let commit = commit.trim().to_string();
    if commit.is_empty() {
        return Err(GitError::Invalid(
            "git commit-tree returned an empty commit oid".into(),
        ));
    }
    Ok(commit)
}

/// Publish a checkpoint captured before its ref was known.
pub async fn point_checkpoint_at(cwd: &Path, checkpoint_ref: &str, commit: &str) -> Result<()> {
    Git::new(cwd)
        .run(["update-ref", checkpoint_ref, commit])
        .await?;
    Ok(())
}

/// Delete a checkpoint ref.
pub async fn delete_checkpoint(cwd: &Path, checkpoint_ref: &str) -> Result<()> {
    Git::new(cwd)
        .run(["update-ref", "-d", checkpoint_ref])
        .await?;
    Ok(())
}

async fn diff_revisions(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore_whitespace: bool,
) -> Result<CheckpointDiff> {
    let git = Git::new(cwd);
    let run = |format: &'static [&'static str]| {
        let git = git.clone();
        async move {
            let mut a: Vec<&str> = vec![
                "-c",
                "diff.relative=false",
                "-c",
                "diff.suppressBlankEmpty=false",
                "diff",
            ];
            a.extend_from_slice(format);
            if ignore_whitespace {
                a.push("--ignore-all-space");
            }
            a.extend([
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--submodule=short",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                from,
                to,
            ]);
            git.run(&a).await
        }
    };
    let patch = run(&["--patch"]).await?;
    let numstat = run(&["--numstat", "-z"]).await?;
    Ok(CheckpointDiff {
        patch,
        files: parse_numstat(&numstat),
    })
}

/// Diff two checkpoints (`from` → `to`).
pub async fn diff_checkpoints(cwd: &Path, from_ref: &str, to_ref: &str) -> Result<CheckpointDiff> {
    diff_checkpoints_with(cwd, from_ref, to_ref, false).await
}

/// [`diff_checkpoints`], optionally with `--ignore-all-space` (what the diff views ask for by
/// default).
pub async fn diff_checkpoints_with(
    cwd: &Path,
    from_ref: &str,
    to_ref: &str,
    ignore_whitespace: bool,
) -> Result<CheckpointDiff> {
    diff_revisions(
        cwd,
        &format!("{from_ref}^{{commit}}"),
        &format!("{to_ref}^{{commit}}"),
        ignore_whitespace,
    )
    .await
}

/// Diff a checkpoint against the live workspace, including untracked files, without writing
/// any ref.
pub async fn diff_checkpoint_to_worktree(cwd: &Path, from_ref: &str) -> Result<CheckpointDiff> {
    let (tree, _) = snapshot_tree(cwd).await?;
    diff_revisions(cwd, &format!("{from_ref}^{{commit}}"), &tree, false).await
}

/// Restore the files under `cwd` to `checkpoint_ref`: tracked files are reset, files the
/// checkpoint lacks are removed (ignored files are kept), and the index is reset to HEAD. HEAD
/// and the branch are unchanged. Returns `false` when the ref does not exist.
pub async fn restore_checkpoint(cwd: &Path, checkpoint_ref: &str) -> Result<bool> {
    let git = Git::new(cwd);
    let rev = format!("{checkpoint_ref}^{{commit}}");
    let resolved = git
        .output(["rev-parse", "--verify", "--quiet", &rev], None)
        .await?;
    if !resolved.success() {
        return Ok(false);
    }
    let commit = resolved.stdout.trim().to_string();
    let with_tree = format!("--with-tree={commit}");
    let tracked = git
        .run(["ls-files", "--cached", &with_tree, "-z", "--", "."])
        .await?;
    if !tracked.is_empty() {
        let sparse = git
            .output(["config", "--bool", "core.sparseCheckout"], None)
            .await?
            .stdout
            .trim()
            == "true";
        let mut restore = vec!["restore", "--source", &commit, "--worktree", "--staged"];
        // Outside a sparse checkout every skip-worktree bit was set by hand, so override them.
        // (Sparse checkouts keep their exclusions; manual bits inside the patterns are not yet
        // handled.)
        if !sparse {
            restore.push("--ignore-skip-worktree-bits");
        }
        restore.extend(["--", "."]);
        git.run(&restore).await?;
    }
    let cleaned = clean_workspace(&git).await;
    // The index goes back to HEAD whether or not the clean succeeded.
    let reset = git.run(["reset", "--quiet", "--", "."]).await;
    cleaned?;
    reset?;
    Ok(true)
}

/// `git clean -fd` until nothing more is removed (deleting a new `.gitignore` exposes the files
/// it hid), failing if untracked files still remain after a few passes.
async fn clean_workspace(git: &Git) -> Result<()> {
    for _ in 0..4 {
        let out = git.run(["clean", "-fd", "--", "."]).await?;
        if !out.lines().any(|l| l.starts_with("Removing ")) {
            return Ok(());
        }
    }
    let remaining = git.run(["clean", "-dn", "--", "."]).await?;
    if remaining.lines().any(|l| l.starts_with("Would remove ")) {
        return Err(GitError::Invalid(
            "could not clean the checkpoint workspace: untracked files remain".into(),
        ));
    }
    Ok(())
}
