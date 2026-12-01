//! What T3's stacked git action (`git.runStackedAction`) does to a repository: the commit
//! context a message is written from, staging and committing, pushing the current branch, naming
//! a feature branch, and the base branch a pull request targets. Ported from `GitManager.ts` and
//! `GitVcsDriverCore.ts`, simplified where noted (no private-remote publishing, no push-hook
//! approvals, no fork push remotes).

use std::path::Path;

use crate::error::{GitError, Result};
use crate::git::{Git, line};
use crate::repo;

/// `git config` key recording the branch a branch was cut from (and so what its pull request
/// targets). T3's own key; `gh` kept it under `gh-merge-base` before that.
fn base_key(branch: &str) -> String {
    format!("branch.{branch}.t3-merge-base")
}

fn legacy_base_key(branch: &str) -> String {
    format!("branch.{branch}.gh-merge-base")
}

/// The first line of a `git config --get`, `None` when unset.
async fn config_value(git: &Git, key: &str) -> Result<Option<String>> {
    let out = git.output(["config", "--get", key], None).await?;
    Ok(out
        .success()
        .then(|| line(&out.stdout).trim().to_owned())
        .filter(|v| !v.is_empty()))
}

/// The branch `branch` was cut from, as recorded when its worktree was made or it was published.
pub async fn branch_base(cwd: &Path, branch: &str) -> Result<Option<String>> {
    let git = Git::new(cwd);
    if let Some(base) = config_value(&git, &base_key(branch)).await? {
        return Ok(Some(base));
    }
    config_value(&git, &legacy_base_key(branch)).await
}

/// Records that `branch` was cut from `base` (a branch name on the host), and, when it came from
/// a remote-tracking ref, which one.
pub async fn set_branch_base(
    cwd: &Path,
    branch: &str,
    base: &str,
    base_ref: Option<&str>,
) -> Result<()> {
    let git = Git::new(cwd);
    git.run(["config", &base_key(branch), base]).await?;
    if let Some(base_ref) = base_ref.filter(|r| r.starts_with("refs/remotes/")) {
        git.run([
            "config",
            &format!("branch.{branch}.t3-merge-base-ref"),
            base_ref,
        ])
        .await?;
    }
    Ok(())
}

/// What a base ref given by name resolves to: the branch name on the host and the full ref.
pub async fn resolve_base(cwd: &Path, name: &str) -> Result<Option<(String, String)>> {
    if name.starts_with('-') || name.trim().is_empty() {
        return Ok(None);
    }
    let git = Git::new(cwd);
    let local = format!("refs/heads/{name}");
    if git
        .output(["show-ref", "--verify", "--quiet", &local], None)
        .await?
        .success()
    {
        return Ok(Some((name.to_owned(), local)));
    }
    let remote = format!("refs/remotes/{name}");
    if git
        .output(["show-ref", "--verify", "--quiet", &remote], None)
        .await?
        .success()
    {
        // `origin/main` names the branch `main` on the remote `origin`.
        let remotes = remote_names(&git).await?;
        let branch = remotes
            .iter()
            .filter_map(|r| name.strip_prefix(&format!("{r}/")))
            .next()
            .unwrap_or(name);
        return Ok(Some((branch.to_owned(), remote)));
    }
    Ok(None)
}

async fn remote_names(git: &Git) -> Result<Vec<String>> {
    Ok(git
        .run(["remote"])
        .await?
        .lines()
        .map(str::to_owned)
        .filter(|r| !r.is_empty())
        .collect())
}

/// `origin` when there is one, else the first remote.
pub async fn primary_remote(cwd: &Path) -> Result<Option<String>> {
    let remotes = remote_names(&Git::new(cwd)).await?;
    Ok(if remotes.iter().any(|r| r == "origin") {
        Some("origin".to_owned())
    } else {
        remotes.into_iter().next()
    })
}

/// The branch a remote treats as its default: its `HEAD`, else `main` / `master` when it has one.
pub async fn default_branch_name(cwd: &Path, remote: &str) -> Result<Option<String>> {
    let git = Git::new(cwd);
    let head = git
        .output(
            [
                "symbolic-ref",
                "--quiet",
                &format!("refs/remotes/{remote}/HEAD"),
            ],
            None,
        )
        .await?;
    if head.success()
        && let Some(name) = line(&head.stdout)
            .trim()
            .strip_prefix(&format!("refs/remotes/{remote}/"))
    {
        return Ok(Some(name.to_owned()));
    }
    for name in ["main", "master"] {
        let found = git
            .output(
                [
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/remotes/{remote}/{name}"),
                ],
                None,
            )
            .await?;
        if found.success() {
            return Ok(Some(name.to_owned()));
        }
    }
    Ok(None)
}

/// Where a branch's upstream points.
#[derive(Debug, Clone, PartialEq)]
pub struct Upstream {
    /// `origin/feature`.
    pub upstream_ref: String,
    pub remote: String,
    /// `feature`: the branch on the remote.
    pub branch: String,
}

pub async fn upstream_of(cwd: &Path, branch: &str) -> Result<Option<Upstream>> {
    let git = Git::new(cwd);
    let out = git
        .output(
            [
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                &format!("{branch}@{{upstream}}"),
            ],
            None,
        )
        .await?;
    if !out.success() {
        return Ok(None);
    }
    let upstream_ref = line(&out.stdout).trim().to_owned();
    let remote = config_value(&git, &format!("branch.{branch}.remote"))
        .await?
        .unwrap_or_default();
    let merge = config_value(&git, &format!("branch.{branch}.merge"))
        .await?
        .unwrap_or_default();
    let branch_name = merge
        .strip_prefix("refs/heads/")
        .map(str::to_owned)
        .unwrap_or_else(|| {
            upstream_ref
                .strip_prefix(&format!("{remote}/"))
                .unwrap_or(&upstream_ref)
                .to_owned()
        });
    Ok(Some(Upstream {
        upstream_ref,
        remote,
        branch: branch_name,
    }))
}

/// The remote's default branch as a ref a comparison can use: `origin/main`.
pub async fn default_ref(cwd: &Path) -> Result<Option<String>> {
    let Some(remote) = primary_remote(cwd).await? else {
        return Ok(None);
    };
    let Some(name) = default_branch_name(cwd, &remote).await? else {
        return Ok(None);
    };
    Ok(Some(format!("{remote}/{name}")))
}

/// What `branch` is compared with for its changes and pull request: the base it was cut from
/// when one was recorded, else the remote's default branch. A short ref (`origin/main`, `dev`).
pub async fn comparison_base(cwd: &Path, branch: &str) -> Result<Option<String>> {
    let git = Git::new(cwd);
    let exists = |full: String| {
        let git = git.clone();
        async move {
            Ok::<_, GitError>(
                git.output(["show-ref", "--verify", "--quiet", &full], None)
                    .await?
                    .success(),
            )
        }
    };
    if let Some(configured) =
        config_value(&git, &format!("branch.{branch}.t3-merge-base-ref")).await?
        && exists(configured.clone()).await?
    {
        let short = configured
            .strip_prefix("refs/remotes/")
            .or_else(|| configured.strip_prefix("refs/heads/"))
            .unwrap_or(&configured);
        return Ok(Some(short.to_owned()));
    }
    if let Some(base) = branch_base(cwd, branch).await?
        && let Some((name, full)) = resolve_base(cwd, &base).await?
    {
        let short = full
            .strip_prefix("refs/remotes/")
            .unwrap_or(name.as_str())
            .to_owned();
        return Ok(Some(short));
    }
    default_ref(cwd).await
}

/// The lines the work tree changes against where it left `base`, committed or not, untracked
/// files counted by their lines (`branchChanges`).
pub async fn changes_against(cwd: &Path, base: &str) -> Result<repo::BranchChanges> {
    let git = Git::new(cwd);
    let mut changes = repo::BranchChanges {
        base_ref: Some(base.to_owned()),
        insertions: 0,
        deletions: 0,
    };
    let merge_base = git.output(["merge-base", base, "HEAD"], None).await?;
    if !merge_base.success() {
        return Ok(changes);
    }
    let mb = line(&merge_base.stdout).trim().to_owned();
    let numstat = git
        .output(["diff", "--numstat", "-z", "--no-renames", &mb, "--"], None)
        .await?;
    for entry in numstat.stdout.split('\0').filter(|e| !e.is_empty()) {
        let mut parts = entry.splitn(3, '\t');
        changes.insertions += parts
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        changes.deletions += parts
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
    }
    let untracked = git
        .output(["ls-files", "--others", "--exclude-standard", "-z"], None)
        .await?;
    for path in untracked.stdout.split('\0').filter(|p| !p.is_empty()) {
        let full = cwd.join(path);
        let Ok(meta) = tokio::fs::metadata(&full).await else {
            continue;
        };
        if !meta.is_file() || meta.len() > 1_000_000 {
            continue;
        }
        if let Ok(text) = tokio::fs::read_to_string(&full).await {
            changes.insertions += text.lines().count() as u64;
        }
    }
    Ok(changes)
}

// -- feature branch names ---------------------------------------------------------------------

/// `sanitizeBranchFragment`: lower-case, dashes for anything else, at most 64 characters.
pub fn sanitize_branch_fragment(raw: &str) -> String {
    let lowered: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '`'))
        .collect();
    let trimmed =
        lowered.trim_matches(|c: char| matches!(c, '.' | '/' | '_' | '-') || c.is_whitespace());
    let mut fragment = String::new();
    let mut pending_dash = false;
    for c in trimmed.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            if pending_dash && !fragment.is_empty() && !fragment.ends_with('/') {
                fragment.push('-');
            }
            pending_dash = false;
            fragment.push(c);
        } else if c == '/' {
            pending_dash = false;
            if !fragment.ends_with('/') && !fragment.is_empty() {
                fragment.push('/');
            }
        } else {
            pending_dash = true;
        }
    }
    let fragment = fragment.trim_matches(|c: char| matches!(c, '.' | '/' | '_' | '-'));
    let mut fragment: String = fragment.chars().take(64).collect();
    while fragment.ends_with(|c: char| matches!(c, '.' | '/' | '_' | '-')) {
        fragment.pop();
    }
    if fragment.is_empty() {
        "update".to_owned()
    } else {
        fragment
    }
}

/// `sanitizeFeatureBranchName`: a fragment without a folder goes under `feature/`.
pub fn sanitize_feature_branch_name(raw: &str) -> String {
    let fragment = sanitize_branch_fragment(raw);
    if fragment.contains('/') {
        fragment
    } else {
        format!("feature/{fragment}")
    }
}

/// `resolveAutoFeatureBranchName`: the preferred name, made unique among `existing` with a `-2`,
/// `-3` suffix, also when a folder of that name is in the way.
pub fn resolve_auto_feature_branch_name(existing: &[String], preferred: Option<&str>) -> String {
    let wanted = preferred
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or("feature/update");
    let base = sanitize_feature_branch_name(wanted);
    let lower: Vec<String> = existing.iter().map(|n| n.to_lowercase()).collect();
    let parts: Vec<&str> = base.split('/').collect();
    let mut resolved = String::new();
    for (index, part) in parts.iter().enumerate() {
        let stem = if resolved.is_empty() {
            (*part).to_owned()
        } else {
            format!("{resolved}/{part}")
        };
        let mut candidate = stem.clone();
        let mut suffix = 2;
        while lower.contains(&candidate)
            || (index == parts.len() - 1
                && lower
                    .iter()
                    .any(|n| n.starts_with(&format!("{candidate}/"))))
        {
            candidate = format!("{stem}-{suffix}");
            suffix += 1;
        }
        resolved = candidate;
    }
    resolved
}

pub async fn local_branch_names(cwd: &Path) -> Result<Vec<String>> {
    Ok(Git::new(cwd)
        .run(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .await?
        .lines()
        .map(str::to_owned)
        .filter(|n| !n.is_empty())
        .collect())
}

// -- committing -------------------------------------------------------------------------------

/// What a commit message is written from.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitContext {
    /// `git diff --cached --name-status`.
    pub staged_summary: String,
    /// The staged patch (empty when it was not asked for).
    pub staged_patch: String,
}

/// Where the work tree's index lives (`rev-parse --git-path index`).
async fn index_path(git: &Git, cwd: &Path) -> Result<std::path::PathBuf> {
    let out = git.run(["rev-parse", "--git-path", "index"]).await?;
    let path = Path::new(line(&out).trim());
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    })
}

/// What `git add` is given: everything, or the chosen paths.
fn add_args(file_paths: Option<&[String]>) -> Vec<String> {
    match file_paths {
        None => vec!["add".into(), "-A".into(), "--".into(), ".".into()],
        Some(paths) => ["add", "-A", "--"]
            .into_iter()
            .map(str::to_owned)
            .chain(paths.iter().cloned())
            .collect(),
    }
}

/// What staging the changes (all, or `file_paths`) would commit, read through a scratch copy of
/// the index so the real one is left alone. `None` when there is nothing to commit.
pub async fn prepare_commit_context(
    cwd: &Path,
    file_paths: Option<&[String]>,
    include_patch: bool,
) -> Result<Option<CommitContext>> {
    let git = Git::new(cwd);
    let scratch = tempfile::tempdir()?;
    let scratch_index = scratch.path().join("index");
    let real = index_path(&git, cwd).await?;
    if real.exists() {
        tokio::fs::copy(&real, &scratch_index).await?;
    } else {
        Git::new(cwd)
            .env("GIT_INDEX_FILE", scratch_index.display().to_string())
            .run(["read-tree", "--empty"])
            .await?;
    }
    let git = git.env("GIT_INDEX_FILE", scratch_index.display().to_string());
    git.run(add_args(file_paths)).await?;
    let summary = git
        .run(["diff", "--cached", "--name-status"])
        .await?
        .trim()
        .to_owned();
    if summary.is_empty() {
        return Ok(None);
    }
    let patch = if include_patch {
        git.run([
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--cached",
            "--patch",
            "--minimal",
        ])
        .await?
    } else {
        String::new()
    };
    Ok(Some(CommitContext {
        staged_summary: summary,
        staged_patch: patch,
    }))
}

/// Which stream a line of commit output (a hook's) came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Stages the changes (all, or `file_paths`) and commits them; hook output goes to `on_output`.
/// `None` when there was nothing to commit.
pub async fn commit(
    cwd: &Path,
    subject: &str,
    body: &str,
    file_paths: Option<&[String]>,
    mut on_output: impl FnMut(OutputStream, String) + Send,
) -> Result<Option<String>> {
    let git = Git::new(cwd);
    git.run(add_args(file_paths)).await?;
    let quiet = git
        .output(["diff", "--cached", "--no-ext-diff", "--quiet"], None)
        .await?;
    let staged = match file_paths {
        None => !quiet.success(),
        Some(paths) => {
            let names = git
                .run(["diff", "--cached", "--no-renames", "--name-only", "-z"])
                .await?;
            names
                .split('\0')
                .any(|name| !name.is_empty() && paths.iter().any(|p| p == name))
        }
    };
    if !staged {
        return Ok(None);
    }
    let mut args: Vec<String> = vec!["commit".into(), "-m".into(), subject.into()];
    if !body.trim().is_empty() {
        args.push("-m".into());
        args.push(body.trim().into());
    }
    if let Some(paths) = file_paths {
        args.push("--only".into());
        args.push("--".into());
        args.extend(paths.iter().cloned());
    }
    let out = git
        .output_lines(args.clone(), |is_err, text| {
            on_output(
                if is_err {
                    OutputStream::Stderr
                } else {
                    OutputStream::Stdout
                },
                text,
            )
        })
        .await?;
    if !out.success() {
        return Err(git.error(args, out));
    }
    let sha = git.run(["rev-parse", "HEAD"]).await?;
    Ok(Some(line(&sha).trim().to_owned()))
}

// -- pushing ----------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum PushStatus {
    Pushed,
    SkippedUpToDate,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PushOutcome {
    pub status: PushStatus,
    pub branch: String,
    /// `origin/feature`.
    pub upstream_branch: Option<String>,
    /// Whether this push recorded the upstream (`None` when it was not a publishing push).
    pub set_upstream: Option<bool>,
}

fn invalid(message: impl Into<String>) -> GitError {
    GitError::Invalid(message.into())
}

/// Pushes the current branch like T3's `pushCurrentBranch`: to its upstream when it has one of its
/// own name; otherwise (first push, or an upstream that is only its base) publishes it under its
/// own name on the primary remote and makes that the upstream.
pub async fn push_current_branch(cwd: &Path, fallback_branch: Option<&str>) -> Result<PushOutcome> {
    let git = Git::new(cwd);
    let branch = match repo::current_branch(cwd).await {
        Some(branch) => branch,
        None => match fallback_branch {
            Some(branch) => branch.to_owned(),
            None => return Err(invalid("Cannot push from detached HEAD.")),
        },
    };
    let upstream = upstream_of(cwd, &branch).await?;
    let counts = git
        .output(
            [
                "rev-list",
                "--left-right",
                "--count",
                &format!("{branch}@{{upstream}}...HEAD"),
            ],
            None,
        )
        .await?;
    let (behind, ahead): (u64, u64) = if counts.success() {
        let mut parts = counts.stdout.split_whitespace();
        (
            parts.next().and_then(|n| n.parse().ok()).unwrap_or(0),
            parts.next().and_then(|n| n.parse().ok()).unwrap_or(0),
        )
    } else {
        (0, 0)
    };
    if let Some(upstream) = &upstream
        && upstream.remote != "."
        && upstream.branch == branch
    {
        if ahead == 0 && behind == 0 {
            return Ok(PushOutcome {
                status: PushStatus::SkippedUpToDate,
                branch,
                upstream_branch: Some(upstream.upstream_ref.clone()),
                set_upstream: None,
            });
        }
        let target = format!("HEAD:refs/heads/{}", upstream.branch);
        git.run(["push", "--", &upstream.remote, &target]).await?;
        return Ok(PushOutcome {
            status: PushStatus::Pushed,
            branch,
            upstream_branch: Some(upstream.upstream_ref.clone()),
            set_upstream: Some(false),
        });
    }

    // Publishing: a branch with no upstream, or whose upstream is the branch it was cut from.
    let Some(remote) = primary_remote(cwd).await? else {
        return Err(invalid(
            "Cannot push because no git remote is configured for this repository.",
        ));
    };
    if upstream.is_none() {
        let tracking = format!("refs/remotes/{remote}/{branch}");
        let contains = git
            .output(["merge-base", "--is-ancestor", "HEAD", &tracking], None)
            .await?;
        if contains.success() {
            return Ok(PushOutcome {
                status: PushStatus::SkippedUpToDate,
                branch,
                upstream_branch: None,
                set_upstream: None,
            });
        }
    }
    // Publishing retargets the upstream, so keep the base it pointed at.
    if let Some(base) = &upstream
        && branch_base(cwd, &branch).await?.is_none()
    {
        let base_ref = if base.remote == "." {
            format!("refs/heads/{}", base.branch)
        } else {
            format!("refs/remotes/{}", base.upstream_ref)
        };
        set_branch_base(cwd, &branch, &base.branch, Some(&base_ref)).await?;
    }
    let target = format!("HEAD:refs/heads/{branch}");
    git.run(["push", "--", &remote, &target]).await?;
    let recorded = record_upstream(&git, &branch, &remote).await;
    Ok(PushOutcome {
        status: PushStatus::Pushed,
        branch: branch.clone(),
        upstream_branch: Some(format!("{remote}/{branch}")),
        set_upstream: Some(recorded),
    })
}

/// What `push -u` records, written by hand because `push -u` can exit 0 without it.
async fn record_upstream(git: &Git, branch: &str, remote: &str) -> bool {
    let merge = format!("refs/heads/{branch}");
    let set = |key: String, value: String| async move {
        git.run(["config", key.as_str(), value.as_str()]).await
    };
    set(format!("branch.{branch}.merge"), merge).await.is_ok()
        && set(format!("branch.{branch}.remote"), remote.to_owned())
            .await
            .is_ok()
}

// -- pull requests ----------------------------------------------------------------------------

/// The base a pull request from `branch` targets, as `resolvePrBase`: the recorded base, else the
/// upstream when it is another branch, else the remote's default branch, else `main`.
pub async fn resolve_pr_base(cwd: &Path, branch: &str) -> Result<(String, String)> {
    let git = Git::new(cwd);
    if let Some(configured) =
        config_value(&git, &format!("branch.{branch}.t3-merge-base-ref")).await?
        && let Some(found) = resolve_base(cwd, configured.trim_start_matches("refs/heads/")).await?
    {
        return Ok((found.0, configured));
    }
    if let Some(base) = branch_base(cwd, branch).await?
        && let Some((name, full)) = resolve_base(cwd, &base).await?
    {
        return Ok((
            name.clone(),
            if full.starts_with("refs/remotes/") {
                full
            } else {
                name
            },
        ));
    }
    if let Some(upstream) = upstream_of(cwd, branch).await?
        && upstream.remote != "."
        && upstream.branch != branch
    {
        return Ok((upstream.branch.clone(), upstream.branch));
    }
    if let Some(remote) = primary_remote(cwd).await?
        && let Some(default) = default_branch_name(cwd, &remote).await?
    {
        return Ok((default.clone(), default));
    }
    Ok(("main".to_owned(), "main".to_owned()))
}

/// What a pull request description is written from.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RangeContext {
    pub commit_summary: String,
    pub diff_summary: String,
    pub diff_patch: String,
}

/// The commits and changes `base_ref` does not have.
pub async fn range_context(cwd: &Path, base_ref: &str) -> Result<RangeContext> {
    let git = Git::new(cwd);
    // The remote's copy of the base when there is one: a local `main` may be behind.
    let base = match primary_remote(cwd).await? {
        Some(remote) if !base_ref.starts_with("refs/") && !base_ref.contains('/') => {
            let tracking = format!("refs/remotes/{remote}/{base_ref}");
            let found = git
                .output(["show-ref", "--verify", "--quiet", &tracking], None)
                .await?;
            if found.success() {
                tracking
            } else {
                base_ref.to_owned()
            }
        }
        _ => base_ref.to_owned(),
    };
    let range = format!("{base}..HEAD");
    let triple = format!("{base}...HEAD");
    let commit_summary = git
        .output(
            ["log", "--format=%h %s%n%b", "--no-color", &range, "--"],
            None,
        )
        .await?;
    let diff_summary = git
        .output(["diff", "--stat", "--no-color", &triple, "--"], None)
        .await?;
    let diff_patch = git
        .output(
            [
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--minimal",
                &triple,
                "--",
            ],
            None,
        )
        .await?;
    Ok(RangeContext {
        commit_summary: commit_summary.stdout.trim().to_owned(),
        diff_summary: diff_summary.stdout.trim().to_owned(),
        diff_patch: diff_patch.stdout,
    })
}

/// How many commits `HEAD` has that `base` does not (`aheadOfDefaultCount`).
pub async fn ahead_of(cwd: &Path, base: &str) -> Result<u64> {
    let out = Git::new(cwd)
        .output(["rev-list", "--count", &format!("{base}..HEAD")], None)
        .await?;
    Ok(if out.success() {
        line(&out.stdout).trim().parse().unwrap_or(0)
    } else {
        0
    })
}

/// A branch's `owner/repo` from a remote URL, for matching a pull request's head repository.
pub async fn remote_url(cwd: &Path, remote: &str) -> Result<Option<String>> {
    let out = Git::new(cwd)
        .output(["remote", "get-url", remote], None)
        .await?;
    Ok(out.success().then(|| line(&out.stdout).trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_fragment_is_lowercase_dashed_and_short() {
        assert_eq!(
            sanitize_branch_fragment("Add the New Thing!"),
            "add-the-new-thing"
        );
        assert_eq!(sanitize_branch_fragment("  --  "), "update");
        assert_eq!(
            sanitize_branch_fragment("fix: it's broken"),
            "fix-its-broken"
        );
        assert_eq!(sanitize_branch_fragment("a".repeat(100).as_str()).len(), 64);
        assert_eq!(sanitize_branch_fragment("team/Add Thing"), "team/add-thing");
    }

    #[test]
    fn a_feature_branch_without_a_folder_goes_under_feature() {
        assert_eq!(sanitize_feature_branch_name("Add b"), "feature/add-b");
        assert_eq!(sanitize_feature_branch_name("team/add-b"), "team/add-b");
    }

    #[test]
    fn a_taken_feature_branch_name_gets_a_suffix() {
        let existing = vec!["main".to_owned(), "feature/add-b".to_owned()];
        assert_eq!(
            resolve_auto_feature_branch_name(&existing, Some("Add b")),
            "feature/add-b-2"
        );
        assert_eq!(
            resolve_auto_feature_branch_name(&existing, None),
            "feature/update"
        );
        // A branch named like the folder is in the way.
        let blocked = vec!["feature".to_owned()];
        assert_eq!(
            resolve_auto_feature_branch_name(&blocked, Some("x")),
            "feature-2/x"
        );
    }
}
