//! Captures the `git.runStackedAction` frames of a REAL T3 server (ignored by default; needs
//! `~/.t3/bin/t3`). The repository has a local bare `origin`: nothing here reaches a network, and
//! the pull-request step fails before it could open anything.
//!
//! `cargo test -p kiln-server --test git_actions_oracle -- --ignored --nocapture`
//!
//! Prints one JSON line per frame, for pasting into `docs/reference/fixtures/ws/oracle/git-actions.json`.

mod support;

use serde_json::{Value, json};
use std::path::Path;
use support::oracle::{Oracle, t3_cli};

fn git(cwd: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_git_action_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let remote = root.join("remote.git");
    let repo = root.join("work/repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare", "-b", "main"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@e.c"]);
    git(&repo, &["config", "user.name", "T"]);
    std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    let cwd = repo.display().to_string();
    let show = |label: &str, value: &Value| println!("{label}: {value}");

    let run = async |rpc: &mut support::rpc::Rpc, label: &str, input: Value| {
        let stream = rpc.subscribe("git.runStackedAction", input).await;
        let (items, exit) = rpc.finish(stream).await;
        for item in items {
            show(label, &item);
        }
        show(&format!("{label} EXIT"), &exit);
    };

    show(
        "status-clean",
        &json!(rpc.call("vcs.refreshStatus", json!({"cwd": cwd})).await),
    );
    // Nothing to commit.
    run(
        &mut rpc,
        "commit-clean",
        json!({"actionId": "a1", "cwd": cwd, "action": "commit", "commitMessage": "nothing"}),
    )
    .await;
    // Commit on a new feature branch with a given message.
    std::fs::write(repo.join("b.txt"), "b\n").unwrap();
    run(
        &mut rpc,
        "commit-feature",
        json!({"actionId": "a2", "cwd": cwd, "action": "commit",
               "commitMessage": "Add b\n\nA body line.", "featureBranch": true}),
    )
    .await;
    show(
        "status-after-commit",
        &json!(rpc.call("vcs.refreshStatus", json!({"cwd": cwd})).await),
    );
    // Push (no upstream yet).
    run(
        &mut rpc,
        "push-new",
        json!({"actionId": "a3", "cwd": cwd, "action": "push"}),
    )
    .await;
    run(
        &mut rpc,
        "push-again",
        json!({"actionId": "a4", "cwd": cwd, "action": "push"}),
    )
    .await;
    // Commit and push with specific files.
    std::fs::write(repo.join("c.txt"), "c\n").unwrap();
    std::fs::write(repo.join("d.txt"), "d\n").unwrap();
    run(
        &mut rpc,
        "commit-push-files",
        json!({"actionId": "a5", "cwd": cwd, "action": "commit_push",
               "commitMessage": "Add c", "filePaths": ["c.txt"]}),
    )
    .await;
    show(
        "status-final",
        &json!(rpc.call("vcs.refreshStatus", json!({"cwd": cwd})).await),
    );
    // A pull request: the origin is a local path, so the host cannot be found.
    run(
        &mut rpc,
        "create-pr",
        json!({"actionId": "a6", "cwd": cwd, "action": "create_pr"}),
    )
    .await;
    // Push from the default branch is allowed by the server (the UI asks first).
    git(&repo, &["checkout", "-q", "main"]);
    run(
        &mut rpc,
        "push-main-up-to-date",
        json!({"actionId": "a7", "cwd": cwd, "action": "push"}),
    )
    .await;
    // Detached head.
    git(&repo, &["checkout", "-q", "--detach"]);
    run(
        &mut rpc,
        "push-detached",
        json!({"actionId": "a8", "cwd": cwd, "action": "push"}),
    )
    .await;
    // featureBranch with a non-commit action.
    run(
        &mut rpc,
        "feature-branch-push",
        json!({"actionId": "a9", "cwd": cwd, "action": "push", "featureBranch": true}),
    )
    .await;
}
