//! Opt-in smoke test against the real `codex` CLI (makes one small model call with the
//! user's Codex login): `cargo test -p kiln-providers --test codex_live -- --ignored --nocapture`

mod support;

use std::time::Duration;

use kiln_providers::codex::CodexDriver;
use kiln_providers::events::{ProviderEvent, TurnItemKind, TurnStatus};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{InstanceConfig, NativeThread, ProviderDriver, RuntimeMode};
use support::{collect_turn, describe_all, policy, session_input, turn};

#[tokio::test]
#[ignore = "spawns the real codex CLI and makes a model call"]
async fn live_codex_completes_a_trivial_turn() {
    let cwd = std::env::temp_dir().join(format!("kiln-codex-live-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let instance = CodexDriver
        .create(InstanceConfig {
            instance_id: "codex-live".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let models = instance.list_models(cwd.clone()).await.unwrap();
    println!(
        "models: {:?}",
        models.iter().map(|m| &m.slug).collect::<Vec<_>>()
    );
    assert!(!models.is_empty());
    let model = models
        .iter()
        .find(|m| m.is_default == Some(true))
        .unwrap_or(&models[0]);

    let mut input = session_input(
        NativeThread::start_new(),
        policy(RuntimeMode::ApprovalRequired),
    );
    input.cwd = cwd.clone();
    input.model_selection = ModelSelection::new(model.slug.clone());
    input.append_system_prompt = None;
    let (session, mut events) = instance.adapter().open_session(input).await.unwrap();
    println!("native thread: {}", session.native_thread_id());
    session
        .start_turn(turn("live-1", "msg-1", "Reply with exactly: kiln live ok"))
        .await
        .unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(180), collect_turn(&mut events))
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
    assert!(reply.contains("kiln live ok"), "reply: {reply}");
    session.close().await;
    let _ = std::fs::remove_dir_all(&cwd);
}
