//! Worktrees managed by worktrunk (`wt`), so the repository's and the user's worktrunk hooks run.
//! These drive the real `wt` binary with an isolated user config; they are skipped when `wt` is
//! not installed.

mod support;

use std::path::{Path, PathBuf};

use kiln_git::worktree::{
    CreateWorktree, DEFAULT_WORKTREE_BRANCH_PREFIX, WorktreeManager, Worktrunk,
    add_worktree_for_branch, create_worktree, list_worktrees, remove_worktree,
};
use support::{git, init_repo, realpath};

/// A worktrunk manager whose user config puts worktrees in `<dir>/wts/<branch>` and adds the
/// given hook lines; `None` when `wt` is not installed.
fn worktrunk(dir: &Path, hooks: &str) -> Option<WorktreeManager> {
    let installed = std::process::Command::new("wt")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !installed {
        eprintln!("skipping: `wt` (worktrunk) is not installed");
        return None;
    }
    let config = dir.join("worktrunk.toml");
    let wts = realpath(dir).join("wts");
    std::fs::write(
        &config,
        format!(
            "worktree-path = \"{}/{{{{ branch | sanitize }}}}\"\n{hooks}\n",
            wts.display()
        ),
    )
    .unwrap();
    Some(WorktreeManager::Worktrunk(Worktrunk {
        program: PathBuf::from("wt"),
        user_config: Some(config),
    }))
}

fn input<'a>(
    repo: &'a Path,
    branch: Option<&'a str>,
    unused_dir: &'a Path,
    manager: &'a WorktreeManager,
) -> CreateWorktree<'a> {
    CreateWorktree {
        repo,
        base_ref: "main",
        branch,
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: unused_dir,
        start_from_origin: false,
        manager,
    }
}

#[tokio::test]
async fn creates_the_worktree_where_worktrunk_says_and_runs_its_hooks() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let Some(wt) = worktrunk(tmp.path(), r#"pre-start = "echo ran > hook.txt""#) else {
        return;
    };
    let kiln_dir = tmp.path().join("kiln-worktrees");

    let created = create_worktree(input(&repo, Some("feature/a"), &kiln_dir, &wt))
        .await
        .unwrap();

    assert_eq!(created.branch, "feature/a");
    assert_eq!(
        realpath(&created.path),
        realpath(tmp.path()).join("wts/feature-a")
    );
    assert_eq!(
        std::fs::read_to_string(created.path.join("hook.txt")).unwrap(),
        "ran\n"
    );
    assert!(!kiln_dir.exists());
    let listed = list_worktrees(&repo).await.unwrap();
    assert!(
        listed
            .iter()
            .any(|w| w.branch.as_deref() == Some("feature/a"))
    );
    // The base is recorded as for a git-made worktree, so its PR targets `main`.
    assert_eq!(
        kiln_git::actions::branch_base(&repo, "feature/a")
            .await
            .unwrap()
            .as_deref(),
        Some("main")
    );
}

#[tokio::test]
async fn a_failing_hook_fails_creation_and_leaves_nothing_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let Some(wt) = worktrunk(tmp.path(), r#"pre-start = "echo nope >&2; exit 3""#) else {
        return;
    };

    let err = create_worktree(input(&repo, Some("broken"), tmp.path(), &wt))
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("wt "), "{err}");
    assert!(err.contains("exit code 3"), "{err}");
    assert!(!tmp.path().join("wts/broken").exists());
    assert_eq!(list_worktrees(&repo).await.unwrap().len(), 1);
    assert!(git(&repo, &["branch", "--list", "broken"]).is_empty());
}

#[tokio::test]
async fn removal_goes_through_worktrunk_and_keeps_the_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let marker = realpath(tmp.path()).join("removed.txt");
    let hook = format!(r#"pre-remove = "echo bye > '{}'""#, marker.display());
    let Some(wt) = worktrunk(tmp.path(), &hook) else {
        return;
    };
    let created = create_worktree(input(&repo, Some("feature/b"), tmp.path(), &wt))
        .await
        .unwrap();
    std::fs::write(created.path.join("scratch.txt"), "dirty").unwrap();

    // Like `git worktree remove`, a dirty worktree needs `force`.
    assert!(
        remove_worktree(&repo, &created.path, false, &wt)
            .await
            .is_err()
    );
    remove_worktree(&repo, &created.path, true, &wt)
        .await
        .unwrap();

    assert!(!created.path.exists());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "bye\n");
    assert_eq!(
        git(&repo, &["branch", "--list", "feature/b"]).trim(),
        "feature/b"
    );
    // Already gone: a no-op, as with git.
    remove_worktree(&repo, &created.path, false, &wt)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_existing_branch_opens_in_a_worktrunk_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    git(&repo, &["branch", "existing"]);
    let Some(wt) = worktrunk(tmp.path(), r#"pre-start = "touch hook.txt""#) else {
        return;
    };

    let opened = add_worktree_for_branch(&repo, "existing", tmp.path(), &wt)
        .await
        .unwrap();

    assert_eq!(opened.branch, "existing");
    assert_eq!(
        realpath(&opened.path),
        realpath(tmp.path()).join("wts/existing")
    );
    assert!(opened.path.join("hook.txt").exists());
}
