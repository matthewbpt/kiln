//! Reverting a thread to an earlier turn, end to end with a scripted provider: the files come
//! back from the hidden ref, later runs are rolled back, the provider resumes at the kept turn,
//! and turn diffs keep working across the gap. Wire shapes are from a real T3 server
//! (`checkpoints_oracle.rs`, `docs/reference/fixtures/ws/oracle/checkpoints.json`).

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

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

fn run_done(p: &Value, ordinal: u64) -> bool {
    p["runs"].as_array().is_some_and(|runs| {
        runs.iter().any(|r| {
            r["ordinal"] == ordinal && r["status"] == "completed" && r["checkpointId"].is_string()
        })
    })
}

async fn send(rpc: &mut Rpc, thread: &str, id: &str, text: &str) {
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "commandId": id, "createdBy": "user",
               "creationSource": "web", "threadId": thread, "messageId": id,
               "text": text, "attachments": [], "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
}

fn rollback(thread: &str, id: &str, checkpoint: &Value, restore_files: Option<bool>) -> Value {
    let mut command = json!({"type": "checkpoint.rollback", "commandId": id, "threadId": thread,
        "scopeId": checkpoint["scopeId"], "checkpointId": checkpoint["id"]});
    if let Some(restore) = restore_files {
        command["restoreFiles"] = json!(restore);
    }
    command
}

fn checkpoint_of(p: &Value, ordinal: u64) -> Value {
    p["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["appRunOrdinal"] == ordinal)
        .unwrap_or_else(|| panic!("no checkpoint for turn {ordinal}"))
        .clone()
}

struct Fixture {
    fake: FakeProvider,
    harness: Harness,
    repo: tempfile::TempDir,
    rpc: Rpc,
    thread: String,
    worktree: std::path::PathBuf,
}

/// A worktree thread that ran two turns, each writing a file of its own.
async fn two_turns() -> (Fixture, Value) {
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
    for name in ["one.txt", "two.txt", "three.txt"] {
        fake.script(move |ctx| {
            std::fs::write(ctx.cwd.join(name), format!("{name}\n")).unwrap();
            reply(ctx, "done")
        });
    }
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "cmd-launch", "projectId": "project-1", "title": "Work",
                   "generateTitle": false,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
                   "initialMessage": {"text": "first", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    projection_when(&mut rpc, &thread, |p| run_done(p, 1)).await;
    send(&mut rpc, &thread, "m2", "second").await;
    let both = projection_when(&mut rpc, &thread, |p| run_done(p, 2)).await;
    let worktree = std::path::PathBuf::from(both["thread"]["worktreePath"].as_str().unwrap());
    (
        Fixture {
            fake,
            harness,
            repo,
            rpc,
            thread,
            worktree,
        },
        both,
    )
}

#[tokio::test]
async fn each_run_records_a_baseline_and_a_checkpoint_chained_to_it() {
    let (f, p) = two_turns().await;
    let ordinals: Vec<_> = p["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["ordinalWithinScope"].clone(), c["appRunOrdinal"].clone()))
        .collect();
    // Run 2's baseline is run 1's own checkpoint: no record of its own.
    assert_eq!(
        ordinals,
        [
            (json!(0), json!(null)),
            (json!(1), json!(1)),
            (json!(2), json!(2))
        ]
    );
    assert_eq!(
        p["checkpoints"][1]["parentCheckpointId"],
        p["checkpoints"][0]["id"]
    );
    assert_eq!(p["checkpoints"][1]["files"][0]["path"], "one.txt");
    assert_eq!(p["checkpoints"][2]["files"][0]["path"], "two.txt");
    // The id format is T3's: `…:name:<ordinal>`.
    assert!(
        p["checkpoints"][1]["id"]
            .as_str()
            .unwrap()
            .ends_with(":name:1")
    );
    drop(f);
}

#[tokio::test]
async fn reverting_to_an_earlier_turn_restores_the_files_and_rolls_later_runs_back() {
    let (mut f, both) = two_turns().await;
    let target = checkpoint_of(&both, 1);
    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            rollback(&f.thread, "rb-1", &target, Some(true)),
        )
        .await;
    let after = projection_when(&mut f.rpc, &f.thread, |p| {
        p["runs"][1]["status"] == "rolled_back"
    })
    .await;

    assert!(f.worktree.join("one.txt").exists());
    assert!(!f.worktree.join("two.txt").exists());
    assert_eq!(after["runs"][0]["status"], "completed");
    assert_eq!(after["thread"]["rollbackRequestId"], "rb-1");
    assert_eq!(after["thread"]["rollbackFailure"], Value::Null);
    let statuses: Vec<_> = after["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["status"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(statuses, ["ready", "ready", "stale"]);
    let provider_thread = &after["providerThreads"][0];
    assert_eq!(provider_thread["lastRunOrdinal"], 1);
    assert_eq!(
        provider_thread["nativeConversationHeadRef"]["nativeId"]
            .as_str()
            .map(|id| id.starts_with("cursor:")),
        Some(true)
    );
    // The rolled-back run's items leave the visible transcript.
    let visible_runs: Vec<_> = after["visibleTurnItems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["item"]["runId"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        visible_runs
            .iter()
            .all(|r| r == after["runs"][0]["id"].as_str().unwrap())
    );

    // The next turn resumes the provider conversation at the kept turn, takes ordinal 3 and
    // gets a baseline of the rewound files.
    send(&mut f.rpc, &f.thread, "m3", "third").await;
    let third = projection_when(&mut f.rpc, &f.thread, |p| run_done(p, 3)).await;
    let opened = f.fake.opened();
    let resumed = opened.last().unwrap();
    assert_eq!(
        resumed.resume_session_at.as_deref(),
        provider_thread["nativeConversationHeadRef"]["nativeId"].as_str()
    );
    let ordinals: Vec<_> = third["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["ordinalWithinScope"].as_u64().unwrap(),
                c["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        ordinals,
        [
            (0, "ready".to_owned()),
            (1, "ready".to_owned()),
            (2, "ready".to_owned()),
            (3, "ready".to_owned())
        ]
    );
    // Turn 3's diff is against the baseline: only its own file, not the discarded turn's.
    let diff = f
        .rpc
        .ok(
            "orchestration.getTurnDiff",
            json!({"threadId": f.thread, "fromTurnCount": 2, "toTurnCount": 3}),
        )
        .await;
    let text = diff["diff"].as_str().unwrap();
    assert!(
        text.contains("three.txt") && !text.contains("two.txt"),
        "{text}"
    );
    // The gap has no diff of its own.
    let gap = f
        .rpc
        .call(
            "orchestration.getTurnDiff",
            json!({"threadId": f.thread, "fromTurnCount": 1, "toTurnCount": 2}),
        )
        .await;
    assert!(gap.is_err());
    let _ = &f.repo;
    let _ = &f.harness;
}

#[tokio::test]
async fn a_conversation_only_rewind_keeps_the_files() {
    let (mut f, both) = two_turns().await;
    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            rollback(&f.thread, "rb-1", &checkpoint_of(&both, 1), Some(false)),
        )
        .await;
    projection_when(&mut f.rpc, &f.thread, |p| {
        p["runs"][1]["status"] == "rolled_back"
    })
    .await;
    assert!(f.worktree.join("two.txt").exists());
    let _ = (&f.repo, &f.harness);
}

#[tokio::test]
async fn rewinding_to_the_thread_start_starts_a_fresh_provider_session() {
    let (mut f, both) = two_turns().await;
    let baseline = both["checkpoints"][0].clone();
    assert_eq!(baseline["appRunOrdinal"], Value::Null);
    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            rollback(&f.thread, "rb-0", &baseline, Some(true)),
        )
        .await;
    let after = projection_when(&mut f.rpc, &f.thread, |p| {
        p["runs"][0]["status"] == "rolled_back" && p["runs"][1]["status"] == "rolled_back"
    })
    .await;
    assert!(!f.worktree.join("one.txt").exists());
    assert_eq!(after["providerThreads"][0]["lastRunOrdinal"], Value::Null);
    assert_eq!(after["providerThreads"][0]["nativeThreadRef"], Value::Null);
    send(&mut f.rpc, &f.thread, "m3", "again").await;
    projection_when(&mut f.rpc, &f.thread, |p| run_done(p, 3)).await;
    let opened = f.fake.opened();
    assert!(opened.last().unwrap().resume_session_at.is_none());
    let _ = (&f.repo, &f.harness);
}

#[tokio::test]
async fn a_rollback_the_server_refuses_answers_with_t3s_message() {
    let (mut f, both) = two_turns().await;
    let unknown = f
        .rpc
        .call(
            "orchestration.dispatchCommand",
            rollback(
                &f.thread,
                "rb-bad",
                &json!({"id": "checkpoint:nope", "scopeId": both["checkpoints"][1]["scopeId"]}),
                Some(true),
            ),
        )
        .await
        .unwrap_err();
    let error = &unknown["cause"][0]["error"];
    assert_eq!(error["_tag"], "OrchestrationV2DispatchCommandError");
    assert_eq!(
        error["message"],
        "Checkpoint checkpoint:nope was not found."
    );
    let _ = (&f.repo, &f.harness);
}

#[tokio::test]
async fn turn_diff_errors_carry_t3s_tag_message_and_cause() {
    let (mut f, _) = two_turns().await;
    let beyond = f
        .rpc
        .call(
            "orchestration.getTurnDiff",
            json!({"threadId": f.thread, "fromTurnCount": 2, "toTurnCount": 9}),
        )
        .await
        .unwrap_err();
    let error = &beyond["cause"][0]["error"];
    assert_eq!(error["_tag"], "OrchestrationGetTurnDiffError");
    assert_eq!(error["message"], "Failed to load turn diff");
    assert_eq!(
        error["cause"]["name"],
        "CheckpointTurnRangeUnavailableError"
    );
    assert!(
        error["cause"]["message"].as_str().unwrap().ends_with(
            "turn 9: Turn diff range exceeds current turn count: requested 9, current 2."
        ),
        "{error}"
    );
    let full = f
        .rpc
        .call(
            "orchestration.getFullThreadDiff",
            json!({"threadId": f.thread, "toTurnCount": 9}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        full["cause"][0]["error"]["_tag"],
        "OrchestrationGetFullThreadDiffError"
    );
    assert_eq!(
        full["cause"][0]["error"]["message"],
        "Failed to load full thread diff"
    );
    let _ = (&f.repo, &f.harness);
}
