//! The Codex adapter driven through T3's recorded `codex app-server` transcripts.

mod support;

use serde_json::json;
use support::codex;
use support::{WORKSPACE, collect_turn, describe_all, turn};
use t3_providers::provider::RuntimeMode;

#[tokio::test]
async fn simple_turn_streams_the_reply_and_completes() {
    let replay = codex::replay("simple");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    let prompt = &replay.prompts()[0];
    assert_eq!(
        Some(session.native_thread_id().to_string()),
        replay.native_thread_id()
    );

    session
        .start_turn(turn("turn-1", "msg-1", prompt))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    assert_eq!(
        describe_all(&seen),
        [
            "session starting",
            "session ready",
            "turn turn-1 running",
            &format!("item user_message user:msg-1 completed: {prompt}"),
            "item assistant_message msg_08fda0295ef7a774016ab5bd70c40887d080d27158f71dce50 completed: fixture simple ok",
            "terminal turn-1 completed",
        ]
    );
    // The handshake, per-thread config and first turn, as T3 sends them.
    let written = replay.script.outbound_frames();
    let methods: Vec<_> = written
        .iter()
        .map(|f| f["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "config/read",
            "thread/start",
            "thread/name/set",
            "config/read",
            "turn/start"
        ]
    );
    assert_eq!(
        written[3]["params"],
        json!({
            "cwd": WORKSPACE,
            "model": "gpt-6-luna",
            "config": {
                "tools.update_plan.enabled": true,
                "mcp_optional_startup_grace_ms": 10000,
                "features.concurrent_reasoning_summaries": true,
                "shell_environment_policy.set.T3CODE_THREAD_ID": "thread-1",
            }
        })
    );
    // Full access: granular approvals, no sandbox.
    assert_eq!(
        written[6]["params"]["sandboxPolicy"],
        json!({"type": "dangerFullAccess"})
    );
    assert_eq!(written[6]["params"]["approvalsReviewer"], "user");
    session.close().await;
}
