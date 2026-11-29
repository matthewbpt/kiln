//! Opt-in smoke test against the real `agy` (signed in, makes one small model call):
//! `cargo test -p t3-providers --test antigravity_live -- --ignored --nocapture`

mod support;

use std::time::Duration;

use support::{collect_turn, describe_all, policy, session_input, turn};
use t3_providers::antigravity::AntigravityDriver;
use t3_providers::events::{ProviderEvent, TurnItemKind, TurnStatus};
use t3_providers::models::ModelSelection;
use t3_providers::provider::{InstanceConfig, NativeThread, ProviderDriver, RuntimeMode};

#[tokio::test]
#[ignore = "spawns the real agy and makes a model call"]
async fn live_antigravity_completes_a_trivial_turn() {
    let cwd = std::fs::canonicalize({
        let cwd = std::env::temp_dir().join(format!("t3r-agy-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        cwd
    })
    .unwrap();
    let instance = AntigravityDriver
        .create(InstanceConfig {
            instance_id: "agy-live".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let models = instance.list_models(cwd.clone()).await.unwrap();
    println!(
        "probe models: {:?}",
        models.iter().map(|m| &m.slug).collect::<Vec<_>>()
    );
    assert!(!models.is_empty());

    let mut input = session_input(
        NativeThread::start_new(),
        policy(RuntimeMode::ApprovalRequired),
    );
    input.cwd = cwd.clone();
    input.model_selection = ModelSelection::new("gemini-3.8-flash-low");
    let (session, mut events) = instance.adapter().open_session(input).await.unwrap();
    println!("native session: {}", session.native_thread_id());
    session
        .start_turn(turn("live-1", "msg-1", "Reply with exactly: t3r live ok"))
        .await
        .unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(120), collect_turn(&mut events))
        .await
        .expect("turn finished in time");
    for line in describe_all(&seen) {
        println!("{line}");
    }
    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!("no terminal");
    };
    assert_eq!(terminal.status, TurnStatus::Completed, "{terminal:?}");
    let reply: String = seen
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                TurnItemKind::AssistantMessage {
                    text,
                    streaming: false,
                } => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(reply.contains("t3r live ok"), "reply: {reply}");
    let native_id = session.native_thread_id().to_string();
    session.close().await;

    // A new process resumes the same native session (`session/resume`, no history replay).
    let mut input = session_input(
        NativeThread::Resume(native_id.clone()),
        policy(RuntimeMode::ApprovalRequired),
    );
    input.cwd = cwd.clone();
    input.model_selection = ModelSelection::new("gemini-3.8-flash-low");
    let (session, mut events) = instance.adapter().open_session(input).await.unwrap();
    assert_eq!(session.native_thread_id(), native_id);
    session
        .start_turn(turn("live-2", "msg-2", "Reply with exactly: t3r resume ok"))
        .await
        .unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(120), collect_turn(&mut events))
        .await
        .expect("resumed turn finished in time");
    for line in describe_all(&seen) {
        println!("{line}");
    }
    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!("no terminal");
    };
    assert_eq!(terminal.status, TurnStatus::Completed, "{terminal:?}");
    session.close().await;
    let _ = std::fs::remove_dir_all(&cwd);
}
