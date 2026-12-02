mod support;

use std::fs;

use kiln_git::checkpoint::{
    DiffFileSummary, capture_checkpoint, checkpoint_ref, delete_checkpoint,
    diff_checkpoint_to_worktree, diff_checkpoints, parse_numstat, restore_checkpoint,
};
use support::{git, init_repo};

#[test]
fn ref_name_matches_t3() {
    // Expected value computed independently: printf 'scope-1' | shasum -a 256 | cut -c1-32 | base64url.
    assert_eq!(
        checkpoint_ref("scope-1", 3),
        "refs/t3/orchestration-v2/checkpoints/MjBmZTY2ZDA5OTA0ZGYxM2FlNzRhOWVhNGVlOWFjMDU/ordinal/3"
    );
}

#[test]
fn parses_numstat_with_renames_and_binaries() {
    let raw = "3\t1\tsrc/b.rs\0-\t-\timg.png\0".to_string() + "2\t0\t\0old.txt\0new.txt\0";
    assert_eq!(
        parse_numstat(&raw),
        vec![
            DiffFileSummary {
                path: "img.png".into(),
                previous_path: None,
                additions: 0,
                deletions: 0
            },
            DiffFileSummary {
                path: "new.txt".into(),
                previous_path: Some("old.txt".into()),
                additions: 2,
                deletions: 0
            },
            DiffFileSummary {
                path: "src/b.rs".into(),
                previous_path: None,
                additions: 3,
                deletions: 1
            },
        ]
    );
}

/// Everything about the user's checkout that a capture must not change: HEAD, branch, the
/// staged entries, and status.
fn user_state(repo: &std::path::Path) -> (String, String, String, String) {
    (
        git(repo, &["rev-parse", "HEAD"]),
        git(repo, &["symbolic-ref", "HEAD"]),
        git(repo, &["ls-files", "--stage"]),
        git(repo, &["status", "--porcelain=v1", "-uall"]),
    )
}

#[tokio::test]
async fn capture_diff_restore_round_trip_leaves_user_state_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    fs::write(repo.join("README.md"), "hello\nstaged\n").unwrap();
    git(&repo, &["add", "README.md"]);
    fs::write(repo.join("notes.txt"), "untracked\n").unwrap();
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    fs::create_dir_all(repo.join("target")).unwrap();
    fs::write(repo.join("target/big.bin"), "ignored\n").unwrap();

    let before = user_state(&repo);
    let baseline = checkpoint_ref("thread-1", 0);
    let oid = capture_checkpoint(&repo, &baseline).await.unwrap();
    assert_eq!(
        before,
        user_state(&repo),
        "capture touched HEAD, branch, status or index"
    );
    assert_eq!(git(&repo, &["rev-parse", &baseline]).trim(), oid);
    // The checkpoint is a child of HEAD authored by T3, and holds untracked but not ignored files.
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{baseline}^")]),
        before.0
    );
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%an <%ae>|%B", &baseline]).trim(),
        format!("T3 Code <t3code@users.noreply.github.com>|t3 checkpoint ref={baseline}")
    );
    let leftovers: Vec<_> = fs::read_dir(repo.join(".git"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("t3-checkpoint-")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "scratch index left behind: {leftovers:?}"
    );
    let files = git(&repo, &["ls-tree", "-r", "--name-only", &baseline]);
    assert_eq!(files, ".gitignore\nREADME.md\nnotes.txt\n");

    // The "turn": edit, delete, add.
    fs::write(repo.join("README.md"), "hello\nchanged\n").unwrap();
    fs::remove_file(repo.join("notes.txt")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/new.rs"), "fn main() {}\n").unwrap();

    let live = diff_checkpoint_to_worktree(&repo, &baseline).await.unwrap();
    let after = checkpoint_ref("thread-1", 1);
    capture_checkpoint(&repo, &after).await.unwrap();
    let diff = diff_checkpoints(&repo, &baseline, &after).await.unwrap();
    assert_eq!(live, diff);
    assert_eq!(
        diff.files,
        vec![
            DiffFileSummary {
                path: "README.md".into(),
                previous_path: None,
                additions: 1,
                deletions: 1
            },
            DiffFileSummary {
                path: "notes.txt".into(),
                previous_path: None,
                additions: 0,
                deletions: 1
            },
            DiffFileSummary {
                path: "src/new.rs".into(),
                previous_path: None,
                additions: 1,
                deletions: 0
            },
        ]
    );
    assert!(
        diff.patch.contains("diff --git a/README.md b/README.md\n"),
        "{}",
        diff.patch
    );
    assert!(diff.patch.contains("-staged\n+changed\n"), "{}", diff.patch);
    assert!(diff.patch.contains("+++ b/src/new.rs\n"), "{}", diff.patch);

    // Roll the files back to the baseline.
    assert!(restore_checkpoint(&repo, &baseline).await.unwrap());
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "hello\nstaged\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "untracked\n"
    );
    assert!(!repo.join("src/new.rs").exists());
    assert!(
        repo.join("target/big.bin").exists(),
        "ignored files survive a restore"
    );
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), before.0);
    assert_eq!(git(&repo, &["symbolic-ref", "HEAD"]), before.1);
    assert!(
        diff_checkpoint_to_worktree(&repo, &baseline)
            .await
            .unwrap()
            .files
            .is_empty()
    );

    delete_checkpoint(&repo, &after).await.unwrap();
    assert!(
        !restore_checkpoint(&repo, &after).await.unwrap(),
        "missing ref restores nothing"
    );
}

#[tokio::test]
async fn captures_in_a_repo_without_commits_and_through_a_symlinked_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "-q"]);
    fs::write(empty.join("a.txt"), "a\n").unwrap();
    let r = checkpoint_ref("s", 0);
    capture_checkpoint(&empty, &r).await.unwrap();
    assert_eq!(
        git(&empty, &["ls-tree", "-r", "--name-only", &r]),
        "a.txt\n"
    );
    assert_eq!(git(&empty, &["status", "--porcelain"]), "?? a.txt\n");

    let repo = init_repo(tmp.path());
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(std::fs::canonicalize(&repo).unwrap(), &link).unwrap();
    fs::write(link.join("x.txt"), "x\n").unwrap();
    capture_checkpoint(&link, &r).await.unwrap();
    assert_eq!(
        git(&repo, &["ls-tree", "-r", "--name-only", &r]),
        "README.md\nx.txt\n"
    );
}
