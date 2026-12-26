//! Opt-in smoke test against the real `codex` CLI (makes one small model call with the
//! user's Codex login): `cargo test -p kiln-providers --test codex_live -- --ignored --nocapture`

mod support;

use std::time::Duration;

use kiln_providers::codex::CodexDriver;
use kiln_providers::events::{ProviderEvent, TurnItemKind, TurnStatus};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{
    EventStream, InstanceConfig, NativeThread, ProviderDriver, ProviderSession, RuntimeMode,
    SteerInput, TurnAttachment, TurnInput, TurnMessage,
};
use support::{collect_turn, describe_all, policy, session_input, turn};

async fn open_live(cwd: &std::path::Path) -> (Box<dyn ProviderSession>, EventStream) {
    let instance = CodexDriver
        .create(InstanceConfig {
            instance_id: "codex-live".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let models = instance.list_models(cwd.to_path_buf()).await.unwrap();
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
    input.cwd = cwd.to_path_buf();
    input.model_selection = ModelSelection::new(model.slug.clone());
    input.append_system_prompt = None;
    instance.adapter().open_session(input).await.unwrap()
}

fn reply(seen: &[ProviderEvent]) -> String {
    seen.iter()
        .filter_map(|e| match e {
            ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                TurnItemKind::AssistantMessage {
                    text,
                    streaming: false,
                    ..
                } => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[ignore = "spawns the real codex CLI and makes a model call"]
async fn live_codex_completes_a_trivial_turn() {
    let cwd = tempfile::tempdir().unwrap();
    let (session, mut events) = open_live(cwd.path()).await;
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
    let reply = reply(&seen);
    assert!(reply.contains("kiln live ok"), "reply: {reply}");
    session.close().await;
}

#[tokio::test]
#[ignore = "spawns real Codex agents and makes model calls"]
async fn live_codex_reports_a_native_child_and_its_result() {
    let cwd = tempfile::tempdir().unwrap();
    let (session, mut events) = open_live(cwd.path()).await;
    session.start_turn(turn(
        "live-subagent", "msg-1",
        r#"Use Codex's native spawn_agent tool to spawn exactly one child. Ask it to reply with exactly "kiln native child ok". Wait for it and echo its reply."#,
    )).await.unwrap();
    let seen = tokio::time::timeout(
        Duration::from_secs(180),
        support::collect_until(&mut events, |event| {
            matches!(
                event, ProviderEvent::CodexSubagentUpdated { subagent }
                if subagent.turn.as_ref().is_some_and(|turn| turn.status == TurnStatus::Completed)
            )
        }),
    )
    .await
    .expect("child finished in time");
    let Some(ProviderEvent::CodexSubagentUpdated { subagent }) = seen.last() else {
        panic!("no native child completed");
    };
    assert_eq!(subagent.result.as_deref(), Some("kiln native child ok"));
    assert_ne!(subagent.native_thread_id, session.native_thread_id());
    if !seen
        .iter()
        .any(|event| matches!(event, ProviderEvent::TurnTerminal(_)))
    {
        tokio::time::timeout(Duration::from_secs(180), collect_turn(&mut events))
            .await
            .expect("parent finished in time");
    }
    session.close().await;
}

/// Saves `png` as `name` and attaches it as a JPEG, which Codex must not mind.
fn mislabelled_image(dir: &std::path::Path, name: &str, png: &[u8]) -> TurnAttachment {
    let path = dir.join(name);
    std::fs::write(&path, png).unwrap();
    TurnAttachment {
        kind: "image".into(),
        id: name.into(),
        name: "picture".into(),
        mime_type: "image/jpeg".into(),
        path,
    }
}

#[tokio::test]
#[ignore = "spawns the real codex CLI and makes a model call"]
async fn live_codex_sees_the_images_of_a_new_turn_and_of_a_steer() {
    let cwd = tempfile::tempdir().unwrap();
    // Outside the workspace, as Kiln's attachments are.
    let files = tempfile::tempdir().unwrap();
    let (session, mut events) = open_live(cwd.path()).await;
    let message = |id: &str, text: &str, image| TurnMessage {
        message_id: id.into(),
        text: text.into(),
        attachments: vec![image],
    };
    session
        .start_turn(TurnInput {
            provider_turn_id: "live-1".into(),
            message: message(
                "msg-1",
                "Without opening any file, name the colour of each image I send, also in later \
                 messages.",
                mislabelled_image(
                    files.path(),
                    "first.png",
                    include_bytes!("fixtures/red.png"),
                ),
            ),
        })
        .await
        .unwrap();
    session
        .steer_turn(SteerInput {
            provider_turn_id: "live-1".into(),
            message: message(
                "msg-2",
                "Here is the second image.",
                mislabelled_image(
                    files.path(),
                    "second.jpg",
                    include_bytes!("fixtures/blue.png"),
                ),
            ),
        })
        .await
        .unwrap();

    let seen = tokio::time::timeout(Duration::from_secs(180), collect_turn(&mut events))
        .await
        .expect("turn finished in time");

    let reply = reply(&seen).to_lowercase();
    println!("{reply}");
    assert!(reply.contains("red") && reply.contains("blue"), "{reply}");
    session.close().await;
}
