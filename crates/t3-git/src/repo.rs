//! Repository state the clients' branch pickers and status bars read, and the few mutations they
//! make: refs, working-tree status, create/switch branch, init and pull. Wire shapes follow
//! `VcsRef`, `VcsStatusLocalResult` and friends in `packages/contracts/src/vcs.ts`; the ordering
//! and defaults were checked against a real T3 server.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::error::{GitError, Result};
use crate::git::{Git, line};

/// The top of the work tree containing `cwd`, or `None` when it is not in a repository.
pub async fn repository_root(cwd: &Path) -> Option<PathBuf> {
    if !cwd.is_dir() {
        return None;
    }
    let out = Git::new(cwd)
        .output(["rev-parse", "--show-toplevel"], None)
        .await
        .ok()?;
    out.success()
        .then(|| PathBuf::from(line(&out.stdout).trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

/// The checked-out branch (`None` when detached or not a repository).
pub async fn current_branch(cwd: &Path) -> Option<String> {
    if !cwd.is_dir() {
        return None;
    }
    let out = Git::new(cwd)
        .output(["symbolic-ref", "--quiet", "--short", "HEAD"], None)
        .await
        .ok()?;
    out.success().then(|| line(&out.stdout).trim().to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefKind {
    #[default]
    All,
    Local,
    Remote,
}

#[derive(Debug, Clone, Default)]
pub struct ListRefs {
    pub query: Option<String>,
    pub cursor: usize,
    pub limit: Option<usize>,
    pub kind: RefKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ref {
    pub name: String,
    pub is_remote: bool,
    pub remote_name: Option<String>,
    pub upstream_ref: Option<String>,
    pub current: bool,
    pub is_default: bool,
    pub worktree_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RefPage {
    pub is_repo: bool,
    pub is_at_repository_root: bool,
    pub has_primary_remote: bool,
    pub refs: Vec<Ref>,
    pub next_cursor: Option<usize>,
    pub total_count: usize,
}

/// The branch a remote's `HEAD` points at (`refs/remotes/<remote>/HEAD`).
async fn remote_default_branch(git: &Git, remote: &str) -> Option<String> {
    let out = git
        .output(
            [
                "symbolic-ref",
                "--quiet",
                &format!("refs/remotes/{remote}/HEAD"),
            ],
            None,
        )
        .await
        .ok()?;
    if out.success() {
        return Some(
            line(&out.stdout)
                .trim()
                .strip_prefix(&format!("refs/remotes/{remote}/"))
                .unwrap_or_default()
                .to_owned(),
        );
    }
    // A remote nobody cloned from has no `HEAD` here: `main` or `master` stand in, as in T3.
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
            .await
            .ok()?;
        if found.success() {
            return Some(name.to_owned());
        }
    }
    None
}

/// Local branches (newest commit first, the current one on top) then remote branches.
pub async fn list_refs(cwd: &Path, options: &ListRefs) -> Result<RefPage> {
    let Some(root) = repository_root(cwd).await else {
        return Ok(RefPage::default());
    };
    let git = Git::new(cwd);
    let remotes: Vec<String> = git
        .output(["remote"], None)
        .await?
        .stdout
        .lines()
        .map(str::to_owned)
        .filter(|r| !r.is_empty())
        .collect();
    let primary = if remotes.iter().any(|r| r == "origin") {
        Some("origin".to_owned())
    } else {
        remotes.first().cloned()
    };
    let default_branch = match &primary {
        Some(remote) => remote_default_branch(&git, remote).await,
        None => None,
    };
    let current = current_branch(cwd).await;
    let worktrees: HashMap<String, String> = crate::worktree::list_worktrees(cwd)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|w| w.branch.map(|b| (b, w.path.display().to_string())))
        .collect();

    let listing = git
        .run([
            "for-each-ref",
            "--format=%(refname)%09%(committerdate:unix)%09%(symref)%09%(upstream:short)",
            "refs/heads",
            "refs/remotes",
        ])
        .await?;
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for entry in listing.lines() {
        let mut fields = entry.split('\t');
        let (Some(full), stamp, symref, upstream) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if symref.is_some_and(|s| !s.is_empty()) {
            continue; // `origin/HEAD`
        }
        let when: i64 = stamp.and_then(|s| s.parse().ok()).unwrap_or(0);
        if let Some(name) = full.strip_prefix("refs/heads/") {
            local.push((
                when,
                Ref {
                    name: name.to_owned(),
                    is_remote: false,
                    remote_name: None,
                    upstream_ref: upstream.filter(|u| !u.is_empty()).map(str::to_owned),
                    current: current.as_deref() == Some(name),
                    is_default: default_branch.as_deref() == Some(name),
                    worktree_path: worktrees.get(name).cloned(),
                },
            ));
        } else if let Some(name) = full.strip_prefix("refs/remotes/") {
            let remote_name = remotes
                .iter()
                .filter(|r| name.starts_with(&format!("{r}/")))
                .max_by_key(|r| r.len())
                .cloned();
            let is_default = match (&remote_name, &default_branch, &primary) {
                (Some(r), Some(b), Some(p)) => r == p && name == format!("{r}/{b}"),
                _ => false,
            };
            remote.push((
                when,
                Ref {
                    name: name.to_owned(),
                    is_remote: true,
                    remote_name,
                    upstream_ref: None,
                    current: false,
                    is_default,
                    worktree_path: None,
                },
            ));
        }
    }
    let by_recency =
        |a: &(i64, Ref), b: &(i64, Ref)| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name));
    local.sort_by(by_recency);
    remote.sort_by(by_recency);
    // The current branch always leads.
    if let Some(at) = local.iter().position(|(_, r)| r.current) {
        let head = local.remove(at);
        local.insert(0, head);
    }
    let mut refs: Vec<Ref> = match options.kind {
        RefKind::Local => local.into_iter().map(|(_, r)| r).collect(),
        RefKind::Remote => remote.into_iter().map(|(_, r)| r).collect(),
        RefKind::All => local.into_iter().chain(remote).map(|(_, r)| r).collect(),
    };
    if let Some(query) = options
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
    {
        let query = query.to_lowercase();
        refs.retain(|r| r.name.to_lowercase().contains(&query));
    }
    let total_count = refs.len();
    let limit = options.limit.unwrap_or(100).clamp(1, 200);
    let page: Vec<Ref> = refs.into_iter().skip(options.cursor).take(limit).collect();
    let end = options.cursor + page.len();
    Ok(RefPage {
        is_repo: true,
        is_at_repository_root: same_path(&root, cwd),
        has_primary_remote: primary.is_some(),
        refs: page,
        next_cursor: (end < total_count).then_some(end),
        total_count,
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FileChange {
    pub path: String,
    pub insertions: u64,
    pub deletions: u64,
}

/// What `vcs.refreshStatus` and the status stream report locally.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LocalStatus {
    pub is_repo: bool,
    pub has_primary_remote: bool,
    pub is_default_ref: bool,
    pub ref_name: Option<String>,
    pub root_path: Option<String>,
    pub files: Vec<FileChange>,
    pub insertions: u64,
    pub deletions: u64,
    pub has_upstream: bool,
    pub ahead_count: u64,
    pub behind_count: u64,
    /// Commits the branch has that the default branch does not.
    pub ahead_of_default_count: u64,
    /// What the branch changes against the branch it was cut from (committed and not).
    pub branch_changes: Option<BranchChanges>,
}

/// `branchChanges`: the line counts against `base_ref` (`origin/main`), when there is a base.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BranchChanges {
    pub base_ref: Option<String>,
    pub insertions: u64,
    pub deletions: u64,
}

pub async fn local_status(cwd: &Path) -> Result<LocalStatus> {
    let Some(root) = repository_root(cwd).await else {
        return Ok(LocalStatus::default());
    };
    let git = Git::new(cwd);
    let page = list_refs(cwd, &ListRefs::default()).await?;
    let ref_name = current_branch(cwd).await;
    let is_default_ref = page
        .refs
        .iter()
        .any(|r| !r.is_remote && r.current && r.is_default)
        || (!page.has_primary_remote && ref_name.is_some());
    // Tracked changes (staged and unstaged) against HEAD, plus untracked files.
    let mut files: BTreeMap<String, FileChange> = BTreeMap::new();
    let head = git
        .output(["rev-parse", "--verify", "--quiet", "HEAD"], None)
        .await?;
    let diff_args: Vec<&str> = if head.success() {
        vec!["diff", "--numstat", "-z", "--no-renames", "HEAD", "--"]
    } else {
        vec!["diff", "--numstat", "-z", "--no-renames", "--cached", "--"]
    };
    let numstat = git.output(diff_args, None).await?;
    // `-z`: `added<TAB>deleted<TAB>path<NUL>`, paths unquoted.
    for entry in numstat.stdout.split('\0').filter(|e| !e.is_empty()) {
        let mut parts = entry.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        files.insert(
            path.to_owned(),
            FileChange {
                path: path.to_owned(),
                insertions: added.parse().unwrap_or(0),
                deletions: removed.parse().unwrap_or(0),
            },
        );
    }
    // Untracked paths are listed, folders collapsed (`dir/`), without line counts: as T3 does.
    let untracked = git
        .output(
            [
                "ls-files",
                "--others",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
            None,
        )
        .await?;
    for path in untracked.stdout.split('\0').filter(|p| !p.is_empty()) {
        files.entry(path.to_owned()).or_insert(FileChange {
            path: path.to_owned(),
            insertions: 0,
            deletions: 0,
        });
    }
    let files: Vec<FileChange> = files.into_values().collect();
    let (mut ahead, mut behind, mut has_upstream) = (0, 0, false);
    let counts = git
        .output(
            ["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
            None,
        )
        .await?;
    if counts.success() {
        has_upstream = true;
        let mut parts = counts.stdout.split_whitespace();
        behind = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        ahead = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    }
    let default_ref = crate::actions::default_ref(cwd).await?;
    let ahead_of_default_count = match (&default_ref, &ref_name) {
        (Some(base), Some(_)) => crate::actions::ahead_of(cwd, base).await?,
        _ => 0,
    };
    // A branch nobody has pushed is ahead of what it was cut from.
    let base_ref = match &ref_name {
        Some(branch) => crate::actions::comparison_base(cwd, branch).await?,
        None => None,
    };
    if !has_upstream && let Some(base) = &base_ref {
        ahead = crate::actions::ahead_of(cwd, base).await?;
    }
    let branch_changes = match &base_ref {
        Some(base) => Some(crate::actions::changes_against(cwd, base).await?),
        None => None,
    };
    Ok(LocalStatus {
        is_repo: true,
        has_primary_remote: page.has_primary_remote,
        is_default_ref,
        ref_name,
        root_path: Some(root.display().to_string()),
        insertions: files.iter().map(|f| f.insertions).sum(),
        deletions: files.iter().map(|f| f.deletions).sum(),
        files,
        has_upstream,
        ahead_count: ahead,
        behind_count: behind,
        ahead_of_default_count,
        branch_changes,
    })
}

fn refuse_option_like(name: &str) -> Result<()> {
    if name.starts_with('-') || name.trim().is_empty() {
        return Err(GitError::Invalid(format!("invalid ref name {name:?}")));
    }
    Ok(())
}

/// Creates a branch at `HEAD`, optionally switching to it. Returns the name.
pub async fn create_branch(cwd: &Path, name: &str, switch: bool) -> Result<String> {
    refuse_option_like(name)?;
    let git = Git::new(cwd);
    if switch {
        git.run(["checkout", "-b", name, "--"]).await?;
    } else {
        git.run(["branch", "--", name]).await?;
    }
    Ok(name.to_owned())
}

/// Switches to a branch. A remote-tracking name (`origin/foo`) creates the local branch it
/// tracks. Returns the branch now checked out.
pub async fn switch_branch(cwd: &Path, name: &str) -> Result<Option<String>> {
    refuse_option_like(name)?;
    let git = Git::new(cwd);
    let local = git
        .output(
            [
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ],
            None,
        )
        .await?;
    if local.success() {
        git.run(["checkout", name, "--"]).await?;
    } else {
        let remote = git
            .output(
                [
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/remotes/{name}"),
                ],
                None,
            )
            .await?;
        if remote.success() {
            let local_name = name.split_once('/').map_or(name, |(_, rest)| rest);
            git.run(["checkout", "--track", "-b", local_name, name])
                .await?;
        } else {
            git.run(["checkout", name, "--"]).await?;
        }
    }
    Ok(current_branch(cwd).await)
}

/// `git init` (creating the folder if needed) with the user's configured default branch.
pub async fn init_repository(cwd: &Path) -> Result<()> {
    tokio::fs::create_dir_all(cwd).await?;
    Git::new(cwd).run(["init"]).await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct PullOutcome {
    pub up_to_date: bool,
    pub ref_name: String,
    pub upstream_ref: Option<String>,
}

/// Fast-forward pull of the current branch.
pub async fn pull_current_branch(cwd: &Path) -> Result<PullOutcome> {
    let git = Git::new(cwd);
    let Some(branch) = current_branch(cwd).await else {
        return Err(GitError::Invalid("Cannot pull a detached HEAD.".into()));
    };
    let upstream = git
        .output(
            [
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ],
            None,
        )
        .await?;
    if !upstream.success() {
        return Err(GitError::Invalid(
            "Current branch has no upstream configured. Push with upstream first.".into(),
        ));
    }
    let upstream_ref = line(&upstream.stdout).trim().to_owned();
    let before = line(&git.run(["rev-parse", "HEAD"]).await?).to_owned();
    git.run(["pull", "--ff-only"]).await?;
    let after = line(&git.run(["rev-parse", "HEAD"]).await?).to_owned();
    Ok(PullOutcome {
        up_to_date: before == after,
        ref_name: branch,
        upstream_ref: Some(upstream_ref),
    })
}

/// What a git invocation printed and how it ended.
#[derive(Debug, Clone, PartialEq)]
pub struct GitOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `git <args>` in `cwd`, whatever the exit code.
pub async fn run_git(cwd: &Path, args: &[&str]) -> Result<GitOutput> {
    let out = Git::new(cwd).output(args, None).await?;
    Ok(GitOutput {
        code: out.code,
        stdout: out.stdout,
        stderr: out.stderr,
    })
}
