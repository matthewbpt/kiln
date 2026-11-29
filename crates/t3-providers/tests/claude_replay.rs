//! The Claude adapter driven through T3's recorded transcripts (replay transport).

mod support;

use serde_json::json;
use support::*;
use t3_providers::provider::RuntimeMode;

#[tokio::test]
async fn simple_turn_streams_the_reply_and_completes() {
    let replay = replay("simple");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompt = &replay.prompts()[0];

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
            "item assistant_message msg_01CM449j71BXKjsRZZpW2z64:text:0 completed: fixture simple ok",
            "terminal turn-1 completed",
        ]
    );
    let written = replay.script.outbound_frames();
    assert_eq!(written[0]["type"], "control_request");
    assert_eq!(
        written[0]["request"],
        json!({"subtype": "initialize", "appendSystemPrompt": "T3 runtime instructions", "promptSuggestions": false})
    );
    assert_eq!(
        written[1]["message"],
        json!({"role": "user", "content": prompt})
    );
    assert_eq!(written.len(), 2);
    session.close().await;
}
