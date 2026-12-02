//! Captures what a REAL T3 server does with checkpoints: two Claude turns that each write a file,
//! `getTurnDiff` / `getFullThreadDiff`, a `checkpoint.rollback` to the first turn, and the
//! projection before and after. Ignored by default: it needs `~/.t3/bin/t3`, the `claude` CLI, a
//! login and network (a few cents of Haiku).
//!
//! `cargo test -p kiln-server --test checkpoints_oracle -- --ignored --nocapture`
//!
//! Prints `label: json` lines; the interesting ones are copied to
//! `docs/reference/fixtures/ws/oracle/checkpoints.json`.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::init_repo;
use support::oracle::{Oracle, t3_cli};

async fn projection(rpc: &mut support::Rpc, thread: &str) -> Value {
    rpc.ok(
        "orchestration.getThreadProjection",
        json!({"threadId": thread}),
    )
    .await
}

async fn wait_for_runs(rpc: &mut support::Rpc, thread: &str, ordinal: u64) -> Value {
    for _ in 0..240 {
        let p = projection(rpc, thread).await;
        let done = p["runs"].as_array().is_some_and(|runs| {
            runs.iter().any(|r| {
                r["ordinal"] == ordinal
                    && r["status"] == "completed"
                    && r["checkpointId"].is_string()
            })
        });
        if done {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("run {ordinal} never completed");
}

#[tokio::test]
#[ignore = "needs the local t3 install, the claude CLI and network"]
async fn capture_checkpoint_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let repo = init_repo();
    let root = repo.path().canonicalize().unwrap().display().to_string();
    let show = |label: &str, value: &Value| println!("{label}: {value}");

    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Live", "workspaceRoot": root}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Live", "generateTitle": false,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "worktree", "baseRef": "main", "startFromOrigin": false},
                   "initialMessage": {"text": "Create a file named one.txt containing exactly: one. Then reply done.", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    show("launch", &launched);
    let first = wait_for_runs(&mut rpc, &thread, 1).await;
    show("after-turn-1", &first);

    let second = rpc
        .call(
            "orchestration.dispatchCommand",
            json!({"type": "message.dispatch", "commandId": "m2", "createdBy": "user",
                   "creationSource": "web", "threadId": thread, "messageId": "msg-2",
                   "text": "Create a file named two.txt containing exactly: two. Then reply done.",
                   "attachments": [], "dispatchMode": {"type": "start_immediately"}}),
        )
        .await;
    show("dispatch-2", &json!(second));
    let both = wait_for_runs(&mut rpc, &thread, 2).await;
    show("after-turn-2", &both);

    for (label, method, payload) in [
        (
            "turn-diff-1",
            "orchestration.getTurnDiff",
            json!({"threadId": thread, "fromTurnCount": 0, "toTurnCount": 1}),
        ),
        (
            "turn-diff-2",
            "orchestration.getTurnDiff",
            json!({"threadId": thread, "fromTurnCount": 1, "toTurnCount": 2}),
        ),
        (
            "full-diff",
            "orchestration.getFullThreadDiff",
            json!({"threadId": thread, "toTurnCount": 2}),
        ),
        (
            "turn-diff-beyond",
            "orchestration.getTurnDiff",
            json!({"threadId": thread, "fromTurnCount": 2, "toTurnCount": 9}),
        ),
    ] {
        let result = rpc.call(method, payload).await;
        show(label, &json!(result));
    }

    let checkpoint = both["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["appRunOrdinal"] == 1)
        .expect("turn 1 checkpoint")
        .clone();
    let rollback = |restore: Value, id: &str, checkpoint: &Value| {
        let mut command = json!({"type": "checkpoint.rollback", "commandId": id, "threadId": thread,
            "scopeId": checkpoint["scopeId"], "checkpointId": checkpoint["id"]});
        if !restore.is_null() {
            command["restoreFiles"] = restore;
        }
        command
    };
    // A rejected rollback: the checkpoint id does not exist.
    let bad = rpc
        .call(
            "orchestration.dispatchCommand",
            rollback(
                json!(true),
                "rb-bad",
                &json!({"id": "checkpoint:nope", "scopeId": checkpoint["scopeId"]}),
            ),
        )
        .await;
    show("rollback-unknown-checkpoint", &json!(bad));
    let result = rpc
        .call(
            "orchestration.dispatchCommand",
            rollback(json!(true), "rb-1", &checkpoint),
        )
        .await;
    show("rollback", &json!(result));
    for _ in 0..120 {
        let p = projection(&mut rpc, &thread).await;
        if p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ordinal"] == 2 && r["status"] == "rolled_back")
            || p["thread"]["rollbackFailure"].is_object()
        {
            show("after-rollback", &p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let worktree = projection(&mut rpc, &thread).await["thread"]["worktreePath"]
        .as_str()
        .map(std::path::PathBuf::from);
    show("worktree", &json!(worktree));
    if let Some(worktree) = &worktree {
        show(
            "workspace-after-rollback",
            &json!({
                "one.txt": worktree.join("one.txt").exists(),
                "two.txt": worktree.join("two.txt").exists(),
            }),
        );
    }
    // A third turn after the rewind, then the diffs the app would ask for.
    let third = rpc
        .call(
            "orchestration.dispatchCommand",
            json!({"type": "message.dispatch", "commandId": "m3", "createdBy": "user",
                   "creationSource": "web", "threadId": thread, "messageId": "msg-3",
                   "text": "Create a file named three.txt containing exactly: three. Then reply done.",
                   "attachments": [], "dispatchMode": {"type": "start_immediately"}}),
        )
        .await;
    show("dispatch-3", &json!(third));
    let after = wait_for_runs(&mut rpc, &thread, 3).await;
    show("after-turn-3", &after);
    for (label, payload, full) in [
        (
            "turn-diff-3-from-2",
            json!({"threadId": thread, "fromTurnCount": 2, "toTurnCount": 3}),
            false,
        ),
        (
            "turn-diff-3-from-1",
            json!({"threadId": thread, "fromTurnCount": 1, "toTurnCount": 3}),
            false,
        ),
        (
            "turn-diff-2-after-rollback",
            json!({"threadId": thread, "fromTurnCount": 1, "toTurnCount": 2}),
            false,
        ),
        (
            "full-diff-3",
            json!({"threadId": thread, "toTurnCount": 3}),
            true,
        ),
    ] {
        let method = if full {
            "orchestration.getFullThreadDiff"
        } else {
            "orchestration.getTurnDiff"
        };
        let result = rpc.call(method, payload).await;
        show(label, &json!(result));
    }
    let shell = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    show("visible-items-after-rollback", &shell["visibleTurnItems"]);
}
