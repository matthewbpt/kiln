//! Opt-in smoke test against the real `claude` CLI (makes one small haiku call):
//! `cargo test -p kiln-providers --test claude_live -- --ignored --nocapture`

mod support;

use std::time::Duration;

use kiln_providers::claude::ClaudeDriver;
use kiln_providers::events::{ProviderEvent, TurnItemKind, TurnStatus};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{InstanceConfig, NativeThread, ProviderDriver, RuntimeMode};
use support::{collect_turn, describe_all, policy, session_input, turn};

#[tokio::test]
#[ignore = "spawns the real claude CLI and makes a model call"]
async fn live_claude_completes_a_trivial_turn() {
    let cwd = std::env::temp_dir().join(format!("kiln-claude-live-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let instance = ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claude-live".into(),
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
    input.model_selection = ModelSelection::new("haiku");
    let (session, mut events) = instance.adapter().open_session(input).await.unwrap();
    session
        .start_turn(turn("live-1", "msg-1", "Reply with exactly: kiln live ok"))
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
                    ..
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

/// What `claude_args.rs` can't show: that the CLI's fork flags together branch a session at one
/// message, under our id, and leave the source as it was.
#[tokio::test]
#[ignore = "spawns the real claude CLI and makes model calls"]
async fn live_claude_forks_a_session_at_its_first_turn() {
    let cwd = std::env::temp_dir().join(format!("kiln-claude-fork-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let instance = ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claude-live".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let ask = |native: NativeThread, prompts: &'static [&'static str]| {
        let (cwd, instance) = (cwd.clone(), instance.clone());
        async move {
            let mut input = session_input(native, policy(RuntimeMode::ApprovalRequired));
            input.cwd = cwd;
            input.model_selection = ModelSelection::new("haiku");
            let (session, mut events) = instance.adapter().open_session(input).await.unwrap();
            let id = session.native_thread_id().to_owned();
            let mut turns = Vec::new();
            for (index, prompt) in prompts.iter().enumerate() {
                let name = format!("turn-{index}");
                session
                    .start_turn(turn(&name, &name, prompt))
                    .await
                    .unwrap();
                let seen =
                    tokio::time::timeout(Duration::from_secs(120), collect_turn(&mut events))
                        .await
                        .expect("turn finished in time");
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
                                ..
                            } => Some(text.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                turns.push((terminal.native_turn_id.clone(), reply));
            }
            session.close().await;
            (id, turns)
        }
    };

    let (source, turns) = ask(
        NativeThread::start_new(),
        &[
            "Remember the code word ALPHA. Reply with just OK.",
            "Remember a second code word, BRAVO. Reply with just OK.",
        ],
    )
    .await;
    let through = turns[0].0.clone().expect("the first turn's last message");
    let recall = &["List every code word you were told to remember."];
    let proposed = uuid::Uuid::new_v4().to_string();
    let (forked, turns) = ask(
        NativeThread::Fork {
            source: source.clone(),
            through,
            id: proposed.clone(),
        },
        recall,
    )
    .await;
    assert_eq!(forked, proposed);
    assert!(turns[0].1.contains("ALPHA"), "{}", turns[0].1);
    assert!(!turns[0].1.contains("BRAVO"), "{}", turns[0].1);

    let (_, turns) = ask(NativeThread::Resume(source), recall).await;
    assert!(turns[0].1.contains("BRAVO"), "{}", turns[0].1);
    let _ = std::fs::remove_dir_all(&cwd);
}
