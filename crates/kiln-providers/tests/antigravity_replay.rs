//! The Antigravity adapter driven through transcripts recorded from a live `agy acp` 1.5.20
//! (`cargo run -p kiln-providers --example acp_record`), through the replay transport.

mod support;

use std::sync::Arc;

use kiln_providers::acp::AcpAdapter;
use kiln_providers::acp::replay::AcpReplay;
use kiln_providers::antigravity::{AntigravityConfig, antigravity_adapter};
use kiln_providers::events::{
    ApprovalDecision, ProviderEvent, RequestKind, RuntimeRequestStatus, TurnItemKind, TurnStatus,
};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{
    EventStream, NativeThread, OpenSessionInput, ProviderAdapter, ProviderSession, RuntimeMode,
    RuntimeRequestResponse,
};
use serde_json::json;
use support::*;

/// What `examples/acp_record.rs` appended to the system prompt while recording.
const RECORDED_APPEND: &str = "You are being driven by a recording harness.";

fn replay_text(text: &str) -> AcpReplay {
    AcpReplay::parse(text, WORKSPACE).expect("transcript parses")
}

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/antigravity/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn adapter(replay: &AcpReplay) -> AcpAdapter {
    antigravity_adapter(
        AntigravityConfig::default(),
        Arc::new(replay.script.clone()),
    )
}

fn input(mode: RuntimeMode) -> OpenSessionInput {
    let mut input = session_input(NativeThread::start_new(), policy(mode));
    input.model_selection = ModelSelection::new("gemini-3.8-flash-low");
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
    assert_eq!(
        session.native_thread_id(),
        "69ebcfd4-aa91-4b42-8d54-a98f35a1220a"
    );
    let slugs: Vec<_> = session.models().iter().map(|m| m.slug.clone()).collect();
    assert_eq!(slugs[0], "gemini-4-hydrogen");
    assert!(slugs.contains(&"gemini-3.8-flash".to_string()));
    // The thinking level is offered as a model option.
    let models = session.models();
    let descriptors = &models[0].capabilities.as_ref().unwrap().option_descriptors;
    assert_eq!(
        serde_json::to_value(&descriptors[0]).unwrap()["id"],
        "thought_level"
    );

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
            "item assistant_message turn-1:assistant:0 completed: t3r antigravity fixture ok",
            "terminal turn-1 completed",
        ]
    );
    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!()
    };
    assert_eq!(terminal.usage.as_ref().unwrap()["outputTokens"], 7);

    // The handshake, as T3 sends it to agy.
    let written = replay.script.outbound_frames();
    let methods: Vec<_> = written
        .iter()
        .map(|f| f["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "authenticate",
            "session/new",
            "session/set_config_option",
            "session/prompt"
        ]
    );
    assert_eq!(written[0]["params"]["clientInfo"]["title"], "T3 Code");
    assert_eq!(
        written[0]["params"]["clientCapabilities"]["fs"],
        json!({"readTextFile": true, "writeTextFile": false})
    );
    assert_eq!(written[1]["params"], json!({"methodId": "oauth-personal"}));
    // The system prompt rides in session/new, so the prompt carries only the mode text.
    assert_eq!(
        written[2]["params"]["_meta"]["antigravity"]["systemPrompt"]["append"],
        RECORDED_APPEND
    );
    assert_eq!(
        written[3]["params"],
        json!({"sessionId": session.native_thread_id(), "configId": "model", "value": "gemini-3.8-flash-low"})
    );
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
    assert_eq!(runtime_request.id, "call_766306621844497293");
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
    assert!(lines.contains(&"item approval_request call_766306621844497293:request waiting: command echo t3r-permission-fixture".to_string()), "{lines:#?}");
    assert!(
        lines.contains(&"request call_766306621844497293 command resolved".to_string()),
        "{lines:#?}"
    );
    assert!(lines.contains(&"item command_execution call_766306621844497293 completed: echo t3r-permission-fixture".to_string()), "{lines:#?}");
    assert!(
        lines.contains(
            &"item assistant_message turn-1:assistant:0 completed: t3r-permission-fixture"
                .to_string()
        ),
        "{lines:#?}"
    );
    assert_eq!(lines.last().unwrap(), "terminal turn-1 completed");
    // The command card carries what the tool reported.
    let output = all.iter().rev().find_map(|e| match e {
        ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
            TurnItemKind::CommandExecution {
                output: Some(output),
                ..
            } => Some(output.clone()),
            _ => None,
        },
        _ => None,
    });
    assert!(output.unwrap().contains("Command exited with code 0"));
    // The answer on the wire is the `allow_once` option.
    let written = replay.script.outbound_frames();
    let response = written
        .iter()
        .find(|f| f.get("result").is_some() && f["id"] == "agent-1")
        .unwrap();
    assert_eq!(
        response["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow"}})
    );
    session.close().await;
}

#[tokio::test]
async fn full_access_answers_the_same_request_without_asking() {
    // The recorded answer (`allow`) is exactly what T3 sends on its own in full-access mode.
    let replay = replay_text(&fixture("tool_permission"));
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn(
            "turn-1",
            "msg-1",
            replay.transcript.metadata["prompts"][0].as_str().unwrap(),
        ))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, ProviderEvent::RuntimeRequestUpdated { .. })),
        "no request is shown"
    );
    assert_eq!(
        describe_all(&seen).last().unwrap(),
        "terminal turn-1 completed"
    );
    session.close().await;
}

#[tokio::test]
async fn declining_answers_reject_once() {
    // The same recording with the user's answer swapped for a denial.
    let text = fixture("tool_permission").replace(
        r#""result":{"outcome":{"optionId":"allow","outcome":"selected"}}"#,
        r#""result":{"outcome":{"optionId":"deny","outcome":"selected"}}"#,
    );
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
    // Wait until the third chunk has been merged into the reply (the recording cancels there).
    let mut seen = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::TurnItemUpdated { turn_item }
            if matches!(&turn_item.kind, TurnItemKind::AssistantMessage { text, .. } if text.contains("submerged")))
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
            TurnItemKind::AssistantMessage {
                text, streaming, ..
            } => Some((text.clone(), *streaming)),
            _ => None,
        },
        _ => None,
    });
    let (text, streaming) = last_reply.unwrap();
    assert!(text.starts_with("### Sentinels of Stone and Light"));
    assert!(
        !streaming,
        "the partial reply is finished, not left streaming"
    );
    let written = replay.script.outbound_frames();
    assert_eq!(written.last().unwrap()["method"], "session/cancel");
    session.close().await;
}

/// The `simple` recording with a `session/set_config_option` for the `mode` option spliced in
/// after the model switch (the response reuses the recorded model-switch result).
fn with_mode_switch(mode: &str) -> String {
    let text = fixture("simple");
    let lines: Vec<&str> = text.lines().collect();
    let response_at = lines
        .iter()
        .position(|l| {
            l.contains(r#""method":"session/set_config_option""#) && l.contains("emit_inbound")
        })
        .unwrap();
    let response = lines[response_at];
    let request = format!(
        r#"{{"frame":{{"kind":"request","method":"session/set_config_option","params":{{"configId":"mode","sessionId":"69ebcfd4-aa91-4b42-8d54-a98f35a1220a","value":"{mode}"}}}},"type":"expect_outbound"}}"#
    );
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    out.insert(response_at + 1, response.to_string());
    out.insert(response_at + 1, request);
    out.join("\n")
}

#[tokio::test]
async fn auto_mode_switches_agy_to_its_native_auto_mode() {
    let replay = replay_text(&with_mode_switch("auto"));
    let (session, _events) = open(&replay, RuntimeMode::Auto).await;
    let written = replay.script.outbound_frames();
    assert_eq!(written[4]["method"], "session/set_config_option");
    assert_eq!(written[4]["params"]["configId"], "mode");
    assert_eq!(written[4]["params"]["value"], "auto");
    session.close().await;
}

#[tokio::test]
async fn full_access_keeps_agy_in_default_mode_because_agy_rejects_yolo() {
    // No mode write is spliced in: the recording would reject one.
    let replay = replay_text(&fixture("simple"));
    let (session, _events) = open(&replay, RuntimeMode::FullAccess).await;
    let methods: Vec<_> = replay
        .script
        .outbound_frames()
        .iter()
        .map(|f| f["method"].as_str().unwrap().to_string())
        .collect();
    assert!(!methods.iter().any(|m| m == "session/set_mode"));
    assert_eq!(methods.len(), 4, "{methods:?}");
    session.close().await;
}

#[tokio::test]
async fn plan_interaction_mode_selects_agys_plan_mode() {
    let replay = replay_text(&with_mode_switch("plan"));
    let mut input = input(RuntimeMode::ApprovalRequired);
    input.runtime_policy.interaction_mode = kiln_providers::provider::InteractionMode::Plan;
    let (session, _events) = adapter(&replay).open_session(input).await.unwrap();
    let written = replay.script.outbound_frames();
    assert_eq!(written[4]["params"]["value"], "plan");
    session.close().await;
}
