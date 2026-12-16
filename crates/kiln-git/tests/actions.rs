mod support;

use std::path::{Path, PathBuf};

use kiln_git::actions::{self, PushStatus};
use kiln_git::worktree::{CreateWorktree, create_worktree};
use support::{git, init_repo};

/// `init_repo` with a local bare `origin` that has `main`.
fn with_remote(dir: &Path) -> (PathBuf, PathBuf) {
    let repo = init_repo(dir);
    let remote = dir.join("remote.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare", "-b", "main"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    (repo, remote)
}

#[tokio::test]
async fn a_worktree_remembers_the_branch_it_was_cut_from() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, _) = with_remote(tmp.path());
    git(&repo, &["branch", "develop"]);
    let created = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "develop",
        branch: Some("feature/x"),
        branch_prefix: kiln_git::worktree::DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &tmp.path().join("wt"),
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    assert_eq!(
        actions::branch_base(&repo, &created.branch)
            .await
            .unwrap()
            .as_deref(),
        Some("develop")
    );
    // Its pull request targets that base, not the remote's default.
    let (base, _) = actions::resolve_pr_base(&repo, "feature/x").await.unwrap();
    assert_eq!(base, "develop");
    assert_eq!(
        actions::comparison_base(&repo, "feature/x")
            .await
            .unwrap()
            .as_deref(),
        Some("develop")
    );
    // A branch with no record compares with the remote's default.
    git(&repo, &["branch", "plain"]);
    assert_eq!(
        actions::comparison_base(&repo, "plain")
            .await
            .unwrap()
            .as_deref(),
        Some("origin/main")
    );
}

#[tokio::test]
async fn a_remote_base_keeps_the_remote_it_came_from() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, _) = with_remote(tmp.path());
    let created = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "origin/main",
        branch: Some("feature/y"),
        branch_prefix: kiln_git::worktree::DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &tmp.path().join("wt"),
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    assert_eq!(
        actions::branch_base(&repo, &created.branch)
            .await
            .unwrap()
            .as_deref(),
        Some("main")
    );
    assert_eq!(
        actions::comparison_base(&repo, "feature/y")
            .await
            .unwrap()
            .as_deref(),
        Some("origin/main")
    );
}

#[tokio::test]
async fn reading_what_would_be_committed_leaves_the_real_index_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    std::fs::write(repo.join("new.txt"), "n\n").unwrap();
    let context = actions::prepare_commit_context(&repo, None, true)
        .await
        .unwrap()
        .expect("changes");
    assert_eq!(context.staged_summary, "A\tnew.txt");
    assert!(context.staged_patch.contains("+n"));
    // Nothing was staged for real.
    assert_eq!(git(&repo, &["diff", "--cached", "--name-only"]).trim(), "");
    // And a clean tree has nothing to say.
    std::fs::remove_file(repo.join("new.txt")).unwrap();
    assert!(
        actions::prepare_commit_context(&repo, None, true)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn only_the_chosen_files_are_committed() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    std::fs::write(repo.join("b.txt"), "b\n").unwrap();
    let mut lines = vec![];
    let sha = actions::commit(&repo, "Add a", "", Some(&["a.txt".to_owned()]), |_, l| {
        lines.push(l)
    })
    .await
    .unwrap();
    assert!(sha.is_some());
    assert_eq!(
        git(&repo, &["show", "--name-only", "--format=", "HEAD"]).trim(),
        "a.txt"
    );
    assert!(lines.iter().any(|l| l.contains("Add a")), "{lines:?}");
    // b.txt is still untouched work.
    assert!(git(&repo, &["status", "--porcelain"]).contains("b.txt"));
    // Nothing selected is staged: no commit.
    let none = actions::commit(&repo, "x", "", Some(&["missing.txt".to_owned()]), |_, _| {}).await;
    assert!(none.map(|o| o.is_none()).unwrap_or(true));
}

#[tokio::test]
async fn pushing_publishes_a_branch_then_finds_it_up_to_date() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, remote) = with_remote(tmp.path());
    git(&repo, &["checkout", "-q", "-b", "feature/z"]);
    std::fs::write(repo.join("z.txt"), "z\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "z"]);
    let first = actions::push_current_branch(&repo, None).await.unwrap();
    assert_eq!(first.status, PushStatus::Pushed);
    assert_eq!(first.upstream_branch.as_deref(), Some("origin/feature/z"));
    assert_eq!(first.set_upstream, Some(true));
    assert!(git(&remote, &["branch", "--list", "feature/z"]).contains("feature/z"));
    let again = actions::push_current_branch(&repo, None).await.unwrap();
    assert_eq!(again.status, PushStatus::SkippedUpToDate);
    // A new commit goes to the upstream it now has.
    std::fs::write(repo.join("z2.txt"), "z\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "z2"]);
    let third = actions::push_current_branch(&repo, None).await.unwrap();
    assert_eq!(third.status, PushStatus::Pushed);
    assert_eq!(third.set_upstream, Some(false));
    // Detached HEAD cannot push.
    git(&repo, &["checkout", "-q", "--detach"]);
    assert!(actions::push_current_branch(&repo, None).await.is_err());
}

#[tokio::test]
async fn a_branch_cut_from_another_publishes_under_its_own_name_and_keeps_its_base() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, remote) = with_remote(tmp.path());
    // Tracks `origin/main`: the upstream is the base, not where it publishes.
    git(
        &repo,
        &["checkout", "-q", "-b", "topic", "--track", "origin/main"],
    );
    std::fs::write(repo.join("t.txt"), "t\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "t"]);
    let outcome = actions::push_current_branch(&repo, None).await.unwrap();
    assert_eq!(outcome.upstream_branch.as_deref(), Some("origin/topic"));
    assert!(git(&remote, &["branch", "--list", "topic"]).contains("topic"));
    // main on the remote was not touched.
    assert_eq!(git(&remote, &["rev-list", "--count", "main"]).trim(), "1");
    assert_eq!(
        actions::branch_base(&repo, "topic")
            .await
            .unwrap()
            .as_deref(),
        Some("main")
    );
}

#[tokio::test]
async fn the_changes_against_the_base_count_committed_and_untracked_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, _) = with_remote(tmp.path());
    git(&repo, &["checkout", "-q", "-b", "feature/c"]);
    std::fs::write(repo.join("c.txt"), "1\n2\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "c"]);
    std::fs::write(repo.join("u.txt"), "u\n").unwrap();
    let changes = actions::changes_against(&repo, "origin/main")
        .await
        .unwrap();
    assert_eq!((changes.insertions, changes.deletions), (3, 0));
    assert_eq!(actions::ahead_of(&repo, "origin/main").await.unwrap(), 1);
}
