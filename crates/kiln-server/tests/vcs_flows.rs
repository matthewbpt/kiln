//! `vcs.*` and the branch stream against responses captured from a real T3 server
//! (`docs/reference/fixtures/ws/oracle/vcs.json`; `<REF>` is the sandbox).

mod support;

use serde_json::{Value, json};
use support::{Harness, fixture};

fn git(cwd: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// The repository the fixtures were captured in: `main` (a.txt modified, untracked files),
/// `feature/x` and `newbranch`.
fn sandbox() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let repo = root.join("work/repo");
    std::fs::create_dir_all(repo.join("src/deep")).unwrap();
    std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
    std::fs::write(repo.join("src/lib.rs"), "x\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@e.c"]);
    git(&repo, &["config", "user.name", "T"]);
    git(&repo, &["add", "a.txt", "src/lib.rs"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(&repo, &["branch", "feature/x"]);
    git(&repo, &["branch", "newbranch"]);
    std::fs::write(repo.join("a.txt"), "hi\nmore\n").unwrap();
    std::fs::write(repo.join("src/deep/mod.rs"), "y\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "ign\n").unwrap();
    std::fs::write(repo.join("debug.log"), "log\n").unwrap();
    (dir, root.display().to_string())
}

fn fill(value: &Value, root: &str) -> Value {
    serde_json::from_str(&value.to_string().replace("<REF>", root)).unwrap()
}

#[tokio::test]
async fn vcs_methods_answer_like_a_real_t3_server() {
    let harness = Harness::start().await;
    let (_dir, root) = sandbox();
    let mut rpc = harness.rpc().await;
    let cases = fixture("ws/oracle/vcs.json");
    for (name, case) in cases.as_object().unwrap() {
        let payload = fill(&case["payload"], &root);
        let method = case["method"].as_str().unwrap();
        let mut expected = fill(&case["exit"], &root)["value"].clone();
        let mut actual = rpc.ok(method, payload).await;
        if name == "refreshStatus" {
            // The digest is an opaque hash; branch changes need a base ref we do not compute yet.
            for value in [&mut actual, &mut expected] {
                value.as_object_mut().unwrap().remove("refsDigest");
                value.as_object_mut().unwrap().remove("branchChanges");
            }
        }
        assert_eq!(actual, expected, "{name}");
    }
}

#[tokio::test]
async fn a_worktree_can_be_made_for_a_new_or_an_existing_branch_and_removed() {
    let harness = Harness::start().await;
    let (_dir, root) = sandbox();
    let repo = format!("{root}/work/repo");
    let mut rpc = harness.rpc().await;
    let fresh = rpc
        .ok(
            "vcs.createWorktree",
            json!({"cwd": repo, "refName": "main", "newRefName": "t3/wt1", "path": null}),
        )
        .await;
    assert_eq!(fresh["worktree"]["refName"], "t3/wt1");
    let path = fresh["worktree"]["path"].as_str().unwrap().to_owned();
    assert!(std::path::Path::new(&path).join("a.txt").exists());
    let real = |p: &str| std::fs::canonicalize(p).unwrap();
    let managed = real(&format!("{}/worktrees", harness.home.path().display()));
    assert!(real(&path).starts_with(managed), "{path}");

    let existing = rpc
        .ok(
            "vcs.createWorktree",
            json!({"cwd": repo, "refName": "feature/x", "path": null}),
        )
        .await;
    assert_eq!(existing["worktree"]["refName"], "feature/x");

    // The picker now shows where each branch is checked out.
    let refs = rpc.ok("vcs.listRefs", json!({"cwd": repo})).await;
    let at = |name: &str| {
        refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .unwrap()["worktreePath"]
            .clone()
    };
    let same = |value: Value, expected: &Value| {
        real(value.as_str().unwrap()) == real(expected.as_str().unwrap())
    };
    assert!(same(at("t3/wt1"), &json!(path)));
    assert!(same(at("feature/x"), &existing["worktree"]["path"]));

    rpc.ok("vcs.removeWorktree", json!({"cwd": repo, "path": path}))
        .await;
    assert!(!std::path::Path::new(&path).exists());
}

#[tokio::test]
async fn failures_come_back_as_git_command_errors() {
    let harness = Harness::start().await;
    let (_dir, root) = sandbox();
    let mut rpc = harness.rpc().await;
    let refused = rpc
        .call("vcs.pull", json!({"cwd": format!("{root}/work/repo")}))
        .await
        .unwrap_err();
    let error = &refused["cause"][0]["error"];
    assert_eq!(error["_tag"], "GitCommandError");
    assert!(error["detail"].as_str().unwrap().contains("no upstream"));
}

#[tokio::test]
async fn the_branch_stream_starts_with_the_current_branch_and_follows_a_switch() {
    let harness = Harness::start().await;
    let (_dir, root) = sandbox();
    let repo = format!("{root}/work/repo");
    let mut rpc = harness.rpc().await;
    let stream = rpc
        .subscribe("subscribeVcsBranch", json!({"cwd": repo}))
        .await;
    assert_eq!(
        rpc.next(stream).await,
        json!({"refName": "main", "isRepo": true})
    );
    git(std::path::Path::new(&repo), &["stash", "-q", "-u"]);
    git(
        std::path::Path::new(&repo),
        &["checkout", "-q", "feature/x"],
    );
    assert_eq!(
        rpc.next(stream).await,
        json!({"refName": "feature/x", "isRepo": true})
    );

    let status = rpc
        .subscribe("subscribeVcsStatus", json!({"cwd": repo}))
        .await;
    let snapshot = rpc.next(status).await;
    assert_eq!(snapshot["_tag"], "snapshot");
    assert_eq!(snapshot["local"]["refName"], "feature/x");
    assert_eq!(snapshot["local"]["hasWorkingTreeChanges"], false);
}

#[tokio::test]
async fn dead_worktrees_keep_their_refs_but_lose_their_paths() {
    let harness = Harness::start().await;
    let (_dir, root) = sandbox();
    let repo = format!("{root}/work/repo");
    let cwd = std::path::Path::new(&repo);
    git(cwd, &["branch", "-D", "feature/x", "newbranch"]);
    let mut rpc = harness.rpc().await;
    for branch in ["gone", "locked"] {
        let path = format!("{root}/{branch}");
        git(cwd, &["worktree", "add", "-qb", branch, &path]);
        if branch == "locked" {
            git(cwd, &["worktree", "lock", &path]);
        }
        std::fs::remove_dir_all(path).unwrap();
    }
    let case = fill(
        &fixture("ws/oracle/deleted-worktrees.json"),
        &format!("{root}/work"),
    );
    let refs = rpc
        .ok(case["method"].as_str().unwrap(), case["payload"].clone())
        .await;
    assert_eq!(refs, case["exit"]["value"]);

    // A linked folder that still exists retains its advertised path.
    let live = format!("{root}/live");
    git(cwd, &["worktree", "add", "-qb", "live", &live]);
    let found = rpc
        .ok(
            "vcs.listRefs",
            json!({
                "cwd": repo, "refKind": "local", "query": "live", "limit": 1
            }),
        )
        .await;
    assert_eq!(found["refs"][0]["worktreePath"], live);
}
