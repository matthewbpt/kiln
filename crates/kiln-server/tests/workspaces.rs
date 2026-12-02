//! Workspaces: launching into a fresh git worktree, and checkpoints and diffs of what a turn
//! changed.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

fn launch(project: &str, strategy: Value) -> Value {
    json!({
        "commandId": "cmd-launch", "projectId": project, "title": "Work", "generateTitle": false,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": strategy,
        "initialMessage": {"text": "add a file", "attachments": []},
    })
}

async fn projection_when(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&projection) {
            return projection;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state");
}

#[tokio::test]
async fn a_turn_in_a_new_worktree_changes_files_there_and_lands_a_checkpoint_with_a_diff() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| {
        std::fs::write(ctx.cwd.join("new.txt"), "one\ntwo\n").unwrap();
        reply(ctx, "added")
    });
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch("project-1", json!({"type": "worktree", "baseRef": "main"})),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    // The thread exists at once with its run preparing; the worktree follows.
    assert_eq!(launched["projection"]["runs"][0]["status"], "preparing");
    assert!(
        launched["projection"]["thread"]["branch"]
            .as_str()
            .unwrap()
            .starts_with("kiln/")
    );
    let bound = projection_when(&mut rpc, &thread, |p| {
        p["thread"]["worktreePath"].is_string()
    })
    .await;
    let worktree = bound["thread"]["worktreePath"].as_str().unwrap().to_owned();
    assert!(std::path::Path::new(&worktree).join("README.md").exists());
    assert_ne!(std::path::Path::new(&worktree), repo.path());

    let done = projection_when(&mut rpc, &thread, |p| {
        p["runs"][0]["checkpointId"].is_string()
    })
    .await;
    // The agent worked in the worktree, not in the project checkout.
    assert_eq!(fake.opened()[0].cwd, std::path::PathBuf::from(&worktree));
    assert!(std::path::Path::new(&worktree).join("new.txt").exists());
    assert!(!repo.path().join("new.txt").exists());

    // The baseline before the run (ordinal 0), then the run's own checkpoint.
    assert_eq!(done["checkpoints"][0]["ordinalWithinScope"], 0);
    assert_eq!(done["checkpoints"][0]["appRunOrdinal"], Value::Null);
    assert_eq!(done["checkpoints"][0]["status"], "ready");
    let checkpoint = &done["checkpoints"][1];
    assert_eq!(checkpoint["status"], "ready");
    assert_eq!(
        checkpoint["parentCheckpointId"],
        done["checkpoints"][0]["id"]
    );
    assert_eq!(checkpoint["files"][0]["path"], "new.txt");
    assert_eq!(checkpoint["files"][0]["additions"], 2);

    let diff = rpc
        .ok(
            "orchestration.getTurnDiff",
            json!({"threadId": thread, "fromTurnCount": 0, "toTurnCount": 1}),
        )
        .await;
    assert!(diff["diff"].as_str().unwrap().contains("+two"), "{diff}");
    let full = rpc
        .ok(
            "orchestration.getFullThreadDiff",
            json!({"threadId": thread, "toTurnCount": 1}),
        )
        .await;
    assert_eq!(full["diff"], diff["diff"]);
}

#[tokio::test]
async fn a_checkpoint_lands_even_when_the_workspace_is_not_a_git_repository() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let plain = tempfile::tempdir().unwrap();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Plain", "workspaceRoot": plain.path().display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch("project-1", json!({"type": "root"})),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let done = projection_when(&mut rpc, &thread, |p| {
        p["runs"][0]["checkpointId"].is_string()
    })
    .await;
    // As T3 records them for a folder that is not a repository.
    assert_eq!(done["checkpoints"][0]["status"], "missing");
    assert_eq!(done["checkpoints"][1]["status"], "missing");
    assert_eq!(done["runs"][0]["status"], "completed");
}

#[tokio::test]
async fn launching_with_a_missing_workspace_or_project_fails_with_a_typed_error() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let error = rpc
        .call(
            "orchestration.launchThread",
            launch("nope", json!({"type": "root"})),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error["cause"][0]["error"]["_tag"],
        "OrchestrationV2ThreadLaunchError"
    );
    let error = rpc
        .call(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p", "projectId": "x",
                   "title": "X", "workspaceRoot": "/definitely/not/a/dir"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error["cause"][0]["error"]["_tag"], "ProjectMutationError");
}
