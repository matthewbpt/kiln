mod support;

use std::path::Path;

use kiln_git::worktree::{
    CreateWorktree, DEFAULT_WORKTREE_BRANCH_PREFIX, create_worktree,
    flatten_temporary_worktree_branch_name, is_temporary_worktree_branch, list_worktrees,
    remove_worktree, rename_branch,
};
use sha2::{Digest, Sha256};
use support::{git, init_repo, realpath};

/// The folder name T3 gives a worktree (`GitVcsDriverCore.ts` createWorktree): branch with `/`→`-`
/// cut to 23 bytes, then 16 hex chars of sha256(realpath(gitCommonDir) + "\0" + branch).
fn expected_leaf(repo: &Path, branch_prefix: &str, branch: &str) -> String {
    let common = realpath(&repo.join(".git"));
    let mut h = Sha256::new();
    h.update(common.to_str().unwrap().as_bytes());
    h.update([0u8]);
    h.update(branch.as_bytes());
    format!("{branch_prefix}-{}", &hex::encode(h.finalize())[..16])
}

#[tokio::test]
async fn creates_temporary_branch_worktree_under_repo_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let worktrees = tmp.path().join("worktrees");
    let user_head = git(&repo, &["rev-parse", "HEAD"]);

    let created = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "main",
        branch: None,
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &worktrees,
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();

    assert!(
        is_temporary_worktree_branch(&created.branch, "kiln"),
        "{}",
        created.branch
    );
    let token = created.branch.strip_prefix("kiln/").unwrap();
    assert_eq!(token.len(), 8);
    assert!(
        token
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(
        created.path,
        worktrees.join("myrepo").join(expected_leaf(
            &repo,
            &format!("kiln-{token}"),
            &created.branch
        ))
    );
    assert_eq!(
        git(&created.path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        created.branch
    );
    assert_eq!(git(&created.path, &["rev-parse", "HEAD"]), user_head);
    // The project checkout stays on its branch.
    assert_eq!(
        git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "main"
    );

    let listed = list_worktrees(&repo).await.unwrap();
    let entry = listed
        .iter()
        .find(|w| realpath(&w.path) == realpath(&created.path))
        .expect("listed");
    assert_eq!(entry.branch.as_deref(), Some(created.branch.as_str()));

    remove_worktree(
        &repo,
        &created.path,
        false,
        &kiln_git::worktree::WorktreeManager::Git,
    )
    .await
    .unwrap();
    assert!(!created.path.exists());
    assert_eq!(list_worktrees(&repo).await.unwrap().len(), 1);
    // Removing again is a no-op.
    remove_worktree(
        &repo,
        &created.path,
        false,
        &kiln_git::worktree::WorktreeManager::Git,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn truncates_branch_prefix_and_skips_leftover_folders() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let worktrees = tmp.path().join("wt");
    let branch = "feature/a-really-long-branch-name";
    let leaf = expected_leaf(&repo, "feature-a-really-long-b", branch);
    // A leftover folder at the stable name pushes the new worktree to `-2`.
    std::fs::create_dir_all(worktrees.join("myrepo").join(&leaf)).unwrap();

    let created = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "main",
        branch: Some(branch),
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &worktrees,
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    assert_eq!(created.branch, branch);
    assert_eq!(
        created.path,
        worktrees.join("myrepo").join(format!("{leaf}-2"))
    );
}

#[tokio::test]
async fn hashes_the_physical_git_dir_when_reached_through_a_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(realpath(&repo), &link).unwrap();
    let worktrees = tmp.path().join("wt");

    let created = create_worktree(CreateWorktree {
        repo: &link,
        base_ref: "main",
        branch: Some("other"),
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &worktrees,
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    // repoName is the basename of the path given, as in T3; the hash uses the real git dir.
    assert_eq!(
        created.path,
        worktrees
            .join("link")
            .join(expected_leaf(&repo, "other", "other"))
    );
    assert!(created.path.join("README.md").exists());
}

#[tokio::test]
async fn starts_from_freshly_fetched_origin_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let upstream = init_repo(tmp.path());
    let clone = tmp.path().join("clone");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    // Upstream moves on after the clone; the local main is stale.
    std::fs::write(upstream.join("new.txt"), "new\n").unwrap();
    git(&upstream, &["add", "new.txt"]);
    git(&upstream, &["commit", "-q", "-m", "second"]);
    let upstream_head = git(&upstream, &["rev-parse", "HEAD"]);

    let created = create_worktree(CreateWorktree {
        repo: &clone,
        base_ref: "main",
        branch: Some("t3/feature"),
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &tmp.path().join("wt"),
        start_from_origin: true,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    assert_eq!(git(&created.path, &["rev-parse", "HEAD"]), upstream_head);
    assert_ne!(git(&clone, &["rev-parse", "main"]), upstream_head);
}

#[tokio::test]
async fn bad_base_ref_fails_and_leaves_no_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let err = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "does-not-exist",
        branch: Some("t3/nope"),
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &tmp.path().join("wt"),
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await;
    assert!(err.is_err());
    assert_eq!(git(&repo, &["branch", "--list", "t3/nope"]), "");
}

#[tokio::test]
async fn renames_temporary_branch_avoiding_taken_names() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let created = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "main",
        branch: None,
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &tmp.path().join("wt"),
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    git(&repo, &["branch", "fix-login", "main"]);
    let renamed = rename_branch(&created.path, &created.branch, "fix-login")
        .await
        .unwrap();
    assert_eq!(renamed, "fix-login-1");
    assert_eq!(
        git(&created.path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "fix-login-1"
    );
}

#[tokio::test]
async fn renames_to_a_prefixed_name_avoiding_taken_names() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let created = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "main",
        branch: None,
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &tmp.path().join("wt"),
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    git(&repo, &["branch", "kiln/fix-login", "main"]);
    let renamed = rename_branch(&created.path, &created.branch, "kiln/fix-login")
        .await
        .unwrap();
    assert_eq!(renamed, "kiln/fix-login-1");
}

#[test]
fn recognises_temporary_branches() {
    // From t3code packages/shared/src/git.test.ts.
    assert!(is_temporary_worktree_branch("t3/deadbeef", "kiln"));
    assert!(is_temporary_worktree_branch(" t3/deadbeef ", "kiln"));
    assert!(is_temporary_worktree_branch("t3/DEADBEEF", "kiln"));
    assert!(is_temporary_worktree_branch("t3code/deadbeef", "kiln"));
    assert!(is_temporary_worktree_branch("t3code-deadbeef", "kiln"));
    assert!(is_temporary_worktree_branch(
        "t3code/f4ae4e0e-f971-4d48-b4f2-9cf0aa54ab12",
        "kiln"
    ));
    assert!(!is_temporary_worktree_branch(
        "t3/f4ae4e0e-f971-4d48-b4f2-9cf0aa54ab12",
        "kiln"
    ));
    assert!(!is_temporary_worktree_branch(
        "t3code/f4ae4e0e-f971-1d48-b4f2-9cf0aa54ab12",
        "kiln"
    ));
    assert!(!is_temporary_worktree_branch(
        "t3code/f4ae4e0e-f971-4d48-c4f2-9cf0aa54ab12",
        "kiln"
    ));
    assert!(is_temporary_worktree_branch("t3-deadbeef", "kiln"));
    assert!(!is_temporary_worktree_branch("t3-deadbeef-extra", "kiln"));
    assert!(!is_temporary_worktree_branch("t3-feature", "kiln"));
    assert!(!is_temporary_worktree_branch("t3/feature/demo", "kiln"));
    assert!(!is_temporary_worktree_branch("main", "kiln"));
    assert!(!is_temporary_worktree_branch("t3/deadbeef-extra", "kiln"));
    assert_eq!(
        flatten_temporary_worktree_branch_name("t3/deadbeef"),
        "t3-deadbeef"
    );
    // Our own prefix, and T3's whatever ours is.
    assert!(is_temporary_worktree_branch("kiln/deadbeef", "kiln"));
    assert!(is_temporary_worktree_branch("kiln-deadbeef", "kiln"));
    assert!(is_temporary_worktree_branch("Team/DEADBEEF", "team"));
    assert!(is_temporary_worktree_branch("t3/deadbeef", "team"));
    assert!(!is_temporary_worktree_branch("kiln/deadbeef", "team"));
    assert!(!is_temporary_worktree_branch("kiln/feature", "kiln"));
    assert!(!is_temporary_worktree_branch("kiln/deadbeef-extra", "kiln"));
    assert!(!is_temporary_worktree_branch("kilnx/deadbeef", "kiln"));
    assert_eq!(
        flatten_temporary_worktree_branch_name("kiln/deadbeef"),
        "kiln-deadbeef"
    );
    assert_eq!(
        flatten_temporary_worktree_branch_name("t3code/f4ae4e0e-f971-4d48-b4f2-9cf0aa54ab12"),
        "t3-f4ae4e0e"
    );
    assert_eq!(
        flatten_temporary_worktree_branch_name("t3code-deadbeef"),
        "t3-deadbeef"
    );
    assert_eq!(
        flatten_temporary_worktree_branch_name("t3code/deadbeef"),
        "t3-deadbeef"
    );
}

#[tokio::test]
async fn flattens_temporary_branch_when_a_plain_prefix_branch_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    git(&repo, &["branch", "kiln", "main"]);
    let created = create_worktree(CreateWorktree {
        repo: &repo,
        base_ref: "main",
        branch: None,
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: &tmp.path().join("wt"),
        start_from_origin: false,
        manager: &kiln_git::worktree::WorktreeManager::Git,
    })
    .await
    .unwrap();
    assert!(created.branch.starts_with("kiln-"), "{}", created.branch);
    assert!(is_temporary_worktree_branch(&created.branch, "kiln"));
}

/// Removing a worktree takes its own build output (`target/`) with it.
#[tokio::test]
async fn removing_a_worktree_takes_its_build_output() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    std::fs::write(repo.join(".gitignore"), "/target\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-qm", "ignore target"]);
    let make = |name: &'static str| {
        let worktrees = tmp.path().join(name);
        let repo = repo.clone();
        async move {
            create_worktree(CreateWorktree {
                repo: &repo,
                base_ref: "main",
                branch: None,
                branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
                worktrees_dir: &worktrees,
                start_from_origin: false,
                manager: &kiln_git::worktree::WorktreeManager::Git,
            })
            .await
            .unwrap()
        }
    };

    // An ignored `target/` does not make a worktree unclean: a plain remove deletes it.
    let ignored = make("a").await;
    std::fs::create_dir_all(ignored.path.join("target/debug")).unwrap();
    std::fs::write(ignored.path.join("target/debug/big.rlib"), "x").unwrap();
    remove_worktree(
        &repo,
        &ignored.path,
        false,
        &kiln_git::worktree::WorktreeManager::Git,
    )
    .await
    .unwrap();
    assert!(!ignored.path.exists());

    // An untracked one needs `--force` (which Kiln passes for abandoned worktrees); it goes too.
    git(&repo, &["rm", "-q", ".gitignore"]);
    git(&repo, &["commit", "-qm", "no ignore"]);
    let untracked = make("b").await;
    std::fs::create_dir_all(untracked.path.join("target")).unwrap();
    std::fs::write(untracked.path.join("target/big.rlib"), "x").unwrap();
    assert!(
        remove_worktree(
            &repo,
            &untracked.path,
            false,
            &kiln_git::worktree::WorktreeManager::Git
        )
        .await
        .is_err()
    );
    remove_worktree(
        &repo,
        &untracked.path,
        true,
        &kiln_git::worktree::WorktreeManager::Git,
    )
    .await
    .unwrap();
    assert!(!untracked.path.exists());
}
