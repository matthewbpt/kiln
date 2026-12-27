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
use kiln_providers::models::{ModelSelection, OptionDescriptor};
use kiln_providers::provider::{
    EventStream, McpServerConfig, NativeThread, OpenSessionInput, ProviderAdapter,
    ProviderInstance, ProviderSession, RuntimeMode, RuntimeRequestResponse,
};
use kiln_providers::vibe::{VibeConfig, VibeInstance, vibe_adapter};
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
    let context = seen
        .iter()
        .rev()
        .find_map(|event| match event {
            ProviderEvent::TurnUpdated { turn } => turn.token_usage.as_ref(),
            _ => None,
        })
        .expect("Vibe measured context");
    assert_eq!(
        (context.used_tokens, context.max_tokens),
        (11_474, Some(202_144))
    );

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
            TurnItemKind::AssistantMessage {
                text, streaming, ..
            } => Some((text.clone(), *streaming)),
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

#[tokio::test]
async fn the_probe_lists_the_models_the_catalog_reports_once_it_lands() {
    // Recorded in a cold VIBE_HOME: session/new answers a placeholder `model` option
    // (mistral-large-4-0), and the account's catalog follows in config_option_updates.
    let replay = replay_text(&fixture("probe"));
    let instance = VibeInstance::new("vibe".into(), adapter(&replay));
    let models = instance
        .list_models(WORKSPACE.into())
        .await
        .expect("probe answers");
    replay.script.finished().await.unwrap();

    let slugs: Vec<_> = models.iter().map(|m| m.slug.as_str()).collect();
    assert_eq!(slugs, ["zai-glm-5-3-flash-vibe-free"]);
    assert_eq!(models[0].name, "GLM 5.3 Flash (Mistral Hosted)");
    assert_eq!(models[0].is_default, Some(true));
    // The `thinking` option (category thought_level) becomes the model's option.
    let descriptor = &models[0].capabilities.as_ref().unwrap().option_descriptors[0];
    let OptionDescriptor::Select { id, options, .. } = descriptor else {
        panic!("{descriptor:?}")
    };
    assert_eq!(id, "thinking");
    let levels: Vec<_> = options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(levels, ["low", "high", "max"]);
}

#[tokio::test]
async fn an_agent_that_exits_right_after_its_last_handshake_answer_has_still_answered() {
    // The probe recording cut off after the mode write's response and closed with its last
    // line, the process exit, so the answer and the end of the connection reach the
    // session together. Which one it saw first was a coin toss, hence the repeats.
    let text = fixture("probe");
    let lines: Vec<&str> = text.lines().collect();
    let answer = lines
        .iter()
        .position(|l| l.contains(r#""kind":"response","method":"session/set_config_option""#))
        .expect("the mode write is answered");
    let cut = format!("{}\n{}", lines[..=answer].join("\n"), lines.last().unwrap());

    for attempt in 0..100 {
        let replay = replay_text(&cut);
        if let Err(error) = adapter(&replay)
            .open_session(input(RuntimeMode::ApprovalRequired))
            .await
        {
            panic!("attempt {attempt}: {error:?}");
        }
    }
}

#[tokio::test]
async fn resume_reopens_the_session_with_session_load() {
    let replay = replay_text(&fixture("resume"));
    let native = replay.native_session_id();
    let mut resumed = input(RuntimeMode::ApprovalRequired);
    resumed.native_thread = NativeThread::Resume(native.clone());
    let (session, mut events) = adapter(&replay)
        .open_session(resumed)
        .await
        .expect("resumes");
    assert_eq!(session.native_thread_id(), native);
    let prompt = replay.transcript.metadata["prompts"][0]
        .as_str()
        .unwrap()
        .to_string();
    session
        .start_turn(turn("turn-2", "msg-2", &prompt))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    // The reply draws on the history session/load restored.
    let lines = describe_all(&seen);
    assert!(
        lines.contains(&"item assistant_message turn-2:assistant:0 completed: kilnresume".into()),
        "{lines:#?}"
    );
    assert_eq!(lines.last().unwrap(), "terminal turn-2 completed");
    let written = replay.script.outbound_frames();
    assert_eq!(written[1]["method"], "session/load");
    assert_eq!(written[1]["params"]["sessionId"], native.as_str());
    session.close().await;
}

/// The `simple` recording with a second model in the `model` option and the write that
/// selects it spliced in before the mode write. The account it was recorded on has one
/// unlocked model, so a live switch could not be recorded.
fn simple_with_a_model_switch(to: &str) -> String {
    let text = fixture("simple");
    let listed = r#"{"value":"mistral-large-4-0","name":"Mistral Large 4","description":"mistral-large-4-0","_meta":{"thinking_levels":["low","medium","high"]}}"#;
    let second = format!(
        r#"{listed},{{"value":"{to}","name":"Other","description":"{to}","_meta":{{"thinking_levels":["low","high"]}}}}"#
    );
    let session_id = "e8af781f-9032-35f2-41c9-07fce71c4b61";
    let write = format!(
        r#"{{"type":"expect_outbound","frame":{{"kind":"request","method":"session/set_config_option","params":{{"sessionId":"{session_id}","configId":"model","value":"{to}"}}}}}}
{{"type":"emit_inbound","frame":{{"kind":"response","method":"session/set_config_option","result":{{}}}}}}
"#
    );
    let mut out = String::new();
    for line in text.lines() {
        if line.contains(r#""method":"session/new""#) && line.contains("emit_inbound") {
            out.push_str(&line.replacen(listed, &second, 1));
        } else {
            if line.contains(r#""configId":"mode""#) {
                out.push_str(&write);
            }
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

#[tokio::test]
async fn picking_a_listed_model_writes_the_model_config_option() {
    let replay = replay_text(&simple_with_a_model_switch("zai-glm-5-3-flash-vibe-free"));
    let mut picked = input(RuntimeMode::ApprovalRequired);
    picked.model_selection = ModelSelection::new("zai-glm-5-3-flash-vibe-free");
    let (session, _events) = adapter(&replay).open_session(picked).await.unwrap();
    let written = replay.script.outbound_frames();
    assert_eq!(
        written[2]["params"],
        json!({"sessionId": session.native_thread_id(), "configId": "model",
               "value": "zai-glm-5-3-flash-vibe-free"})
    );
    assert_eq!(written[3]["params"]["configId"], "mode");
    session.close().await;
}

#[tokio::test]
async fn an_unlisted_model_fails_the_open_with_a_clear_message() {
    let replay = replay_text(&fixture("simple"));
    let mut picked = input(RuntimeMode::ApprovalRequired);
    picked.model_selection = ModelSelection::new("devstral-9");
    let error = match adapter(&replay).open_session(picked).await {
        Ok(_) => panic!("opened with an unlisted model"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("Vibe model 'devstral-9' is unavailable"),
        "{error}"
    );
}

#[tokio::test]
async fn the_threads_mcp_server_rides_in_session_new_over_http() {
    let endpoint = "http://127.0.0.1:3790/mcp";
    let mcp_servers = format!(
        r#""mcpServers":[{{"type":"http","name":"t3-code","url":"{endpoint}","headers":[{{"name":"Authorization","value":"Bearer t0k"}}]}}]"#
    );
    let text = fixture("simple").replacen(r#""mcpServers":[]"#, &mcp_servers, 1);
    let replay = replay_text(&text);
    let mut with_mcp = input(RuntimeMode::ApprovalRequired);
    with_mcp.mcp = Some(McpServerConfig {
        endpoint: endpoint.into(),
        authorization_header: "Bearer t0k".into(),
    });
    let (session, _events) = adapter(&replay).open_session(with_mcp).await.unwrap();
    let written = replay.script.outbound_frames();
    assert_eq!(
        written[1]["params"]["mcpServers"],
        json!([{"type": "http", "name": "t3-code", "url": endpoint,
                "headers": [{"name": "Authorization", "value": "Bearer t0k"}]}])
    );
    session.close().await;
}
