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
    let harness = Harness::start_fake_in_with(tempfile::tempdir().unwrap(), &fake, |options| {
        options.effect_workers = 1;
    })
    .await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    for name in ["one.txt", "two.txt"] {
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

/// The files come back after the command was answered.
#[tokio::test]
async fn a_rollback_that_restores_files_is_work_until_they_are_back() {
    use kiln_server::control::{self, Reply, Request, Work};
    let (mut f, both) = two_turns().await;
    let gate = tempfile::tempdir().unwrap();
    // Git runs this for each file that it writes.
    let slow = format!(
        "touch '{0}/reached'; until [ -e '{0}/go' ]; do sleep 0.02; done; cat",
        gate.path().display()
    );
    let configured = std::process::Command::new("git")
        .args(["config", "filter.slow.smudge", &slow])
        .current_dir(f.repo.path())
        .status();
    assert!(configured.unwrap().success());
    let attributes = f.repo.path().join(".git/info/attributes");
    std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
    std::fs::write(attributes, "* filter=slow\n").unwrap();
    std::fs::write(f.worktree.join("one.txt"), "changed\n").unwrap();
    let work = async || match control::request(f.harness.home.path(), &Request::Work).await {
        Ok(Reply::Work(work)) => work,
        other => panic!("{other:?}"),
    };
    assert_eq!(work().await, Work::default());

    let command = rollback(&f.thread, "back", &checkpoint_of(&both, 1), None);
    f.rpc.ok("orchestration.dispatchCommand", command).await;
    let reached = async {
        while !gate.path().join("reached").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let reached = tokio::time::timeout(Duration::from_secs(20), reached).await;
    reached.expect("the files are being restored");
    let restoring = Work {
        git_actions: 1,
        ..Work::default()
    };
    assert_eq!(work().await, restoring);

    std::fs::write(gate.path().join("go"), "").unwrap();
    let over = async {
        while !work().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let over = tokio::time::timeout(Duration::from_secs(20), over).await;
    over.expect("the rollback ends");
    let one = std::fs::read_to_string(f.worktree.join("one.txt")).unwrap();
    assert_eq!(one, "one.txt\n");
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
    f.fake.script(|ctx| {
        std::fs::write(ctx.cwd.join("three.txt"), "three.txt\n").unwrap();
        reply(ctx, "done")
    });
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
    launch_in(&mut f.rpc, "launch-shared", &f.worktree).await;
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

#[tokio::test]
async fn an_archived_thread_using_a_symlink_blocks_restore_until_deleted() {
    let (mut f, both) = two_turns().await;
    let alias = f.repo.path().join("shared-alias");
    std::os::unix::fs::symlink(&f.worktree, &alias).unwrap();
    let other = launch_in(&mut f.rpc, "launch-shared", &alias).await;
    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.archive", "commandId": "archive-shared", "threadId": other
            }),
        )
        .await;

    let target = checkpoint_of(&both, 1);
    let refused = f
        .rpc
        .call(
            "orchestration.dispatchCommand",
            rollback(&f.thread, "rb-shared", &target, None),
        )
        .await
        .unwrap_err();
    let error = &refused["cause"][0]["error"];
    assert_eq!(error["_tag"], "OrchestrationV2DispatchCommandError");
    assert_eq!(
        error["message"],
        "File restore requires an isolated worktree. This workspace may contain changes from another thread or a side chat. Rewind the conversation without restoring files instead, or delete side chats you no longer need."
    );
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("two.txt")).unwrap(),
        "two.txt\n"
    );

    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.delete", "commandId": "delete-shared", "threadId": other
            }),
        )
        .await;
    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            rollback(&f.thread, "rb-isolated", &target, Some(true)),
        )
        .await;
    projection_when(&mut f.rpc, &f.thread, |p| {
        p["runs"][1]["status"] == "rolled_back"
    })
    .await;
    assert!(!f.worktree.join("two.txt").exists());
}

#[tokio::test]
async fn a_side_chat_without_tool_activity_blocks_restore_while_waiting_but_not_when_idle() {
    let (mut f, both) = two_turns().await;
    // Load the kind of existing side chat T3 writes. Kiln does not implement thread.fork.
    let mut side_chat: Value = both["thread"].clone();
    side_chat["id"] = json!("side-chat");
    side_chat["activeProviderThreadId"] = Value::Null;
    side_chat["lineage"]["parentThreadId"] = json!(f.thread);
    side_chat["lineage"]["relationshipToParent"] = json!("fork");
    side_chat["lineage"]["sideChat"] = json!(true);
    let event = serde_json::from_value(json!({
        "id": "seed-side-chat", "threadId": "side-chat",
        "occurredAt": side_chat["createdAt"], "type": "thread.created", "payload": side_chat
    }))
    .unwrap();
    f.harness
        .server
        .orchestrator()
        .store()
        .commit(kiln_store::Commit {
            events: vec![kiln_store::NewEvent::Thread(event)],
            ..Default::default()
        })
        .unwrap();

    f.fake
        .script(|ctx| approval_then_reply(ctx, "side-chat-approval", "done"));
    send(&mut f.rpc, "side-chat", "side-chat-turn", "ask first").await;
    let side = projection_when(&mut f.rpc, "side-chat", |p| {
        p["runtimeRequests"][0]["status"] == "pending"
    })
    .await;
    // Kiln keeps the run running during approval. A T3 record can carry waiting instead.
    let mut run = side["runs"][0].clone();
    run["status"] = json!("waiting");
    let event = serde_json::from_value(json!({
        "id": "seed-waiting-side-chat-run", "threadId": "side-chat", "runId": run["id"],
        "occurredAt": side["updatedAt"], "type": "run.updated", "payload": run
    }))
    .unwrap();
    f.harness
        .server
        .orchestrator()
        .store()
        .commit(kiln_store::Commit {
            events: vec![kiln_store::NewEvent::Thread(event)],
            ..Default::default()
        })
        .unwrap();

    let refused = f
        .rpc
        .call(
            "orchestration.dispatchCommand",
            rollback(
                &f.thread,
                "rb-waiting-side-chat",
                &checkpoint_of(&both, 1),
                Some(true),
            ),
        )
        .await
        .unwrap_err();
    assert!(
        refused["cause"][0]["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("File restore requires an isolated worktree.")
    );
    assert!(f.worktree.join("two.txt").exists());
    f.rpc.ok("orchestration.dispatchCommand", json!({
        "type": "runtime-request.respond", "commandId": "decline-side-chat", "threadId": "side-chat",
        "requestId": "side-chat-approval", "decision": "decline"
    })).await;
    projection_when(&mut f.rpc, "side-chat", |p| run_done(p, 1)).await;

    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            rollback(
                &f.thread,
                "rb-side-chat",
                &checkpoint_of(&both, 1),
                Some(true),
            ),
        )
        .await;
    projection_when(&mut f.rpc, &f.thread, |p| {
        p["runs"][1]["status"] == "rolled_back"
    })
    .await;
    assert!(!f.worktree.join("two.txt").exists());
}

#[tokio::test]
async fn a_completed_local_subagent_allows_its_parent_to_restore_files() {
    let (mut f, both) = two_turns().await;
    f.fake
        .script(|ctx| hold_at(ctx, "parent-turn", "parent done"));
    send(&mut f.rpc, &f.thread, "m3", "delegate").await;
    let active = projection_when(&mut f.rpc, &f.thread, |p| {
        p["runs"][2]["status"] == "running"
    })
    .await;
    f.rpc.ok("orchestration.dispatchCommand", json!({
        "type": "delegated_task.request", "commandId": "delegate", "createdBy": "agent",
        "creationSource": "mcp", "parentThreadId": f.thread, "parentRunId": active["runs"][2]["id"],
        "parentNodeId": active["runs"][2]["rootNodeId"], "task": "Read the worktree",
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default"
    })).await;
    let parent = projection_when(&mut f.rpc, &f.thread, |p| {
        p["subagents"][0]["status"] == "completed"
    })
    .await;
    let child = parent["subagents"][0]["childThreadId"].as_str().unwrap();
    let child = projection_when(&mut f.rpc, child, |p| run_done(p, 1)).await;
    assert_eq!(
        child["thread"]["worktreePath"],
        both["thread"]["worktreePath"]
    );
    f.fake.release("parent-turn");
    projection_when(&mut f.rpc, &f.thread, |p| run_done(p, 3)).await;

    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            rollback(
                &f.thread,
                "rb-subagent",
                &checkpoint_of(&both, 1),
                Some(true),
            ),
        )
        .await;
    projection_when(&mut f.rpc, &f.thread, |p| {
        p["runs"][1]["status"] == "rolled_back"
    })
    .await;
    assert!(!f.worktree.join("two.txt").exists());
}

async fn launch_in(rpc: &mut Rpc, id: &str, path: &std::path::Path) -> String {
    rpc.ok(
        "orchestration.launchThread",
        json!({
            "commandId": id, "projectId": "project-1", "title": "Another thread",
            "generateTitle": false,
            "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "existing_worktree", "worktreePath": path}
        }),
    )
    .await["threadId"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_checks_again_if_a_thread_starts_sharing_the_checkout_after_admission() {
    let (mut f, both) = two_turns().await;
    let unrelated = init_repo();
    let blocker = launch_in(&mut f.rpc, "launch-blocker", unrelated.path()).await;

    // Hold the only effect worker inside a provider call until the new thread exists.
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let gate = std::sync::Mutex::new(Some((entered, held)));
    f.fake.script(move |ctx| {
        let (entered, held) = gate.lock().unwrap().take().unwrap();
        entered.send(()).unwrap();
        let _ = held.recv_timeout(Duration::from_secs(10));
        reply(ctx, "done")
    });
    send(&mut f.rpc, &blocker, "hold-worker", "hold the worker").await;
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();

    let target = checkpoint_of(&both, 1);
    f.rpc
        .ok(
            "orchestration.dispatchCommand",
            rollback(&f.thread, "rb-race", &target, Some(true)),
        )
        .await;
    let subdir = f.worktree.join("nested");
    std::fs::create_dir(&subdir).unwrap();
    std::fs::write(subdir.join("untracked.txt"), "another thread's work").unwrap();
    launch_in(&mut f.rpc, "launch-shared", &subdir).await;
    release.send(()).unwrap();

    let after = projection_when(&mut f.rpc, &f.thread, |p| {
        p["thread"]["rollbackFailure"].is_object() || p["runs"][1]["status"] == "rolled_back"
    })
    .await;
    assert_eq!(after["thread"]["rollbackFailure"]["requestId"], "rb-race");
    assert!(
        after["thread"]["rollbackFailure"]["message"]
            .as_str()
            .unwrap()
            .starts_with("File restore requires an isolated worktree.")
    );
    assert_eq!(after["runs"][1]["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(subdir.join("untracked.txt")).unwrap(),
        "another thread's work"
    );
    assert!(f.worktree.join("two.txt").exists());
}

#[tokio::test]
async fn another_threads_checkpoint_scope_can_block_restore() {
    let (mut f, both) = two_turns().await;
    let unrelated = init_repo();
    let other = launch_in(&mut f.rpc, "launch-unrelated", unrelated.path()).await;

    // The thread's current workspace is elsewhere, but a prior scope still names this checkout.
    let mut scope = both["checkpointScopes"][0].clone();
    scope["id"] = json!("historical-scope");
    scope["threadId"] = json!(other);
    let event = serde_json::from_value(json!({
        "id": "seed-historical-scope", "threadId": other,
        "occurredAt": scope["createdAt"], "type": "checkpoint-scope.created", "payload": scope
    }))
    .unwrap();
    f.harness
        .server
        .orchestrator()
        .store()
        .commit(kiln_store::Commit {
            events: vec![kiln_store::NewEvent::Thread(event)],
            ..Default::default()
        })
        .unwrap();

    let refused = f
        .rpc
        .call(
            "orchestration.dispatchCommand",
            rollback(&f.thread, "rb-scope", &checkpoint_of(&both, 1), Some(true)),
        )
        .await
        .unwrap_err();
    assert!(
        refused["cause"][0]["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("File restore requires an isolated worktree.")
    );
    assert!(f.worktree.join("two.txt").exists());
}
