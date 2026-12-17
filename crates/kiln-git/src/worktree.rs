//! Thread worktrees, created the way T3 Code does (`GitVcsDriverCore.ts` createWorktree,
//! `ThreadLaunchService.ts`, `packages/shared/src/git.ts`).

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::error::{GitError, Result};
use crate::git::{Git, line};
pub use crate::worktrunk::{Worktrunk, WorktrunkRun, WorktrunkShell};

/// What makes and removes worktrees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WorktreeManager {
    /// `git worktree`, under Kiln's worktrees folder, as T3 Code does.
    #[default]
    Git,
    /// worktrunk (`wt`): its worktree-path template decides where, and its hooks run.
    Worktrunk(Worktrunk),
}

/// Prefix of generated branch names unless the server is set to another one. T3 Code uses `t3`;
/// its branches stay recognised (see [`is_temporary_worktree_branch`]).
pub const DEFAULT_WORKTREE_BRANCH_PREFIX: &str = "kiln";

/// Bytes of the branch kept in a worktree folder name.
const FOLDER_BRANCH_PREFIX_BYTES: usize = 23;

/// T3 Code's temporary names (`isTemporaryWorktreeBranch`): `t3/<hex>`, `t3-<hex>`, and the
/// legacy `t3code` forms.
static T3_TEMP_BRANCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:t3[-/][0-9a-f]{8}|t3code(?:[-/][0-9a-f]{8}|/[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}))$",
    )
    .unwrap()
});

/// A fresh temporary branch name, `<prefix>/<8 hex>` (`buildTemporaryWorktreeBranchName`).
pub fn temporary_worktree_branch_name(prefix: &str) -> String {
    format!("{prefix}/{}", hex::encode(rand::random::<[u8; 4]>()))
}

/// Whether `name` is a generated temporary branch that should be renamed once a real name is
/// known (`isTemporaryWorktreeBranch`): `<prefix>/<8 hex>` or `<prefix>-<8 hex>`, or one of
/// T3 Code's, whatever `prefix` is.
pub fn is_temporary_worktree_branch(name: &str, prefix: &str) -> bool {
    let name = name.trim().to_lowercase();
    T3_TEMP_BRANCH.is_match(&name)
        || name
            .strip_prefix(&prefix.to_lowercase())
            .and_then(|rest| rest.strip_prefix(['-', '/']))
            .is_some_and(|token| token.len() == 8 && token.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `flattenTemporaryWorktreeBranchName`: `<prefix>/<hex>` as `<prefix>-<hex>` (a legacy
/// `t3code` name as `t3-<hex>`).
pub fn flatten_temporary_worktree_branch_name(name: &str) -> String {
    let normalized = name.trim().to_lowercase();
    match normalized.strip_prefix("t3code") {
        Some(rest) => format!("t3-{}", rest.chars().skip(1).take(8).collect::<String>()),
        None => normalized.replace('/', "-"),
    }
}

/// Why an explicit new worktree branch cannot be created.
#[derive(Debug, PartialEq, Eq)]
pub enum NewBranchRefusal {
    Invalid,
    Exists,
    Conflicts(String),
}

/// Checks a local branch before launching. If Git cannot inspect the repository, provisioning
/// will report the underlying error. Temporary names can skip nesting conflicts because
/// provisioning can flatten them.
pub async fn new_branch_refusal(
    repo: &Path,
    branch: &str,
    branch_prefix: &str,
) -> Option<NewBranchRefusal> {
    let git = Git::new(repo);
    let branches = git
        .run(["for-each-ref", "--format=%(refname:strip=2)", "refs/heads/"])
        .await
        .ok()?;
    if branch.starts_with('-') || branch.contains('\0') {
        return Some(NewBranchRefusal::Invalid);
    }
    let format = git
        .output(["check-ref-format", "--branch", branch], None)
        .await
        .ok()?;
    // `--branch` also accepts @{-1} as shorthand. A name must be literal.
    if !format.success() || format.stdout.strip_suffix('\n') != Some(branch) {
        return Some(NewBranchRefusal::Invalid);
    }

    let ignore_case = git
        .run(["config", "--bool", "--get", "core.ignorecase"])
        .await
        .is_ok_and(|value| value.trim() == "true");
    let matches = |a: &str, b: &str| {
        if ignore_case {
            a.to_lowercase() == b.to_lowercase()
        } else {
            a == b
        }
    };
    if branches.lines().any(|existing| matches(existing, branch)) {
        return Some(NewBranchRefusal::Exists);
    }
    if is_temporary_worktree_branch(branch, branch_prefix) {
        return None;
    }

    let nested_under = |child: &str, parent: &str| {
        child
            .match_indices('/')
            .any(|(i, _)| matches(&child[..i], parent))
    };
    branches
        .lines()
        .find(|existing| nested_under(existing, branch) || nested_under(branch, existing))
        .map(|existing| NewBranchRefusal::Conflicts(existing.to_owned()))
}

/// `~/.t3/worktrees` for a T3 home of `~/.t3` (`apps/server/src/config.ts`).
pub fn default_worktrees_dir(t3_home: &Path) -> PathBuf {
    t3_home.join("worktrees")
}

/// Input to [`create_worktree`].
#[derive(Debug, Clone, Copy)]
pub struct CreateWorktree<'a> {
    /// The project checkout to branch from.
    pub repo: &'a Path,
    /// Branch, tag or commit the new branch starts at.
    pub base_ref: &'a str,
    /// The new branch; `None` generates a temporary `<branch_prefix>/<hex>` name.
    pub branch: Option<&'a str>,
    /// Prefix of a generated branch name, e.g. [`DEFAULT_WORKTREE_BRANCH_PREFIX`].
    pub branch_prefix: &'a str,
    /// Parent of all managed worktrees, e.g. [`default_worktrees_dir`].
    pub worktrees_dir: &'a Path,
    /// Fetch `base_ref` from its remote first and start from the fetched commit.
    pub start_from_origin: bool,
    /// What makes the worktree. With worktrunk, `worktrees_dir` is not used.
    pub manager: &'a WorktreeManager,
}

/// A created worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub path: PathBuf,
    pub branch: String,
}

/// One entry of `git worktree list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub head: Option<String>,
    /// Short branch name; `None` when detached.
    pub branch: Option<String>,
    /// Git reports that this registration can be pruned.
    pub prunable: bool,
}

impl WorktreeEntry {
    /// Whether a ref can advertise this checkout.
    pub fn is_available(&self) -> bool {
        !self.prunable && self.path.is_dir()
    }
}

/// `path.resolve`: absolute and lexically normalised, without following symlinks.
fn resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The physical git common dir (shared by all worktrees of a repository).
pub(crate) async fn git_common_dir(cwd: &Path) -> Result<PathBuf> {
    let out = Git::new(cwd).run(["rev-parse", "--git-common-dir"]).await?;
    let raw = PathBuf::from(line(&out));
    // Git reports relative paths from the physical cwd, which can differ from a symlink.
    let resolved = if raw.is_absolute() {
        raw
    } else {
        std::fs::canonicalize(cwd)
            .unwrap_or_else(|_| cwd.to_path_buf())
            .join(raw)
    };
    Ok(std::fs::canonicalize(&resolved).unwrap_or(resolved))
}

/// `<worktreesDir>/<repoName>/<branch prefix>-<hash>`, before any `-N` suffix.
async fn worktree_base_path(repo: &Path, worktrees_dir: &Path, branch: &str) -> Result<PathBuf> {
    let repo_name = resolve(repo)
        .file_name()
        .map(|n| n.to_os_string())
        .ok_or_else(|| GitError::Invalid(format!("{} has no folder name", repo.display())))?;
    let common_dir = git_common_dir(repo).await?;
    let mut hasher = Sha256::new();
    hasher.update(common_dir.as_os_str().as_encoded_bytes());
    hasher.update([0u8]);
    hasher.update(branch.as_bytes());
    let hash = hex::encode(hasher.finalize());
    let mut prefix = String::new();
    for ch in branch.replace('/', "-").chars() {
        if prefix.len() + ch.len_utf8() > FOLDER_BRANCH_PREFIX_BYTES {
            break;
        }
        prefix.push(ch);
    }
    Ok(resolve(worktrees_dir)
        .join(repo_name)
        .join(format!("{prefix}-{}", &hash[..16])))
}

async fn remote_names(git: &Git) -> Result<Vec<String>> {
    let out = git.run(["remote"]).await?;
    let mut names: Vec<String> = out
        .lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    Ok(names)
}

/// `resolveWorktreeBaseRemote`: which remote branch a base ref names, if any.
async fn worktree_base_remote(git: &Git, base_ref: &str) -> Result<Option<(String, String)>> {
    let remotes = remote_names(git).await?;
    let local_ref = format!("refs/heads/{base_ref}");
    let out = git
        .run([
            "for-each-ref",
            "--format=%(refname)\t%(upstream:remotename)\t%(upstream:remoteref)",
            &local_ref,
        ])
        .await?;
    let local = out
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .find(|parts| parts.first() == Some(&local_ref.as_str()));
    let target = match local {
        Some(parts) => {
            let remote = parts.get(1).copied().unwrap_or("");
            let merge = parts.get(2).copied().unwrap_or("");
            match merge.strip_prefix("refs/heads/") {
                Some(branch) if remotes.iter().any(|r| r == remote) => {
                    Some((remote.to_string(), branch.to_string()))
                }
                _ => None,
            }
        }
        None => remotes.iter().find_map(|remote| {
            let branch = base_ref.strip_prefix(&format!("{remote}/"))?;
            (!branch.is_empty()).then(|| (remote.clone(), branch.to_string()))
        }),
    };
    let (remote, branch) = target.unwrap_or_else(|| ("origin".into(), base_ref.into()));
    static NOT_A_BRANCH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\x00-\x20\x7f~^:?*\[\\]|\.\.|@\{").unwrap());
    let valid = remotes.contains(&remote)
        && branch != "HEAD"
        && !branch.starts_with('-')
        && !NOT_A_BRANCH.is_match(&branch);
    Ok(valid.then_some((remote, branch)))
}

/// `fetchWorktreeBaseCommit`: fetch the base branch and return its fresh commit, or `None` when
/// the remote no longer has it.
async fn fetch_worktree_base(git: &Git, remote: &str, branch: &str) -> Result<Option<String>> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = ["fetch", "--quiet", "--no-tags", "--", remote, &refspec];
    let out = git.output(args, None).await?;
    if !out.success() {
        let missing = format!("fatal: couldn't find remote ref refs/heads/{branch}");
        if out.stderr.lines().any(|l| l == missing) {
            return Ok(None);
        }
        return Err(git.error(args, out));
    }
    let rev = format!("refs/remotes/{remote}/{branch}^{{commit}}");
    let out = git
        .output(["rev-parse", "--verify", "--quiet", &rev], None)
        .await?;
    Ok(out.success().then(|| out.stdout.trim().to_string()))
}

fn refuse_option_like(name: &str) -> Result<()> {
    if name.starts_with('-') {
        return Err(GitError::Invalid(format!(
            "refusing option-like ref name {name:?}"
        )));
    }
    Ok(())
}

/// `git branch` + `git worktree add` under `worktrees_dir`; the branch is deleted again when the
/// worktree cannot be added.
async fn add_on_new_branch(
    git: &Git,
    repo: &Path,
    worktrees_dir: &Path,
    branch: &str,
    start_ref: &str,
) -> Result<PathBuf> {
    let base_path = worktree_base_path(repo, worktrees_dir, branch).await?;
    let mut path = base_path.clone();
    let mut suffix = 2;
    while path.exists() {
        path = PathBuf::from(format!("{}-{suffix}", base_path.display()));
        suffix += 1;
    }

    git.run(["branch", "--", branch, start_ref]).await?;
    let workers = git
        .output(["config", "--get", "checkout.workers"], None)
        .await
        .ok()
        .filter(|o| o.success())
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_else(|| "0".into());
    let workers_config = format!("checkout.workers={workers}");
    let path_arg = path.as_os_str().to_string_lossy().into_owned();
    let add = [
        "-c",
        workers_config.as_str(),
        "worktree",
        "add",
        "--",
        path_arg.as_str(),
        branch,
    ];
    let out = git.output(add, None).await?;
    if !out.success() {
        let err = git.error(add, out);
        if let Err(cleanup) = git.run(["branch", "-D", "--", branch]).await {
            tracing::warn!(%cleanup, "could not delete the branch of a failed worktree");
        }
        return Err(err);
    }
    Ok(path)
}

/// Create a worktree on a new branch, as `orchestration.launchThread` does for the `worktree`
/// workspace strategy. On failure the new branch is deleted again.
///
/// Not yet ported: sparse checkout, submodule initialisation, the checkout cache, `--lock`.
pub async fn create_worktree(input: CreateWorktree<'_>) -> Result<CreatedWorktree> {
    let generated = input.branch.is_none();
    let mut branch = input
        .branch
        .map(str::to_string)
        .unwrap_or_else(|| temporary_worktree_branch_name(input.branch_prefix));
    refuse_option_like(input.base_ref)?;
    refuse_option_like(&branch)?;
    let git = Git::new(input.repo);

    // An existing `kiln` branch blocks `kiln/<hex>`, so a temporary name flattens to `kiln-<hex>`.
    if generated || is_temporary_worktree_branch(&branch, input.branch_prefix) {
        let parts: Vec<&str> = branch.split('/').collect();
        for depth in 1..parts.len() {
            let parent = format!("refs/heads/{}^{{commit}}", parts[..depth].join("/"));
            let found = git
                .output(["rev-parse", "--verify", "--quiet", &parent], None)
                .await?;
            if found.success() {
                branch = if generated {
                    branch.replace('/', "-")
                } else {
                    flatten_temporary_worktree_branch_name(&branch)
                };
                break;
            }
        }
    }

    let mut start_ref = input.base_ref.to_string();
    if input.start_from_origin
        && let Some((remote, remote_branch)) = worktree_base_remote(&git, input.base_ref).await?
        && let Some(commit) = fetch_worktree_base(&git, &remote, &remote_branch).await?
    {
        start_ref = commit;
    }

    let path = match input.manager {
        WorktreeManager::Git => {
            add_on_new_branch(&git, input.repo, input.worktrees_dir, &branch, &start_ref).await?
        }
        WorktreeManager::Worktrunk(wt) => wt.switch(input.repo, &branch, Some(&start_ref)).await?,
    };
    // Remember what the branch was cut from: its pull request targets that, not the default.
    match crate::actions::resolve_base(input.repo, input.base_ref).await {
        Ok(Some((name, full))) => {
            if let Err(error) =
                crate::actions::set_branch_base(input.repo, &branch, &name, Some(&full)).await
            {
                tracing::warn!(%error, "could not record the base branch of a new worktree");
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "could not resolve the base branch of a new worktree"),
    }
    Ok(CreatedWorktree { path, branch })
}

/// A worktree checking out the existing local `branch` (the branch picker's "open in worktree").
/// With worktrunk, a branch that already has a worktree gets that one.
pub async fn add_worktree_for_branch(
    repo: &Path,
    branch: &str,
    worktrees_dir: &Path,
    manager: &WorktreeManager,
) -> Result<CreatedWorktree> {
    refuse_option_like(branch)?;
    if let WorktreeManager::Worktrunk(wt) = manager {
        return Ok(CreatedWorktree {
            path: wt.switch(repo, branch, None).await?,
            branch: branch.to_owned(),
        });
    }
    let git = Git::new(repo);
    let base_path = worktree_base_path(repo, worktrees_dir, branch).await?;
    let mut path = base_path.clone();
    let mut suffix = 2;
    while path.exists() {
        path = PathBuf::from(format!("{}-{suffix}", base_path.display()));
        suffix += 1;
    }
    let path_arg = path.as_os_str().to_string_lossy().into_owned();
    git.run(["worktree", "add", "--", path_arg.as_str(), branch])
        .await?;
    Ok(CreatedWorktree {
        path,
        branch: branch.to_owned(),
    })
}

/// `git worktree list --porcelain -z`. Git before 2.36 (Ubuntu 22.04 has 2.34) has no `-z` there
/// and exits with its usage status; its lines are the same fields.
async fn porcelain_list(git: &Git) -> Result<String> {
    match git.run(["worktree", "list", "--porcelain", "-z"]).await {
        Err(GitError::Command {
            code: Some(129), ..
        }) => Ok(git
            .run(["worktree", "list", "--porcelain"])
            .await?
            .replace('\n', "\0")),
        listed => listed,
    }
}

/// `git worktree list` for the repository containing `repo`, main checkout first.
pub async fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let out = porcelain_list(&Git::new(repo)).await?;
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for field in out.split('\0') {
        if field.is_empty() {
            entries.extend(current.take());
        } else if let Some(path) = field.strip_prefix("worktree ") {
            entries.extend(current.take());
            current = Some(WorktreeEntry {
                path: PathBuf::from(path),
                head: None,
                branch: None,
                prunable: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if field == "prunable" || field.starts_with("prunable ") {
                entry.prunable = true;
            } else if let Some(head) = field.strip_prefix("HEAD ") {
                entry.head = Some(head.to_string());
            } else if let Some(branch) = field.strip_prefix("branch ") {
                entry.branch = Some(
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_string(),
                );
            }
        }
    }
    entries.extend(current);
    Ok(entries)
}

/// Remove a linked worktree, keeping its branch. Removing one that is already gone is a no-op
/// (it is pruned).
pub async fn remove_worktree(
    repo: &Path,
    path: &Path,
    force: bool,
    manager: &WorktreeManager,
) -> Result<()> {
    let git = Git::new(repo);
    let target = resolve(&repo.join(path)).to_string_lossy().into_owned();
    if let WorktreeManager::Worktrunk(wt) = manager
        && Path::new(&target).exists()
    {
        return wt.remove(repo, &target, force).await;
    }
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.extend(["--", target.as_str()]);
    let out = git.output(&args, None).await?;
    if out.success() {
        return Ok(());
    }
    let stderr = out.stderr.to_lowercase();
    let missing = stderr.contains("is not a working tree") || stderr.contains("does not exist");
    if missing && !Path::new(&target).exists() {
        git.run(["worktree", "prune"]).await?;
        return Ok(());
    }
    Err(git.error(&args, out))
}

/// `resolveAvailableBranchName`: `requested`, or a `-N` variant when it (or a ref nested under
/// it) is taken.
async fn available_branch_name(git: &Git, requested: &str) -> Result<String> {
    let out = git
        .run(["for-each-ref", "--format=%(refname:strip=2)", "refs/heads/"])
        .await?;
    let branches: HashSet<String> = out
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut blocked = branches.clone();
    for branch in &branches {
        let segments: Vec<&str> = branch.split('/').collect();
        for i in 1..segments.len() {
            blocked.insert(segments[..i].join("/"));
        }
    }
    let segments: Vec<&str> = requested.split('/').collect();
    let blocked_by_parent =
        (1..segments.len()).any(|i| branches.contains(&segments[..i].join("/").to_lowercase()));
    let desired = if blocked_by_parent {
        segments.join("-")
    } else {
        requested.to_string()
    };
    if !blocked.contains(&desired.to_lowercase()) {
        return Ok(desired);
    }
    (1..=100)
        .map(|n| format!("{desired}-{n}"))
        .find(|candidate| !blocked.contains(&candidate.to_lowercase()))
        .ok_or_else(|| GitError::Invalid(format!("no free branch name near {requested:?}")))
}

/// Rename `old` to `new` (or the nearest free variant of it) and return the name used. This is
/// how a temporary `t3/<hex>` branch gets its generated name.
pub async fn rename_branch(cwd: &Path, old: &str, new: &str) -> Result<String> {
    if old == new {
        return Ok(new.to_string());
    }
    refuse_option_like(new)?;
    let git = Git::new(cwd);
    let target = available_branch_name(&git, new).await?;
    git.run(["branch", "-m", "--", old, &target]).await?;
    Ok(target)
}
/// Detect a folder whose gitfile points to metadata for linked worktrees within it.
pub async fn is_worktree_container(root: &Path) -> bool {
    let Ok(file) = tokio::fs::read_to_string(root.join(".git")).await else {
        return false;
    };
    let Some(target) = file
        .strip_prefix("gitdir: ")
        .map(|path| path.trim_end_matches(['\r', '\n']))
        .filter(|target| !target.is_empty())
    else {
        return false;
    };
    let (Ok(real_root), Ok(git_dir)) = (
        tokio::fs::canonicalize(root).await,
        tokio::fs::canonicalize(root.join(target)).await,
    ) else {
        return false;
    };
    if git_dir == real_root || !git_dir.starts_with(&real_root) {
        return false;
    }
    let git = Git::new(root).env("GIT_DIR", git_dir.to_string_lossy());
    match git.run(["rev-parse", "--is-bare-repository"]).await {
        Ok(bare) if bare.trim() == "true" => {}
        Ok(_) => {
            if tokio::fs::try_exists(git_dir.join("index"))
                .await
                .unwrap_or(true)
                || git
                    .run(["rev-parse", "--quiet", "--verify", "HEAD^{commit}"])
                    .await
                    .is_err()
            {
                return false;
            }
        }
        Err(_) => return false,
    }
    let Ok(worktrees) = porcelain_list(&git).await else {
        return false;
    };
    for worktree in worktrees
        .split('\0')
        .filter_map(|field| field.strip_prefix("worktree "))
        .skip(1)
    {
        if tokio::fs::canonicalize(worktree)
            .await
            .is_ok_and(|path| path != real_root && path.starts_with(&real_root))
        {
            return true;
        }
    }
    false
}
