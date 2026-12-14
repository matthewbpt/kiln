//! The Vibe adapter driven through transcripts recorded from a live `vibe-acp` 3.2.3
//! (`cargo run -p kiln-providers --example acp_record -- vibe <scenario> <out>`), through
//! the replay transport.

mod support;

use std::sync::Arc;

use kiln_providers::acp::AcpAdapter;
use kiln_providers::acp::replay::AcpReplay;
use kiln_providers::events::{
    ApprovalDecision, ProviderEvent, RequestKind, RuntimeRequestStatus, TurnItemKind, TurnStatus,
};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{
    EventStream, NativeThread, OpenSessionInput, ProviderAdapter, ProviderSession, RuntimeMode,
    RuntimeRequestResponse,
};
use kiln_providers::vibe::{VibeConfig, vibe_adapter};
use serde_json::json;
use support::*;

/// What `examples/acp_record.rs` appended to the system prompt while recording; it rides
/// in the first prompt (vibe-acp has no system-prompt channel over ACP).
const RECORDED_APPEND: &str = "You are being driven by a recording harness.";

fn replay_text(text: &str) -> AcpReplay {
    AcpReplay::parse(text, WORKSPACE).expect("transcript parses")
}

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/vibe/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn adapter(replay: &AcpReplay) -> AcpAdapter {
    vibe_adapter(VibeConfig::default(), Arc::new(replay.script.clone()))
}

fn input(mode: RuntimeMode) -> OpenSessionInput {
    let mut input = session_input(NativeThread::start_new(), policy(mode));
    input.model_selection = ModelSelection::new("default");
    input.append_system_prompt = Some(RECORDED_APPEND.into());
    input
}

async fn open(replay: &AcpReplay, mode: RuntimeMode) -> (Box<dyn ProviderSession>, EventStream) {
    adapter(replay)
        .open_session(input(mode))
        .await
        .expect("opens")
}

fn pending_request(event: &ProviderEvent) -> bool {
    matches!(event, ProviderEvent::RuntimeRequestUpdated { runtime_request }
        if runtime_request.status == RuntimeRequestStatus::Pending)
}

#[tokio::test]
async fn a_simple_prompt_streams_the_reply() {
    let replay = replay_text(&fixture("simple"));
    let (session, mut events) = open(&replay, RuntimeMode::ApprovalRequired).await;
    // The models the session reported: the `model` config option (the probe's list).
    let slugs: Vec<_> = session.models().iter().map(|m| m.slug.clone()).collect();
    assert_eq!(slugs, ["mistral-large-4-0"]);

    let prompt = replay.transcript.metadata["prompts"][0]
        .as_str()
        .unwrap()
        .to_string();
    session
        .start_turn(turn("turn-1", "msg-1", &prompt))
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
            "item assistant_message turn-1:assistant:0 completed: t3r vibe fixture ok",
            "terminal turn-1 completed",
        ]
    );
    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!()
    };
    assert_eq!(terminal.usage.as_ref().unwrap()["outputTokens"], 8);

    // The handshake: no authenticate (vibe-acp has only a browser sign-in), and the
    // approval policy `ask` rides in a session/set_config_option for the mode option.
    let written = replay.script.outbound_frames();
    let methods: Vec<_> = written
        .iter()
        .map(|f| f["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/prompt"
        ]
    );
    assert_eq!(written[0]["params"]["clientInfo"]["title"], "Kiln");
    assert_eq!(
        written[2]["params"],
        json!({"sessionId": session.native_thread_id(), "configId": "mode", "value": "ask"})
    );
    // The system prompt rides in the first prompt, since session/new carries no
    // system-prompt _meta for vibe-acp.
    let text = written[3]["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(text.contains(RECORDED_APPEND), "{text}");
    session.close().await;
}

#[tokio::test]
async fn a_command_asks_for_approval_in_approval_required_mode() {
    let replay = replay_text(&fixture("tool_permission"));
    let (session, mut events) = open(&replay, RuntimeMode::ApprovalRequired).await;
    session
        .start_turn(turn(
            "turn-1",
            "msg-1",
            replay.transcript.metadata["prompts"][0].as_str().unwrap(),
        ))
        .await
        .unwrap();
    let before = collect_until(&mut events, pending_request).await;
    let Some(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = before.last() else {
        panic!()
    };
    assert_eq!(
        runtime_request.id,
        "effect-b87f9f44-bed6-505c-a127-fb829cc4cf2b"
    );
    assert_eq!(runtime_request.kind, RequestKind::Command);
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: runtime_request.id.clone(),
            decision: Some(ApprovalDecision::Accept),
            ..Default::default()
        })
        .await
        .unwrap();
    let rest = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let all: Vec<_> = before.iter().chain(&rest).cloned().collect();
    let lines = describe_all(&all);
    assert!(
        lines.contains(&"item approval_request effect-b87f9f44-bed6-505c-a127-fb829cc4cf2b:request waiting: command touch kiln-fixture.txt && cat kiln-fixture.txt".to_string()),
        "{lines:#?}"
    );
    assert!(
        lines.contains(
            &"item command_execution effect-b87f9f44-bed6-505c-a127-fb829cc4cf2b completed: touch kiln-fixture.txt && cat kiln-fixture.txt".to_string()
        ),
        "{lines:#?}"
    );
    assert_eq!(lines.last().unwrap(), "terminal turn-1 completed");
    // The answer on the wire is vibe's `allow_once` option.
    let written = replay.script.outbound_frames();
    let response = written
        .iter()
        .find(|f| f.get("result").is_some() && f["id"] == "agent-1")
        .unwrap();
    assert_eq!(
        response["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
    );
    session.close().await;
}

#[tokio::test]
async fn declining_answers_reject_once() {
    // The same recording with the user's answer swapped for vibe's deny option.
    let text = fixture("tool_permission")
        .replace(r#""optionId":"allow_once""#, r#""optionId":"reject_once""#);
    let replay = replay_text(&text);
    let (session, mut events) = open(&replay, RuntimeMode::ApprovalRequired).await;
    session
        .start_turn(turn(
            "turn-1",
            "msg-1",
            replay.transcript.metadata["prompts"][0].as_str().unwrap(),
        ))
        .await
        .unwrap();
    let before = collect_until(&mut events, pending_request).await;
    let Some(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = before.last() else {
        panic!()
    };
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: runtime_request.id.clone(),
            decision: Some(ApprovalDecision::Decline),
            ..Default::default()
        })
        .await
        .unwrap();
    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}

#[tokio::test]
async fn full_access_switches_vibe_to_its_auto_approve_policy() {
    // The recording holds the `ask` write the ApprovalRequired run made; the same
    // response answers a FullAccess open.
    let text = fixture("simple").replace(r#""value":"ask""#, r#""value":"auto-approve""#);
    let replay = replay_text(&text);
    let (session, _events) = open(&replay, RuntimeMode::FullAccess).await;
    let written = replay.script.outbound_frames();
    assert_eq!(written[2]["method"], "session/set_config_option");
    assert_eq!(written[2]["params"]["configId"], "mode");
    assert_eq!(written[2]["params"]["value"], "auto-approve");
    session.close().await;
}

#[tokio::test]
async fn auto_keeps_the_agent_default_because_the_open_list_omits_smart_approve() {
    // At session open the reported modes omit smart-approve (it only appears after the
    // account's first mode switch), so Auto sends no mode write and keeps the agent's
    // default policy: the recorded set_config_option pair is spliced out.
    let text = fixture("simple");
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| !l.contains(r#""method":"session/set_config_option""#))
        .collect();
    let replay = replay_text(&kept.join("\n"));
    let (session, _events) = open(&replay, RuntimeMode::Auto).await;
    let methods: Vec<_> = replay
        .script
        .outbound_frames()
        .iter()
        .map(|f| f["method"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(methods, ["initialize", "session/new"]);
    session.close().await;
}

#[tokio::test]
async fn stop_sends_session_cancel_and_the_turn_is_interrupted() {
    let replay = replay_text(&fixture("cancel"));
    let (session, mut events) = open(&replay, RuntimeMode::ApprovalRequired).await;
    session
        .start_turn(turn(
            "turn-1",
            "msg-1",
            replay.transcript.metadata["prompts"][0].as_str().unwrap(),
        ))
        .await
        .unwrap();
    // Wait until the reply is well under way (the recording cancels there).
    let mut seen = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::TurnItemUpdated { turn_item }
            if matches!(&turn_item.kind, TurnItemKind::AssistantMessage { text, .. } if text.len() > 200))
    })
    .await;
    session.interrupt_turn("turn-1").await.unwrap();
    seen.extend(collect_turn(&mut events).await);
    replay.script.finished().await.unwrap();

    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!()
    };
    assert_eq!(terminal.status, TurnStatus::Interrupted);
    assert!(terminal.failure.is_none());
    let last_reply = seen.iter().rev().find_map(|e| match e {
        ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
            TurnItemKind::AssistantMessage { text, streaming } => Some((text.clone(), *streaming)),
            _ => None,
        },
        _ => None,
    });
    let (text, streaming) = last_reply.unwrap();
    assert!(text.starts_with("# The History"), "{text}");
    assert!(
        !streaming,
        "the partial reply is finished, not left streaming"
    );
    let written = replay.script.outbound_frames();
    assert_eq!(written.last().unwrap()["method"], "session/cancel");
    session.close().await;
}
