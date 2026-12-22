//! The generic ACP adapter driven through T3's recorded `acp.ndjson-jsonrpc` transcripts
//! (`apps/server/src/orchestration-v2/testkit/fixtures/{acp_*,malformed_session_update}`).

mod support;

use std::sync::Arc;

use kiln_providers::acp::replay::AcpReplay;
use kiln_providers::acp::{AcpAdapter, AcpAdapterConfig, GENERIC_ACP};
use kiln_providers::events::{ProviderEvent, TurnItemKind};
use kiln_providers::provider::{
    EventStream, NativeThread, ProviderAdapter, ProviderSession, RuntimeMode,
    RuntimeRequestResponse,
};
use serde_json::json;
use support::*;

fn acp_replay(name: &str) -> AcpReplay {
    let path = format!(
        "{}/tests/fixtures/acp/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    AcpReplay::parse(&text, WORKSPACE).expect("transcript parses")
}

fn adapter(replay: &AcpReplay) -> AcpAdapter {
    AcpAdapter::new(
        GENERIC_ACP,
        AcpAdapterConfig {
            binary_path: "acp-agent".into(),
            args: vec![],
            env: vec![],
            extra_file_roots: vec![],
        },
        Arc::new(replay.script.clone()),
    )
}

async fn open_session(
    replay: &AcpReplay,
    mode: RuntimeMode,
) -> (Box<dyn ProviderSession>, EventStream) {
    let input = session_input(NativeThread::start_new(), policy(mode));
    adapter(replay).open_session(input).await.expect("opens")
}

#[tokio::test]
async fn a_malformed_usage_update_is_ignored_and_the_turn_completes() {
    let replay = acp_replay("malformed_session_update");
    let (session, mut events) = open_session(&replay, RuntimeMode::FullAccess).await;
    assert_eq!(session.native_thread_id(), "grok-replay-session-1");
    assert_eq!(
        session
            .models()
            .iter()
            .map(|m| m.slug.as_str())
            .collect::<Vec<_>>(),
        ["grok-build", "grok-composer-2.5-fast"]
    );
    let prompt = "Respond with the following text: malformed update fixture ok";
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
            "item reasoning turn-1:reasoning:0 completed: I should answer exactly.",
            "item assistant_message turn-1:assistant:0 completed: malformed update fixture ok",
            "terminal turn-1 completed",
        ]
    );
    // The valid usage update after the reply is the turn's usage.
    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!()
    };
    assert_eq!(terminal.usage, Some(json!({"used": 1200, "size": 200000})));

    // What the adapter wrote: initialize, session/new, then the prompt wrapped with T3's
    // instructions.
    let written = replay.script.outbound_frames();
    assert_eq!(written[0]["method"], "initialize");
    assert_eq!(written[0]["params"]["protocolVersion"], 2);
    assert_eq!(
        written[0]["params"]["clientCapabilities"]["fs"]["readTextFile"],
        false
    );
    assert_eq!(
        written[0]["params"]["clientCapabilities"]["terminal"],
        false
    );
    assert_eq!(written[0]["params"]["clientInfo"]["name"], "t3-code");
    assert_eq!(
        written[1]["params"],
        json!({"cwd": WORKSPACE, "mcpServers": []})
    );
    let prompt_text = written[2]["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(
        prompt_text.starts_with("<t3_code_instructions>\n## T3 Code interaction mode: Default")
    );
    assert!(prompt_text.contains("T3 runtime instructions"));
    assert!(prompt_text.ends_with(&format!(
        "</t3_code_instructions>\n\n<user_request>\n{prompt}\n</user_request>"
    )));
    assert_eq!(written.len(), 3);
    session.close().await;
}

#[tokio::test]
async fn an_elicitation_form_becomes_a_question_answered_with_form_content() {
    let replay = acp_replay("acp_elicitation");
    let (session, mut events) = open_session(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", "Use request_user_input to ask one multiple-choice clarifying question about whether this fixture should prefer strict schemas or UI flexibility. After receiving the answer, respond exactly: plan questions fixture complete"))
        .await
        .unwrap();
    let before = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::RuntimeRequestUpdated { runtime_request } if runtime_request.status == kiln_providers::events::RuntimeRequestStatus::Pending)
    })
    .await;
    let Some(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = before.last() else {
        panic!()
    };
    assert_eq!(
        runtime_request.kind,
        kiln_providers::events::RequestKind::UserInput
    );
    let request_id = runtime_request.id.clone();
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: request_id.clone(),
            answers: json!({"schema_vs_ui_flexibility": "Strict schemas (Recommended)"})
                .as_object()
                .cloned(),
            ..Default::default()
        })
        .await
        .unwrap();
    let rest = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let all: Vec<_> = before.iter().chain(&rest).cloned().collect();
    let question = all
        .iter()
        .find_map(|e| match e {
            ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                TurnItemKind::UserInputRequest { questions, .. } => Some(questions.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("a user input request item");
    assert_eq!(question[0].id, "schema_vs_ui_flexibility");
    assert_eq!(
        question[0].question,
        "Should this fixture prefer strict schemas or UI flexibility?"
    );
    assert_eq!(question[0].options.len(), 2);
    assert!(
        describe_all(&rest).contains(
            &"item assistant_message turn-1:assistant:0 completed: plan questions fixture complete"
                .to_string()
        )
    );
    assert!(
        describe_all(&rest)
            .last()
            .unwrap()
            .starts_with("terminal turn-1 completed")
    );
    session.close().await;
}

#[tokio::test]
async fn titled_multi_select_answers_drop_unknown_options() {
    let replay = acp_replay("acp_titled_multiselect");
    let (session, mut events) = open_session(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", "Ask which areas this fixture should cover, allowing several. After receiving the answer, respond exactly: titled multi-select fixture complete"))
        .await
        .unwrap();
    let before = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::RuntimeRequestUpdated { .. })
    })
    .await;
    let Some(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = before.last() else {
        panic!()
    };
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: runtime_request.id.clone(),
            answers: json!({"fixture_areas": ["ui", "unknown", "schemas"]})
                .as_object()
                .cloned(),
            ..Default::default()
        })
        .await
        .unwrap();
    let rest = collect_turn(&mut events).await;
    // The transcript pins the typed answer: `["ui", "schemas"]`, the unknown value dropped.
    replay.script.finished().await.unwrap();
    assert_eq!(
        describe_all(&rest).last().map(String::as_str),
        Some("terminal turn-1 completed")
    );
    let questions = before.iter().chain(&rest).find_map(|e| match e {
        ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
            TurnItemKind::UserInputRequest { questions, .. } => Some(questions.clone()),
            _ => None,
        },
        _ => None,
    });
    let question = &questions.unwrap()[0];
    assert!(question.multi_select);
    assert_eq!(question.required, Some(true));
    assert_eq!(question.allow_custom_answer, Some(false));
    assert_eq!(question.options[0].value.as_deref(), Some("schemas"));
    session.close().await;
}

/// The `malformed_session_update` recording as an agent that also advertises its own mode option,
/// with the write that switches its model before the prompt.
#[tokio::test]
async fn a_new_model_is_written_before_the_next_prompt_and_a_mode_option_never_is() {
    use kiln_providers::models::{ModelSelection, OptionValue};
    let path = format!(
        "{}/tests/fixtures/acp/malformed_session_update.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let set_model = r#"{"type":"expect_outbound","frame":{"kind":"request","method":"session/set_model","params":{"sessionId":"grok-replay-session-1","modelId":"grok-composer-2.5-fast"}}}
{"type":"emit_inbound","frame":{"kind":"response","method":"session/set_model","result":{}}}"#;
    let lines: Vec<String> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            if line.contains(r#""label":"session.prompt""#) {
                return format!("{set_model}\n{line}");
            }
            line.replace(
                r#""sessionId":"grok-replay-session-1","models""#,
                r#""sessionId":"grok-replay-session-1","configOptions":[{"id":"approval","category":"mode","type":"select","currentValue":"ask","options":[{"value":"ask"},{"value":"yolo"}]}],"models""#,
            )
        })
        .collect();
    let replay = AcpReplay::parse(&lines.join("\n"), WORKSPACE).expect("transcript parses");
    let (session, mut events) = open_session(&replay, RuntimeMode::FullAccess).await;
    session
        .apply_model_selection(
            ModelSelection::new("grok-composer-2.5-fast")
                .with_option("approval", OptionValue::Text("yolo".into())),
        )
        .await
        .unwrap();
    session
        .start_turn(turn(
            "turn-1",
            "msg-1",
            "Respond with the following text: malformed update fixture ok",
        ))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}
