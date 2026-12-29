//! The Codex adapter driven through T3's recorded `codex app-server` transcripts
//! (`tests/fixtures/codex`, copied from the t3code testkit; `usage_limit` and
//! `process_exit_mid_turn` are derived from `simple`).

mod support;

use kiln_providers::codex::replay::CodexReplay;
use kiln_providers::events::{
    ApprovalDecision, ProviderEvent, RequestKind, TurnItemKind, TurnStatus,
};
use kiln_providers::provider::{
    InteractionMode, NativeThread, ProviderAdapter, RuntimeMode, RuntimeRequestResponse,
    SteerInput, TurnAttachment, TurnInput, TurnMessage,
};
use serde_json::{Value, json};
use support::codex;
use support::{WORKSPACE, collect_turn, collect_until, describe_all, token_usages, turn};

fn json_of(event: &ProviderEvent) -> Value {
    serde_json::to_value(event).unwrap()
}

/// The last `turn_item.updated` snapshot for an item id.
fn last_item(events: &[ProviderEvent], id: &str) -> Value {
    events
        .iter()
        .map(json_of)
        .rfind(|e| e["type"] == "turn_item.updated" && e["turnItem"]["id"] == id)
        .unwrap_or_else(|| panic!("no item {id}"))["turnItem"]
        .clone()
}

fn methods(frames: &[Value]) -> Vec<&str> {
    frames
        .iter()
        .map(|f| f["method"].as_str().unwrap_or("<response>"))
        .collect()
}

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
    // The turn carries Codex's own turn id, and the terminal the final token usage.
    let running = json_of(&seen[2]);
    assert_eq!(
        running["turn"]["nativeTurnId"],
        "01a0d5eb-f176-71d0-8e1c-a459700443de"
    );
    // The model is only known once the turn completes.
    assert!(running["turn"]["model"].is_null());
    let reported = seen
        .iter()
        .map(json_of)
        .find(|e| e["type"] == "provider_turn.updated" && !e["turn"]["model"].is_null())
        .expect("the completed turn's model");
    assert_eq!(reported["turn"]["status"], "completed");
    assert_eq!(reported["turn"]["model"], "gpt-6-luna");
    let terminal = json_of(seen.last().unwrap());
    assert_eq!(terminal["usage"]["total"]["totalTokens"], 22737);
    assert_eq!(terminal["threadDisposition"], "reusable");
    // `thread/tokenUsage/updated` reports how full the context window is, as it happens.
    assert_eq!(
        token_usages(&seen),
        [
            json!({"usedTokens": 22_737, "maxTokens": 258_400, "inputTokens": 22_730,
                "cachedInputTokens": 6912, "outputTokens": 7, "reasoningOutputTokens": 0})
        ]
    );

    // The handshake, per-thread config and first turn, as T3 sends them.
    let written = replay.script.outbound_frames();
    assert_eq!(
        methods(&written),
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
    assert_eq!(
        written[6]["params"]["sandboxPolicy"],
        json!({"type": "dangerFullAccess"})
    );
    assert_eq!(written[6]["params"]["approvalsReviewer"], "user");
    assert_eq!(
        written[6]["params"]["collaborationMode"],
        json!({"mode": "default", "settings": {"model": "gpt-6-luna"}})
    );
    session.close().await;
}

#[tokio::test]
async fn second_turn_reuses_the_thread_and_the_process() {
    let replay = codex::replay("multi_turn");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    let first = collect_turn(&mut events).await;
    session
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    let second = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    assert_eq!(
        describe_all(&first)[2..],
        [
            "turn turn-1 running".to_string(),
            format!("item user_message user:msg-1 completed: {}", prompts[0]),
            "item assistant_message msg_06900ecb02a780a6016ab5bdbcd76887d0ba52ca8fee9da2e1 completed: first fixture turn complete".into(),
            "terminal turn-1 completed".into(),
        ]
    );
    assert_eq!(
        describe_all(&second),
        [
            "turn turn-2 running".to_string(),
            format!("item user_message user:msg-2 completed: {}", prompts[1]),
            "item assistant_message msg_06900ecb02a780a6016ab5bdbf08a087d08c1dafcd3f15697a completed: second fixture turn complete".into(),
            "terminal turn-2 completed".into(),
        ]
    );
    // The thread is named once; the config is re-read before each turn.
    assert_eq!(
        methods(&replay.script.outbound_frames())[4..],
        [
            "thread/name/set",
            "config/read",
            "turn/start",
            "config/read",
            "turn/start"
        ]
    );
    session.close().await;
}

#[tokio::test]
async fn a_turn_reports_the_model_it_ran_on_once_it_completes() {
    let replay = codex::replay("codex_model_reroute");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();
    let mut reported = Vec::new();
    for (turn_id, prompt) in ["turn-1", "turn-2"].into_iter().zip(&prompts) {
        session
            .start_turn(turn(turn_id, turn_id, prompt))
            .await
            .unwrap();
        let events: Vec<_> = collect_turn(&mut events)
            .await
            .iter()
            .map(json_of)
            .collect();
        // Nothing is claimed while the turn runs.
        for event in events
            .iter()
            .filter(|e| e["type"] == "provider_turn.updated")
        {
            let running = event["turn"]["status"] == "running";
            assert!(!running || event["turn"]["model"].is_null(), "{event}");
        }
        reported.push(
            events
                .iter()
                .filter(|e| e["type"] == "provider_turn.updated")
                .find_map(|e| e["turn"]["model"].as_str().map(str::to_owned)),
        );
    }
    // The reroute names the first turn; the second gets no new settings, so nothing says what
    // it ran on.
    assert_eq!(reported, [Some("gpt-6-astra".to_owned()), None]);
    replay.script.finished().await.unwrap();
    session.close().await;
}

#[tokio::test]
async fn command_approval_waits_for_the_user_then_answers_codex() {
    let replay = codex::replay("tool_call_read_only_on_request");
    let (session, mut events) = codex::open(&replay, RuntimeMode::ApprovalRequired).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let before = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::TurnItemUpdated { turn_item } if turn_item.id.ends_with(":request"))
    })
    .await;

    let request = before
        .iter()
        .map(json_of)
        .find(|e| e["type"] == "runtime_request.updated")
        .unwrap();
    assert_eq!(
        request["runtimeRequest"]["id"],
        "exec-02c3fc6e-7a54-4c15-afda-bc59a03b138a"
    );
    assert_eq!(request["runtimeRequest"]["kind"], "command");
    assert_eq!(request["runtimeRequest"]["status"], "pending");
    let item = json_of(before.last().unwrap())["turnItem"].clone();
    assert_eq!(item["type"], "approval_request");
    assert_eq!(item["status"], "waiting");
    assert_eq!(item["requestKind"], "command");
    assert_eq!(
        item["prompt"],
        "/bin/bash -lc \"printf '%s' 'codex app-server approval fixture' > .codex-probe-write-action.txt\"\ncwd /home/replay-user/t3code/packages/effect-codex-app-server"
    );
    assert_eq!(
        item["reason"],
        "May I create or overwrite .codex-probe-write-action.txt with the exact text you requested?"
    );

    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: "exec-02c3fc6e-7a54-4c15-afda-bc59a03b138a".into(),
            decision: Some(ApprovalDecision::Accept),
            ..Default::default()
        })
        .await
        .unwrap();
    let after = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let lines = describe_all(&after);
    assert_eq!(
        lines[0],
        "request exec-02c3fc6e-7a54-4c15-afda-bc59a03b138a command resolved"
    );
    assert!(lines.iter().any(|l| l.starts_with(
        "item approval_request exec-02c3fc6e-7a54-4c15-afda-bc59a03b138a:request completed"
    )));
    assert_eq!(lines.last().unwrap(), "terminal turn-1 completed");
    // approval-required: untrusted approvals in a read-only sandbox.
    let turn_start = replay
        .script
        .outbound_frames()
        .into_iter()
        .find(|f| f["method"] == "turn/start")
        .unwrap();
    assert_eq!(turn_start["params"]["approvalPolicy"], "untrusted");
    assert_eq!(
        turn_start["params"]["sandboxPolicy"],
        json!({"type": "readOnly"})
    );
    session.close().await;
}

#[tokio::test]
async fn full_access_approves_commands_without_asking() {
    let replay = codex::replay("tool_call_read_only_on_request");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    // Codex still got `{decision: "accept"}` (the replay checks the frame); the user saw
    // no request.
    replay.script.finished().await.unwrap();
    assert!(
        !describe_all(&seen)
            .iter()
            .any(|l| l.starts_with("request "))
    );
    session.close().await;
}

fn elicitation_replay(edit: impl FnOnce(&mut Value), expected: Value) -> CodexReplay {
    elicitation_transcript(edit, |entries, _| {
        entries.push(
            json!({"type": "expect_outbound", "frame": {"id": 0, "result": expected}}).to_string(),
        );
    })
}

// The granular recording exercises the real startup and turn frames, but uses no MCP
// tools. Insert the Chrome approval from CodexAdapterV2.test.ts before turn completion.
fn elicitation_transcript(
    edit: impl FnOnce(&mut Value),
    after_request: impl FnOnce(&mut Vec<String>, &mut Value),
) -> CodexReplay {
    let source = include_str!("fixtures/codex/tool_call_restricted_granular.ndjson");
    let (startup, rest) = source.split_once("\n").unwrap();
    let mut entries = vec![startup.to_owned()];
    let mut lines = rest.lines();
    for line in lines.by_ref() {
        entries.push(line.to_owned());
        if line.contains(r#""label":"turn/started""#) {
            break;
        }
    }
    let completed = lines
        .find(|line| line.contains(r#""label":"turn/completed""#))
        .unwrap();
    let mut completion: Value = serde_json::from_str(completed).unwrap();
    let mut params = json!({
        "threadId": completion["frame"]["params"]["threadId"],
        "turnId": completion["frame"]["params"]["turn"]["id"],
        "serverName": "browser",
        "mode": "form",
        "message": "Allow ChatGPT to use Google Chrome?",
        "requestedSchema": {
            "type": "object",
            "properties": {"approval": {"type": "string", "enum": ["once", "always"]}},
            "required": ["approval"]
        }
    });
    edit(&mut params);
    entries.push(
        json!({"type": "emit_inbound", "frame": {
            "id": 0, "method": "mcpServer/elicitation/request", "params": params
        }})
        .to_string(),
    );
    after_request(&mut entries, &mut completion);
    entries.push(completion.to_string());
    entries.push(lines.next().unwrap().to_owned());
    CodexReplay::parse(&entries.join("\n"), WORKSPACE).unwrap()
}

#[tokio::test]
async fn full_access_accepts_mcp_elicitations_without_asking() {
    let replay = elicitation_replay(
        |_| {},
        json!({"action": "accept", "content": {"approval": "once"}}),
    );
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, ProviderEvent::RuntimeRequestUpdated { .. }))
    );
    session.close().await;
}

#[tokio::test]
async fn mcp_elicitation_prompts_and_returns_the_selected_decision() {
    for (decision, expected) in [
        (
            ApprovalDecision::Accept,
            json!({"action": "accept", "content": {"approval": "once"}}),
        ),
        (ApprovalDecision::Decline, json!({"action": "decline"})),
        (
            ApprovalDecision::AcceptAlways,
            json!({"action": "accept", "_meta": {"persist": "always"}, "content": {"approval": "always"}}),
        ),
    ] {
        let replay = elicitation_replay(|_| {}, expected);
        let (session, mut events) = codex::open(&replay, RuntimeMode::ApprovalRequired).await;
        session
            .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
            .await
            .unwrap();
        let before = collect_until(&mut events, |event| {
            matches!(
                event,
                ProviderEvent::TurnItemUpdated { turn_item }
                    if matches!(turn_item.kind, TurnItemKind::ApprovalRequest {
                        request_kind: RequestKind::McpElicitation, ..
                    })
            ) || matches!(event, ProviderEvent::TurnTerminal(_))
        })
        .await;
        let item = &json_of(before.last().unwrap())["turnItem"];
        let item_id = item["id"].as_str().expect("an approval item");
        assert_eq!(item["type"], "approval_request");
        assert_eq!(item["status"], "waiting");
        assert_eq!(item["requestKind"], "mcp-elicitation");
        assert_eq!(item["nativeItemRef"], "mcp-elicitation:browser");
        assert_eq!(item["prompt"], "Allow ChatGPT to use Google Chrome?");
        assert_eq!(item["appName"], "Google Chrome");
        assert_eq!(
            item["options"],
            json!([
                {"decision": "cancel", "label": "Cancel"},
                {"decision": "decline", "label": "Decline"},
                {"decision": "acceptAlways", "label": "Always allow"},
                {"decision": "accept", "label": "Approve"}
            ])
        );
        let request = before
            .iter()
            .map(json_of)
            .find(|event| event["type"] == "runtime_request.updated")
            .unwrap();
        assert_eq!(
            request["runtimeRequest"],
            json!({
                "id": item["requestId"],
                "providerTurnId": "turn-1",
                "nativeRequestRef": "mcp-elicitation:browser",
                "kind": "mcp-elicitation",
                "status": "pending"
            })
        );
        session
            .respond_to_runtime_request(RuntimeRequestResponse {
                request_id: item["requestId"].as_str().unwrap().into(),
                decision: Some(decision),
                ..Default::default()
            })
            .await
            .unwrap();
        let after = collect_turn(&mut events).await;
        assert_eq!(last_item(&after, item_id)["status"], "completed");
        replay.script.finished().await.unwrap();
        session.close().await;
    }
}

#[tokio::test]
async fn mcp_elicitations_without_a_matching_turn_or_supported_form_cancel() {
    for edit in [
        (|params: &mut Value| params["turnId"] = json!("different-turn")) as fn(&mut Value),
        |params| {
            params["threadId"] = json!("unregistered-thread");
            params["turnId"] = json!("different-turn");
        },
        |params| {
            params.as_object_mut().unwrap().remove("requestedSchema");
            params["mode"] = json!("url");
            params["elicitationId"] = json!("browser-login");
            params["url"] = json!("https://example.com");
        },
        |params| params["requestedSchema"]["required"] = json!(["unknown"]),
    ] {
        let replay = elicitation_replay(edit, json!({"action": "cancel"}));
        let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
        session
            .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
            .await
            .unwrap();
        let seen = collect_turn(&mut events).await;
        replay.script.finished().await.unwrap();
        assert!(
            !seen
                .iter()
                .any(|e| matches!(e, ProviderEvent::RuntimeRequestUpdated { .. }))
        );
        session.close().await;
    }
}

#[tokio::test]
async fn an_explicit_turn_id_routes_an_elicitation_to_its_owner() {
    let replay = elicitation_replay(
        |params| params["threadId"] = json!("unregistered-thread"),
        json!({"action": "accept", "content": {"approval": "once"}}),
    );
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}

#[tokio::test]
async fn a_thread_scoped_elicitation_uses_the_active_turn() {
    for turn_id in [Some(Value::Null), None] {
        let replay = elicitation_replay(
            |params| {
                if let Some(turn_id) = turn_id {
                    params["turnId"] = turn_id;
                } else {
                    params.as_object_mut().unwrap().remove("turnId");
                }
            },
            json!({"action": "accept", "content": {"approval": "once"}}),
        );
        let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
        session
            .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
            .await
            .unwrap();
        collect_turn(&mut events).await;
        replay.script.finished().await.unwrap();
        session.close().await;
    }
}

#[tokio::test]
async fn turn_settlement_cancels_pending_mcp_elicitations() {
    for interrupt in [false, true] {
        let replay = elicitation_transcript(
            |_| {},
            |entries, completion| {
                if interrupt {
                    let params = &completion["frame"]["params"];
                    entries.extend([
                        json!({"type": "expect_outbound", "frame": {
                            "id": 7, "method": "turn/interrupt",
                            "params": {"threadId": params["threadId"], "turnId": params["turn"]["id"]}
                        }}).to_string(),
                        json!({"type": "emit_inbound", "frame": {"id": 7, "result": {}}}).to_string(),
                        // Like T3, Kiln lets Codex settle a withdrawn native request.
                        json!({"type": "emit_inbound", "frame": {
                            "method": "serverRequest/resolved",
                            "params": {"threadId": params["threadId"], "requestId": 0}
                        }}).to_string(),
                    ]);
                    completion["frame"]["params"]["turn"]["status"] = json!("interrupted");
                }
            },
        );
        let (session, mut events) = codex::open(&replay, RuntimeMode::ApprovalRequired).await;
        session
            .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
            .await
            .unwrap();
        let before = collect_until(&mut events, |e| {
            matches!(e, ProviderEvent::RuntimeRequestUpdated { .. })
        })
        .await;
        let request_id = json_of(before.last().unwrap())["runtimeRequest"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        if interrupt {
            session.interrupt_turn("turn-1").await.unwrap();
        }
        let after = collect_turn(&mut events).await;
        assert!(after.iter().map(json_of).any(|event| {
            event["runtimeRequest"]["id"] == request_id
                && event["runtimeRequest"]["status"] == "cancelled"
        }));
        let status = if interrupt {
            TurnStatus::Interrupted
        } else {
            TurnStatus::Completed
        };
        assert!(
            matches!(after.last(), Some(ProviderEvent::TurnTerminal(terminal)) if terminal.status == status)
        );
        replay.script.finished().await.unwrap();
        assert!(
            !replay
                .script
                .outbound_frames()
                .iter()
                .any(|frame| frame["id"] == 0)
        );
        session.close().await;
    }
}

#[tokio::test]
async fn an_active_turn_keeps_its_original_approval_policy() {
    let replay = elicitation_transcript(
        |_| {},
        |entries, _| {
            let frame = entries.last_mut().unwrap();
            let mut inbound: Value = serde_json::from_str(frame).unwrap();
            inbound["afterMs"] = json!(100);
            *frame = inbound.to_string();
            entries.push(
                json!({"type": "expect_outbound", "frame": {"id": 0, "result": {"action": "decline"}}})
                    .to_string(),
            );
        },
    );
    let (session, mut events) = codex::open(&replay, RuntimeMode::ApprovalRequired).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    session
        .apply_runtime_policy(support::policy(RuntimeMode::FullAccess))
        .await
        .unwrap();
    let seen = collect_until(&mut events, |event| {
        matches!(
            event,
            ProviderEvent::RuntimeRequestUpdated { .. } | ProviderEvent::TurnTerminal(_)
        )
    })
    .await;
    let Some(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = seen.last() else {
        panic!("the approval-required turn did not ask for approval");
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
async fn closing_a_session_cancels_an_elicitation_arriving_during_interrupt() {
    let source = include_str!("fixtures/codex/tool_call_restricted_granular.ndjson");
    let mut entries: Vec<_> = source
        .lines()
        .take_while(|line| !line.contains(r#""label":"turn/started""#))
        .collect();
    let turn_started: Value = serde_json::from_str(
        source
            .lines()
            .find(|line| line.contains(r#""label":"turn/started""#))
            .unwrap(),
    )
    .unwrap();
    let params = &turn_started["frame"]["params"];
    let thread_id = &params["threadId"];
    let turn_id = &params["turn"]["id"];
    let close = [
        json!({"type": "expect_outbound", "frame": {
            "id": 7, "method": "turn/interrupt", "params": {"threadId": thread_id, "turnId": turn_id}
        }}).to_string(),
        json!({"type": "emit_inbound", "frame": {
            "id": 0, "method": "mcpServer/elicitation/request", "params": {
                "threadId": thread_id, "turnId": turn_id, "serverName": "t3-code",
                "mode": "form", "message": "Approve the read?",
                "requestedSchema": {"type": "object", "properties": {}}
            }
        }}).to_string(),
        json!({"type": "expect_outbound", "frame": {"id": 0, "result": {"action": "cancel"}}}).to_string(),
        json!({"type": "emit_inbound", "frame": {"id": 7, "result": {}}}).to_string(),
    ];
    entries.extend(close.iter().map(String::as_str));
    let replay = CodexReplay::parse(&entries.join("\n"), WORKSPACE).unwrap();
    let (session, _events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), session.close())
        .await
        .expect("Codex received a cancel result and answered the interrupt");
    replay.script.finished().await.unwrap();
}

#[tokio::test]
async fn file_changes_carry_the_diff_and_operations() {
    let replay = codex::replay("tool_call_restricted_granular");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let item = last_item(&seen, "exec-114e8eef-018a-444d-8542-aa0232ff1f38");
    assert_eq!(item["type"], "file_change");
    assert_eq!(item["status"], "completed");
    let path =
        "/home/replay-user/t3code/packages/effect-codex-app-server/.codex-probe-write-action.txt";
    assert_eq!(item["fileName"], path);
    assert_eq!(item["diffStr"], "codex app-server approval fixture.\n");
    assert_eq!(item["changes"], json!([{"operation": "add", "path": path}]));
    session.close().await;
}

#[tokio::test]
async fn a_question_is_answered_with_codexs_question_ids() {
    let replay = codex::replay("plan_questions");
    let mut input = codex::session_input(&replay, RuntimeMode::FullAccess);
    input.runtime_policy.interaction_mode = InteractionMode::Plan;
    let (session, mut events) = codex::adapter(&replay).open_session(input).await.unwrap();
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let before = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::TurnItemUpdated { turn_item } if turn_item.id.ends_with(":request"))
    })
    .await;
    let item = json_of(before.last().unwrap())["turnItem"].clone();
    assert_eq!(item["type"], "user_input_request");
    assert_eq!(item["requestId"], "call_wGA02D7XQQj0vzorvK4ZrwKN");
    assert_eq!(item["questions"][0]["id"], "schema_preference");
    assert_eq!(item["questions"][0]["header"], "Fixture");
    assert_eq!(
        item["questions"][0]["options"][0],
        json!({
            "label": "Strict schemas (Recommended)",
            "description": "Keep fixture data tightly validated, even if UI variations are harder to represent."
        })
    );

    let mut answers = serde_json::Map::new();
    answers.insert(
        "schema_preference".into(),
        json!("Strict schemas (Recommended)"),
    );
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: "call_wGA02D7XQQj0vzorvK4ZrwKN".into(),
            answers: Some(answers),
            ..Default::default()
        })
        .await
        .unwrap();
    let after = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    assert_eq!(
        describe_all(&after)[0],
        "request call_wGA02D7XQQj0vzorvK4ZrwKN user_input resolved"
    );
    // Plan mode goes out on the turn.
    let turn_start = replay
        .script
        .outbound_frames()
        .into_iter()
        .find(|f| f["method"] == "turn/start")
        .unwrap();
    assert_eq!(turn_start["params"]["collaborationMode"]["mode"], "plan");
    session.close().await;
}

#[tokio::test]
async fn a_proposed_plan_streams_into_markdown() {
    let replay = codex::replay("proposed_plan");
    let mut input = codex::session_input(&replay, RuntimeMode::FullAccess);
    input.runtime_policy.interaction_mode = InteractionMode::Plan;
    let (session, mut events) = codex::adapter(&replay).open_session(input).await.unwrap();
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let item = last_item(&seen, "01a0d5ef-0c85-7f41-ad02-13753158be02-plan");
    assert_eq!(item["type"], "proposed_plan");
    assert_eq!(item["status"], "completed");
    assert_eq!(item["streaming"], false);
    assert!(
        item["markdown"]
            .as_str()
            .unwrap()
            .starts_with("1. **Find the replay boundary.**")
    );
    // It streamed first.
    assert!(seen.iter().map(json_of).any(|e| e["turnItem"]["streaming"] == true
        && e["turnItem"]["type"] == "proposed_plan"));
    session.close().await;
}

#[tokio::test]
async fn plan_updates_become_a_todo_list() {
    let replay = codex::replay("todo_list");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let id = "turn-plan:01a0d691-5c9c-7873-a191-5a599fd58099";
    let snapshots: Vec<_> = seen
        .iter()
        .map(json_of)
        .filter(|e| e["type"] == "turn_item.updated" && e["turnItem"]["id"] == id)
        .map(|e| e["turnItem"]["steps"].clone())
        .collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(
        snapshots[0],
        json!([
            {"id": "step-1", "text": "Inspect package.json", "status": "running"},
            {"id": "step-2", "text": "Inspect tsconfig.json", "status": "pending"},
            {"id": "step-3", "text": "Report completion", "status": "pending"},
        ])
    );
    assert!(
        snapshots[1]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["status"] == "completed")
    );
    session.close().await;
}

#[tokio::test]
async fn web_searches_name_their_query() {
    let replay = codex::replay("web_search");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    let item = last_item(&seen, "exec-f0a0c7db-02b9-449e-9981-9d588f7509ad");
    assert_eq!(item["type"], "web_search");
    assert_eq!(item["status"], "completed");
    assert_eq!(
        item["patterns"],
        json!(["FIFA World Cup 2026 ticket prices official"])
    );
    session.close().await;
}

#[tokio::test]
async fn command_output_streams_into_the_command_item() {
    let replay = codex::replay("command_output_streaming");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    let item = last_item(&seen, "exec-1a2dcd5e-1591-48a8-bb8e-47cb40883d2c");
    assert_eq!(item["type"], "command_execution");
    assert_eq!(item["status"], "completed");
    let output = item["output"].as_str().unwrap();
    assert!(output.contains("stream line 2"), "{output:?}");
    assert!(output.contains("progress 100%"), "{output:?}");
    session.close().await;
}

#[tokio::test]
async fn steering_is_sent_with_the_expected_turn_and_acknowledged() {
    let replay = codex::replay("message_steering");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    session
        .steer_turn(SteerInput {
            provider_turn_id: "turn-1".into(),
            message: TurnMessage {
                message_id: "msg-2".into(),
                text: "Actually, respond with exactly: steering fixture observed".into(),
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let lines = describe_all(&seen);
    assert!(lines.contains(&"steer msg-2 pending".to_string()));
    assert!(lines.contains(&"steer msg-2 completed".to_string()));
    assert!(lines.contains(&"item assistant_message msg_082e3c417c674aca016ab5bdd2530487d08314cbb7d690f5d2 completed: steering fixture observed".to_string()));
    assert_eq!(lines.last().unwrap(), "terminal turn-1 completed");
    let steer = replay
        .script
        .outbound_frames()
        .into_iter()
        .find(|f| f["method"] == "turn/steer")
        .unwrap();
    assert_eq!(
        steer["params"],
        json!({
            "threadId": "01a0d5ed-65ea-7d42-b8e9-d06f045cfa86",
            "expectedTurnId": "01a0d5ed-670e-7032-9a87-707c736491a6",
            "input": [{"type": "text", "text": "Actually, respond with exactly: steering fixture observed"}],
        })
    );
    session.close().await;
}

#[tokio::test]
async fn interrupting_ends_the_turn_as_interrupted() {
    let replay = codex::replay("turn_interrupt");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    session.interrupt_turn("turn-1").await.unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    assert_eq!(
        describe_all(&seen).last().unwrap(),
        "terminal turn-1 interrupted"
    );
    let interrupt = replay
        .script
        .outbound_frames()
        .into_iter()
        .find(|f| f["method"] == "turn/interrupt")
        .unwrap();
    assert_eq!(
        interrupt["params"],
        json!({"threadId": "01a0d5ed-3804-72d0-9a3f-929885a11f32", "turnId": "01a0d5ed-38b3-7a11-9203-bd9650a02764"})
    );
    session.close().await;
}

#[tokio::test]
async fn interrupting_mid_command_also_ends_its_process() {
    let replay = codex::replay("turn_interrupt_mid_tool");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    // Wait until the command is running.
    collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::TurnItemUpdated { turn_item }
            if turn_item.id.starts_with("exec-"))
    })
    .await;
    session.interrupt_turn("turn-1").await.unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let lines = describe_all(&seen);
    assert_eq!(lines.last().unwrap(), "terminal turn-1 interrupted");
    // The command that never finished is settled as interrupted, not left running.
    let command = last_item(&seen, "exec-0ce96e49-aa1c-4bae-b4f8-687a7473017c");
    assert_eq!(command["status"], "interrupted");
    let terminate = replay
        .script
        .outbound_frames()
        .into_iter()
        .find(|f| f["method"] == "thread/backgroundTerminals/terminate")
        .unwrap();
    assert_eq!(terminate["params"]["processId"], "87302");
    session.close().await;
}

/// `usage_limit.ndjson` with `before_error` frames inserted ahead of the failure, and
/// `after_completed` (what the adapter asks once the turn failed) after `turn/completed`; the
/// failure's detail text is replaced.
fn limit_replay(
    before_error: Vec<Value>,
    after_completed: Vec<Value>,
    detail: &str,
) -> CodexReplay {
    let source =
        include_str!("fixtures/codex/usage_limit.ndjson").replace("Try again at 4:15 PM.", detail);
    let mut entries = Vec::new();
    for line in source.lines() {
        if line.contains(r#""label":"error""#) {
            entries.extend(before_error.iter().map(Value::to_string));
        }
        entries.push(line.to_owned());
        if line.contains(r#""label":"turn/completed""#) {
            entries.extend(after_completed.iter().map(Value::to_string));
        }
    }
    CodexReplay::parse(&entries.join("\n"), WORKSPACE).unwrap()
}

fn rate_limits_read(result: Value) -> Vec<Value> {
    vec![
        json!({"type": "expect_outbound", "label": "account/rateLimits/read",
            "frame": {"id": 7, "method": "account/rateLimits/read", "params": {}}}),
        json!({"type": "emit_inbound", "label": "account/rateLimits/read",
            "frame": {"id": 7, "result": result}}),
    ]
}

async fn limit_terminal(replay: &kiln_providers::codex::replay::CodexReplay) -> Value {
    limit_terminal_with_config(replay, Default::default()).await
}

async fn limit_terminal_with_config(
    replay: &kiln_providers::codex::replay::CodexReplay,
    config: kiln_providers::codex::CodexAdapterConfig,
) -> Value {
    let adapter = kiln_providers::codex::CodexAdapter::new(config, codex::launcher(replay));
    let (session, mut events) = adapter
        .open_session(codex::session_input(replay, RuntimeMode::FullAccess))
        .await
        .unwrap();
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    // The run's failure item comes from the terminal (T3's `terminal-failure`), so the adapter
    // publishes none of its own: two would show the failure twice.
    assert!(
        !seen
            .iter()
            .map(json_of)
            .any(|e| e["type"] == "turn_item.updated" && e["turnItem"]["type"] == "error"),
        "the adapter published its own error item"
    );
    let terminal = json_of(seen.last().unwrap());
    assert_eq!(terminal["status"], "failed");
    assert_eq!(terminal["threadDisposition"], "reusable");
    session.close().await;
    terminal["failure"].clone()
}

#[tokio::test]
async fn a_usage_limit_failure_is_classified() {
    // Nothing exhausted and no reset text: the reset stays unknown.
    let replay = limit_replay(
        vec![],
        rate_limits_read(json!({"rateLimits": {"primary": {"usedPercent": 10}}})),
        "Try again later.",
    );
    assert_eq!(
        limit_terminal(&replay).await,
        json!({"class": "usage_limit", "message": "Try again later.", "code": "usageLimitExceeded", "retryable": null})
    );
}

#[tokio::test]
async fn a_pushed_rate_limit_snapshot_supplies_the_reset() {
    let replay = limit_replay(
        vec![
            json!({"type": "emit_inbound", "label": "account/rateLimits/updated",
            "frame": {"method": "account/rateLimits/updated", "params": {"rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 2000000000},
                "secondary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": 2000100000},
            }}}}),
        ],
        vec![],
        "Try again at 4:15 PM.",
    );
    let failure = limit_terminal(&replay).await;
    assert_eq!(failure["resetAt"], "2033-05-19T07:20:00.000Z");
}

#[tokio::test]
async fn a_usage_limit_with_no_snapshot_reads_the_account_for_its_reset() {
    let replay = limit_replay(
        vec![],
        rate_limits_read(json!({
            "rateLimits": {"primary": {"usedPercent": 1}},
            "rateLimitsByLimitId": {"codex": {
                "limitId": "codex",
                "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 2000000000},
            }},
        })),
        "Try again later.",
    );
    let failure = limit_terminal(&replay).await;
    assert_eq!(failure["resetAt"], "2033-05-18T03:33:20.000Z");
}

#[tokio::test]
async fn a_newer_push_wins_over_the_in_flight_account_read() {
    let mut after = rate_limits_read(json!({"rateLimits": {
        "primary": {"usedPercent": 100, "resetsAt": 2000100000}
    }}));
    after[1]["afterMs"] = json!(30);
    after.insert(
        1,
        json!({"type": "emit_inbound", "label": "account/rateLimits/updated",
        "frame": {"method": "account/rateLimits/updated", "params": {"rateLimits": {
            "primary": {"usedPercent": 100, "resetsAt": 2000000000}
        }}}}),
    );
    let replay = limit_replay(vec![], after, "Try again later.");
    let failure = limit_terminal(&replay).await;
    assert_eq!(failure["resetAt"], "2033-05-18T03:33:20.000Z");
}

#[tokio::test]
async fn a_stale_snapshot_falls_back_to_the_message_in_the_providers_zone() {
    let replay = limit_replay(
        vec![],
        rate_limits_read(json!({"rateLimits": {
            "primary": {"usedPercent": 100, "resetsAt": 1600000000}
        }})),
        "Upgrade, or try again at Dec 1st, 2099 12:05 AM.",
    );
    let failure = limit_terminal_with_config(
        &replay,
        kiln_providers::codex::CodexAdapterConfig {
            env: vec![("TZ".into(), "Asia/Dhaka".into())],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(failure["resetAt"], "2099-11-30T18:06:00.000Z");
}

#[tokio::test]
async fn a_reset_reported_after_the_terminal_is_backfilled() {
    let mut after = rate_limits_read(json!({"rateLimits": {
        "primary": {"usedPercent": 100, "resetsAt": 2000000000},
        "secondary": {"usedPercent": 100}
    }}));
    after.push(
        json!({"type": "emit_inbound", "label": "account/rateLimits/updated", "afterMs": 30,
        "frame": {"method": "account/rateLimits/updated", "params": {"rateLimits": {
            "limitId": "codex",
            "secondary": null,
        }}}}),
    );
    let replay = limit_replay(vec![], after, "Try again later.");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    let terminal = json_of(seen.last().unwrap());
    assert!(terminal["failure"].get("resetAt").is_none(), "{terminal}");
    let later = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::UsageLimitResetKnown { .. })
    })
    .await;
    assert_eq!(
        json_of(later.last().unwrap()),
        json!({
            "type": "usage_limit_reset.updated",
            "providerTurnId": "turn-1",
            "resetAt": "2033-05-18T03:33:20.000Z",
        })
    );
    session.close().await;
}

#[tokio::test]
async fn a_sharing_cap_has_no_reset_and_triggers_no_read() {
    let replay = limit_replay(
        vec![
            json!({"type": "emit_inbound", "label": "account/rateLimits/updated",
            "frame": {"method": "account/rateLimits/updated", "params": {"rateLimits": {
                "primary": {"usedPercent": 100, "resetsAt": 2000000000},
            }}}}),
        ],
        vec![],
        "subscription_sharing_usage_limit_exceeded. Try again at Dec 1st, 2099 12:05 AM.",
    );
    let failure = limit_terminal(&replay).await;
    assert_eq!(failure["class"], "usage_limit");
    assert_eq!(failure["code"], "subscription_sharing_usage_limit_exceeded");
    assert!(failure.get("resetAt").is_none(), "{failure}");
}

#[tokio::test]
async fn the_server_exiting_mid_turn_fails_the_turn_and_breaks_the_thread() {
    let replay = codex::replay("process_exit_mid_turn");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    let terminal = json_of(seen.last().unwrap());
    assert_eq!(terminal["status"], json!(TurnStatus::Failed));
    assert_eq!(terminal["failure"]["class"], "transport_error");
    assert_eq!(terminal["failure"]["code"], "process_exit");
    assert_eq!(terminal["threadDisposition"], "broken");
    let after = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::SessionUpdated { .. })
    })
    .await;
    assert_eq!(describe_all(&after).last().unwrap(), "session error");
    session.close().await;
}

#[tokio::test]
async fn a_thread_resumes_on_a_fresh_app_server_after_the_old_one_exits() {
    let replay = codex::replay("provider_thread_resume");
    let prompts = replay.prompts();
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    let native = session.native_thread_id().to_string();
    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    // The recording's runtime exits here; the session notices.
    let stopped = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::SessionUpdated { .. })
    })
    .await;
    assert_eq!(describe_all(&stopped), ["session stopped"]);
    session.close().await;

    let mut input = codex::session_input(&replay, RuntimeMode::FullAccess);
    input.native_thread = NativeThread::Resume(native.clone());
    let (session, mut events) = codex::adapter_for(&replay)
        .open_session(input)
        .await
        .unwrap();
    assert_eq!(session.native_thread_id(), native);
    session
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    assert_eq!(
        describe_all(&seen).last().unwrap(),
        "terminal turn-2 completed"
    );
    let resume = replay
        .script
        .outbound_frames()
        .into_iter()
        .find(|f| f["method"] == "thread/resume")
        .unwrap();
    assert_eq!(resume["params"]["threadId"], native);
    assert_eq!(resume["params"]["excludeTurns"], true);
    session.close().await;
}

#[tokio::test]
async fn closing_a_session_mid_turn_stops_the_turn_and_reports_it() {
    let replay = codex::replay("turn_interrupt");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    session.close().await;
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    assert_eq!(
        describe_all(&seen).last().unwrap(),
        "terminal turn-1 interrupted"
    );
    assert!(
        replay
            .script
            .outbound_frames()
            .iter()
            .any(|f| f["method"] == "turn/interrupt")
    );
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

fn image_at(path: &std::path::Path, mime_type: &str) -> TurnAttachment {
    TurnAttachment {
        kind: "image".into(),
        id: "image-id".into(),
        name: "shot.png".into(),
        mime_type: mime_type.into(),
        path: path.into(),
    }
}

fn message_with(id: &str, text: &str, attachments: Vec<TurnAttachment>) -> TurnMessage {
    TurnMessage {
        message_id: id.into(),
        text: text.into(),
        attachments,
    }
}

/// What Codex is sent for `text` and the [`image_at`] each path.
fn input_with(text: &str, images: &[&std::path::Path]) -> Value {
    let mut text = text.to_owned();
    for path in images {
        text += &format!(
            "\n\n[Attached image \"shot.png\" is saved at: {}]",
            path.display()
        );
    }
    let mut input = vec![json!({"type": "text", "text": text})];
    input.extend(
        images
            .iter()
            .map(|path| json!({"type": "localImage", "path": path})),
    );
    input.into()
}

/// The recording `name`, with `input` expected in its `method` request.
fn replay_expecting(name: &str, method: &str, input: &Value) -> CodexReplay {
    let mut frames = native_fixture(name);
    let request = frames
        .iter_mut()
        .find(|entry| entry["type"] == "expect_outbound" && entry["label"] == method)
        .unwrap();
    request["frame"]["params"]["input"] = input.clone();
    replay_frames(&frames)
}

/// More than fits in one message to Codex as base64 (64 MB), and less than the composer allows.
#[tokio::test]
async fn a_turn_with_fifty_megabytes_of_images_reaches_codex() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..5)
        .map(|n| dir.path().join(format!("{n}.png")))
        .collect();
    for path in &paths {
        std::fs::write(path, PNG).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_len(10 << 20).unwrap();
    }
    let paths: Vec<_> = paths.iter().map(|path| path.as_path()).collect();
    let attachments = paths.iter().map(|path| image_at(path, "image/png"));
    let attachments = attachments.collect();
    let replay = replay_expecting("simple", "turn/start", &input_with("look", &paths));
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(TurnInput {
            provider_turn_id: "turn-1".into(),
            message: message_with("msg-1", "look", attachments),
        })
        .await
        .unwrap();

    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// Codex goes by the contents, so the path is sent whatever the file is called.
#[tokio::test]
async fn an_image_with_the_wrong_type_and_extension_is_steered_to_codex_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shot.jpg");
    std::fs::write(&path, PNG).unwrap();
    let input = input_with("and this", &[&path]);
    let replay = replay_expecting("message_steering", "turn/steer", &input);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();

    session
        .steer_turn(SteerInput {
            provider_turn_id: "turn-1".into(),
            message: message_with("msg-2", "and this", vec![image_at(&path, "image/jpeg")]),
        })
        .await
        .unwrap();

    let seen = describe_all(&collect_turn(&mut events).await);
    assert!(seen.contains(&"steer msg-2 completed".to_string()));
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// `KILN_HOME` may be relative, and Codex runs in the thread's folder, not in Kiln's.
#[tokio::test]
async fn a_relative_attachment_path_is_made_absolute_for_codex() {
    let relative = "tests/fixtures/red.png";
    let input = json!([
        {"type": "text", "text": format!("look\n\n[Attached image \"shot.png\" is saved at: {relative}]")},
        {"type": "localImage", "path": format!("{}/{relative}", env!("CARGO_MANIFEST_DIR"))},
    ]);
    let replay = replay_expecting("simple", "turn/start", &input);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(TurnInput {
            provider_turn_id: "turn-1".into(),
            message: message_with(
                "msg-1",
                "look",
                vec![image_at(relative.as_ref(), "image/png")],
            ),
        })
        .await
        .unwrap();

    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// Codex itself would run the turn and only tell the model.
#[tokio::test]
async fn an_unreadable_image_fails_the_turn_and_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let replay = codex::replay("simple");
    let (session, _events) = codex::open(&replay, RuntimeMode::FullAccess).await;

    for unreadable in [dir.path().join("gone.png"), dir.path().into()] {
        let error = session
            .start_turn(TurnInput {
                provider_turn_id: "turn-1".into(),
                message: message_with("msg-1", "look", vec![image_at(&unreadable, "image/png")]),
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Failed to read attachment 'image-id'"),
            "{error}"
        );
    }
    session.close().await;
}

#[tokio::test]
async fn native_subagent_replay_keeps_child_replies_out_of_the_parent() {
    let replay = codex::replay("subagent_v2");
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let events: Vec<_> = seen.iter().map(json_of).collect();
    assert!(
        events.iter().any(|e| e["type"] == "codex_subagent.updated"
            && e["subagent"]["title"] == "/root/say_hello"
            && e["subagent"]["status"] == "completed"),
        "{events:?}"
    );
}

fn native_fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/tests/fixtures/codex/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn replay_frames(frames: &[Value]) -> CodexReplay {
    let transcript = frames
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    CodexReplay::parse(&transcript, WORKSPACE).unwrap()
}

#[tokio::test]
async fn codex_child_progress_uses_its_running_command_and_replays_early_turn_start() {
    let mut frames = native_fixture("subagent");
    let spawn = frames
        .iter()
        .position(|entry| {
            entry["frame"]["method"] == "item/completed"
                && entry["frame"]["params"]["item"]["tool"] == "spawnAgent"
        })
        .unwrap();
    let child_id = frames[spawn]["frame"]["params"]["item"]["receiverThreadIds"][0].clone();
    let start = frames
        .iter()
        .position(|entry| {
            entry["frame"]["method"] == "turn/started"
                && entry["frame"]["params"]["threadId"] == child_id
        })
        .unwrap();
    let frame = frames.remove(start);
    frames.insert(spawn, frame);

    let replay = replay_frames(&frames);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("root", "message", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    let child_reports: Vec<_> = seen
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::CodexSubagentUpdated { subagent }
                if child_id == subagent.native_thread_id =>
            {
                Some(subagent.as_ref())
            }
            _ => None,
        })
        .collect();
    assert!(child_reports[0].turn.is_none());
    assert!(child_reports.iter().any(|child| {
        child
            .turn
            .as_ref()
            .is_some_and(|turn| turn.status == TurnStatus::Running)
    }));
    assert!(child_reports.iter().any(|child| {
        child
            .progress
            .as_deref()
            .is_some_and(|progress| progress.contains("package.json"))
    }));
    assert!(
        child_reports
            .last()
            .unwrap()
            .result
            .as_deref()
            .unwrap()
            .contains("effect-codex-app-server")
    );
    session.close().await;
}

#[tokio::test]
async fn a_background_codex_child_only_wakes_a_successfully_completed_root() {
    for (root_status, child_status, wake) in [
        (
            "completed",
            "completed",
            Some(kiln_providers::events::ItemStatus::Completed),
        ),
        (
            "completed",
            "failed",
            Some(kiln_providers::events::ItemStatus::Failed),
        ),
        ("failed", "completed", None),
    ] {
        let mut frames = native_fixture("subagent_v2");
        let replay = replay_frames(&frames);
        let root_id = replay.native_thread_id().unwrap();
        let root_end = frames
            .iter()
            .position(|entry| {
                entry["frame"]["method"] == "turn/completed"
                    && entry["frame"]["params"]["threadId"] == root_id
            })
            .unwrap();
        let child_end = frames
            .iter()
            .position(|entry| {
                entry["frame"]["method"] == "turn/completed"
                    && entry["frame"]["params"]["threadId"] != root_id
            })
            .unwrap();
        let mut root_end = frames.remove(root_end);
        root_end["frame"]["params"]["turn"]["status"] = json!(root_status);
        frames[child_end]["frame"]["params"]["turn"]["status"] = json!(child_status);
        frames.insert(child_end, root_end);
        let replay = replay_frames(&frames);
        let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
        session
            .start_turn(turn("root", "message", &replay.prompts()[0]))
            .await
            .unwrap();
        let before = collect_turn(&mut events).await;
        assert!(
            !before
                .iter()
                .any(|event| matches!(event, ProviderEvent::CodexSubagentWake { .. }))
        );
        let after = collect_until(&mut events, |event| {
            matches!(event, ProviderEvent::BackgroundTasksUpdated { tasks } if tasks.is_empty())
        }).await;
        let details: Vec<_> = after
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::CodexSubagentWake { subagent } => {
                    assert_eq!(subagent.title.as_deref(), Some("/root/say_hello"));
                    assert_eq!(subagent.result.as_deref(), Some("Hello."));
                    Some(subagent.status)
                }
                _ => None,
            })
            .collect();
        assert_eq!(details, wake.into_iter().collect::<Vec<_>>());
        replay.script.finished().await.unwrap();
        session.close().await;
    }
}

#[tokio::test]
async fn a_codex_child_that_starts_after_stop_is_interrupted() {
    let mut frames = native_fixture("subagent");
    let root_end = frames
        .iter()
        .rfind(|entry| entry["frame"]["method"] == "turn/completed")
        .unwrap()["frame"]["params"]
        .clone();
    let spawn = frames
        .iter()
        .position(|entry| {
            entry["frame"]["method"] == "item/completed"
                && entry["frame"]["params"]["item"]["tool"] == "spawnAgent"
        })
        .unwrap();
    let child_id = frames[spawn]["frame"]["params"]["item"]["receiverThreadIds"][0].clone();
    let start = frames
        .iter()
        .find(|entry| {
            entry["frame"]["method"] == "turn/started"
                && entry["frame"]["params"]["threadId"] == child_id
        })
        .unwrap()
        .clone();
    frames.truncate(spawn + 1);
    let child_turn = &start["frame"]["params"]["turn"]["id"];
    frames.extend([
        json!({"type": "expect_outbound", "frame": {"id": 7, "method": "turn/interrupt",
            "params": {"threadId": root_end["threadId"], "turnId": root_end["turn"]["id"]}}}),
        json!({"type": "emit_inbound", "frame": {"id": 7, "result": {}}}),
        json!({"type": "emit_inbound", "frame": {"method": "turn/completed", "params": root_end}}),
        start.clone(),
        json!({"type": "expect_outbound", "frame": {"id": 8, "method": "turn/interrupt",
            "params": {"threadId": child_id, "turnId": child_turn}}}),
        json!({"type": "emit_inbound", "frame": {"id": 8, "result": {}}}),
        json!({"type": "emit_inbound", "frame": {"method": "turn/completed",
            "params": {"threadId": child_id, "turn": {"id": child_turn, "status": "interrupted"}}}}),
    ]);
    let replay = replay_frames(&frames);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("root", "message", &replay.prompts()[0]))
        .await
        .unwrap();
    collect_until(&mut events, |event| {
        matches!(event, ProviderEvent::CodexSubagentUpdated { .. })
    })
    .await;
    session.interrupt_turn("root").await.unwrap();
    let mut seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
    while let Some(event) = events.recv().await {
        seen.push(event);
    }
    let reports: Vec<_> = seen
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::CodexSubagentUpdated { subagent } => Some(subagent.as_ref()),
            _ => None,
        })
        .collect();
    assert!(reports.iter().all(|report| report.turn.is_none()));
    assert_eq!(
        reports.last().unwrap().status,
        kiln_providers::events::ItemStatus::Interrupted
    );
}

#[tokio::test]
async fn codex_reads_the_child_model_and_falls_back_to_resume_without_parent_effort() {
    let mut frames = native_fixture("subagent_v2");
    let spawn = frames
        .iter()
        .position(|entry| {
            entry["frame"]["method"] == "item/started"
                && entry["frame"]["params"]["item"]["kind"] == "started"
        })
        .unwrap();
    let child = frames[spawn]["frame"]["params"]["item"]["agentThreadId"].clone();
    frames.splice(spawn + 1..spawn + 1, [
        json!({"type": "expect_outbound", "frame": {"id": 7, "method": "thread/read",
            "params": {"threadId": child, "includeTurns": false}}}),
        json!({"type": "emit_inbound", "frame": {"id": 7, "error": {"code": -32602, "message": "no model"}}}),
        json!({"type": "expect_outbound", "frame": {"id": 8, "method": "thread/resume",
            "params": {"threadId": child, "excludeTurns": true}}}),
        json!({"type": "emit_inbound", "frame": {"id": 8, "result": {"thread": {"id": child}, "model": "child-model"}}}),
    ]);
    for entry in &mut frames {
        if entry["type"] == "expect_outbound" && entry["frame"]["method"] == "turn/start" {
            entry["frame"]["params"]["effort"] = json!("high");
            entry["frame"]["params"]["collaborationMode"]["settings"]["reasoning_effort"] =
                json!("high");
        }
    }
    let replay = replay_frames(&frames);
    let mut input = codex::session_input(&replay, RuntimeMode::FullAccess);
    input.model_selection = input.model_selection.with_option(
        "reasoningEffort",
        kiln_providers::models::OptionValue::Text("high".into()),
    );
    let (session, mut events) = codex::adapter(&replay).open_session(input).await.unwrap();
    session
        .start_turn(turn("root", "message", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_until(&mut events, |event| matches!(
        event, ProviderEvent::CodexSubagentUpdated { subagent } if subagent.model.as_deref() == Some("child-model")
    )).await;
    assert!(seen.iter().all(|event| match event {
        ProviderEvent::CodexSubagentUpdated { subagent } => subagent.effort.is_none(),
        _ => true,
    }));
    replay.script.finished().await.unwrap();
    if !seen
        .iter()
        .any(|event| matches!(event, ProviderEvent::TurnTerminal(_)))
    {
        let _ = collect_turn(&mut events).await;
    }
    session.close().await;
}

#[tokio::test]
async fn stopping_a_later_root_turn_leaves_an_earlier_turns_child_running() {
    let source = native_fixture("subagent_continue");
    let child_start = source
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry["frame"]["method"] == "turn/started")
        .nth(1)
        .unwrap()
        .0;
    let first_root_end = source
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry["frame"]["method"] == "turn/completed")
        .nth(1)
        .unwrap()
        .0;
    let second_start = source
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry["frame"]["method"] == "turn/started")
        .nth(2)
        .unwrap()
        .0;
    let second_end = source
        .iter()
        .rev()
        .find(|entry| entry["frame"]["method"] == "turn/completed")
        .unwrap()
        .clone();
    let mut frames = source[..=child_start].to_vec();
    frames.extend_from_slice(&source[first_root_end..=second_start]);
    let root = &second_end["frame"]["params"];
    let child = &source[child_start]["frame"]["params"];
    frames.extend([
        json!({"type": "expect_outbound", "frame": {"id": 9, "method": "turn/interrupt",
            "params": {"threadId": root["threadId"], "turnId": root["turn"]["id"]}}}),
        json!({"type": "emit_inbound", "frame": {"id": 9, "result": {}}}),
        second_end,
        // The child's turn is interrupted only when the session itself closes.
        json!({"type": "expect_outbound", "frame": {"id": 10, "method": "turn/interrupt",
            "params": {"threadId": child["threadId"], "turnId": child["turn"]["id"]}}}),
        json!({"type": "emit_inbound", "frame": {"id": 10, "result": {}}}),
    ]);
    let replay = replay_frames(&frames);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("root-1", "message-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let first = collect_turn(&mut events).await;
    assert!(first.iter().any(
        |event| matches!(event, ProviderEvent::CodexSubagentUpdated { subagent }
        if subagent.turn.as_ref().is_some_and(|turn| turn.status == TurnStatus::Running))
    ));
    session
        .start_turn(turn("root-2", "message-2", &replay.prompts()[1]))
        .await
        .unwrap();
    session.interrupt_turn("root-2").await.unwrap();
    let second = collect_turn(&mut events).await;
    assert!(
        !second
            .iter()
            .any(|event| matches!(event, ProviderEvent::CodexSubagentUpdated { .. }))
    );
    session.close().await;
    replay.script.finished().await.unwrap();
}

#[tokio::test]
async fn a_codex_childs_settings_can_clear_its_effort_and_replace_its_model() {
    let mut frames = native_fixture("subagent_continue");
    let spawn = frames
        .iter()
        .position(|entry| {
            entry["frame"]["method"] == "item/completed"
                && entry["frame"]["params"]["item"]["tool"] == "spawnAgent"
        })
        .unwrap();
    let child = frames[spawn]["frame"]["params"]["item"]["receiverThreadIds"][0].clone();
    frames.insert(
        spawn + 1,
        json!({"type": "emit_inbound", "frame": {
            "method": "thread/settings/updated", "params": {
                "threadId": child, "threadSettings": {"model": "updated-child", "effort": null},
            }
        }}),
    );
    let replay = replay_frames(&frames);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("root-1", "message-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let first = collect_turn(&mut events).await;
    let reports: Vec<_> = first
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::CodexSubagentUpdated { subagent } => Some(subagent.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(reports[0].effort.as_deref(), Some("medium"));
    assert_eq!(
        reports.last().unwrap().model.as_deref(),
        Some("updated-child")
    );
    assert!(reports.last().unwrap().effort.is_none());
    session
        .start_turn(turn("root-2", "message-2", &replay.prompts()[1]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}

#[tokio::test]
async fn a_new_model_and_effort_ride_the_next_turn_start() {
    use kiln_providers::models::{ModelSelection, OptionValue};
    let path = format!(
        "{}/tests/fixtures/codex/multi_turn.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let lines: Vec<String> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut entry: Value = serde_json::from_str(line).unwrap();
            if entry["type"] == "expect_outbound" && entry["frame"]["id"] == 8 {
                let params = &mut entry["frame"]["params"];
                params["model"] = json!("gpt-6.2-sol");
                params["effort"] = json!("high");
                params["collaborationMode"]["settings"] =
                    json!({"model": "gpt-6.2-sol", "reasoning_effort": "high"});
            }
            entry.to_string()
        })
        .collect();
    let replay = CodexReplay::parse(&lines.join("\n"), WORKSPACE).unwrap();
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    session
        .apply_model_selection(
            ModelSelection::new("gpt-6.2-sol")
                .with_option("reasoningEffort", OptionValue::Text("high".into())),
        )
        .await
        .unwrap();
    session
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// Codex's `delivery: "async"` question (T3 `CodexAdapterV2.test.ts`), spliced into a recorded
/// turn as Codex would send it: started, streamed, then completed with its choices.
#[tokio::test]
async fn an_async_question_is_offered_as_choices_answered_by_message() {
    let mut frames = native_fixture("simple");
    let done = frames
        .iter()
        .position(|entry| entry["frame"]["method"] == "turn/completed")
        .unwrap();
    let thread = frames[done]["frame"]["params"]["threadId"].clone();
    let turn_id = frames[done]["frame"]["params"]["turn"]["id"].clone();
    let item = json!({
        "type": "agentMessage",
        "id": "async-question-item",
        "text": "Which branch?",
        "delivery": "async",
        "questions": [{"title": "Which branch?", "options": ["main", "dev"]}],
    });
    let inbound = |method: &str, params: Value| json!({"type": "emit_inbound", "label": method, "frame": {"method": method, "params": params}});
    let asked = [
        inbound(
            "item/started",
            json!({"threadId": thread, "turnId": turn_id, "item": item}),
        ),
        inbound(
            "item/agentMessage/delta",
            json!({"threadId": thread, "turnId": turn_id,
                "itemId": "async-question-item", "delta": "Which branch?"}),
        ),
        inbound(
            "item/completed",
            json!({"threadId": thread, "turnId": turn_id, "item": item}),
        ),
    ];
    frames.splice(done..done, asked);

    let replay = replay_frames(&frames);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen: Vec<Value> = collect_turn(&mut events)
        .await
        .iter()
        .map(json_of)
        .collect();
    replay.script.finished().await.unwrap();
    session.close().await;

    let requests: Vec<_> = seen
        .iter()
        .filter(|e| e["type"] == "runtime_request.updated")
        .collect();
    assert_eq!(requests.len(), 1, "{seen:?}");
    assert_eq!(
        requests[0]["runtimeRequest"]["id"],
        "async:async-question-item"
    );
    assert_eq!(requests[0]["runtimeRequest"]["status"], "pending");

    let asked: Vec<_> = seen
        .iter()
        .filter(|e| e["turnItem"]["type"] == "user_input_request")
        .collect();
    assert_eq!(asked.len(), 1, "{seen:?}");
    let asked = &asked[0]["turnItem"];
    assert_eq!(asked["responseMode"], "message");
    assert_eq!(
        asked["questions"],
        json!([{"id": "0", "header": "Question", "question": "Which branch?",
            "options": [{"label": "main", "description": ""}, {"label": "dev", "description": ""}],
            "multiSelect": false}])
    );
    // The question is the item: its text is not also a reply.
    assert!(
        !seen
            .iter()
            .any(|e| e["turnItem"]["text"] == "Which branch?"),
        "{seen:?}"
    );
}

#[tokio::test]
async fn an_async_message_without_choices_streams_and_keeps_its_delivery() {
    let mut frames = native_fixture("simple");
    for entry in &mut frames {
        if let Some(item) = entry.pointer_mut("/frame/params/item")
            && item["type"] == "agentMessage"
        {
            item["delivery"] = json!("async");
        }
    }
    let replay = replay_frames(&frames);
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen: Vec<Value> = collect_turn(&mut events)
        .await
        .iter()
        .map(json_of)
        .collect();
    replay.script.finished().await.unwrap();
    session.close().await;
    let replies: Vec<_> = seen
        .iter()
        .filter(|e| e["turnItem"]["type"] == "assistant_message")
        .collect();
    assert!(replies.len() > 2, "{seen:?}");
    assert!(
        replies.iter().all(|e| e["turnItem"]["delivery"] == "async"),
        "{replies:?}"
    );
}

/// The `thread/fork` frames of T3's `thread_fork_native_prior_turn` recording, after the
/// handshake of the `simple` one.
fn fork_replay(refused_first: bool) -> CodexReplay {
    let simple = std::fs::read_to_string(format!(
        "{}/tests/fixtures/codex/simple.ndjson",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    // The header, `initialize`, `initialized` and `config/read`.
    let mut lines: Vec<String> = simple.lines().take(6).map(str::to_owned).collect();
    let start: Value = serde_json::from_str(
        simple
            .lines()
            .find(|line| line.contains("\"method\":\"thread/start\""))
            .unwrap(),
    )
    .unwrap();
    let mut params = start["frame"]["params"].clone();
    // Kiln's own: the thread id in the agent's shell, as for `thread/start`.
    params["config"]["shell_environment_policy.set.T3CODE_THREAD_ID"] = json!("thread-1");
    params["threadId"] = json!(SOURCE);
    params["excludeTurns"] = json!(true);
    params["lastTurnId"] = json!(FIRST_TURN);
    let mut id = 3;
    let mut call = |method: &str, params: &Value, reply: Value| {
        lines.push(
            json!({"type": "expect_outbound", "label": method,
                "frame": {"id": id, "method": method, "params": params}})
            .to_string(),
        );
        let mut frame = reply;
        frame["id"] = json!(id);
        lines.push(json!({"type": "emit_inbound", "label": method, "frame": frame}).to_string());
        id += 1;
    };
    if refused_first {
        call(
            "thread/fork",
            &params,
            json!({"error": {"code": -32600, "message": "session is archived"}}),
        );
        call(
            "thread/unarchive",
            &json!({"threadId": SOURCE}),
            json!({"result": {}}),
        );
    }
    call(
        "thread/fork",
        &params,
        json!({"result": {"thread": {"id": FORK, "forkedFromId": SOURCE}}}),
    );
    CodexReplay::parse(&lines.join("\n"), WORKSPACE).expect("transcript parses")
}

const SOURCE: &str = "019dd6ba-2681-7bf0-b051-141b0cbcbb27";
const FORK: &str = "019dd6ba-47b7-7092-8688-9cf7fe5f6498";
const FIRST_TURN: &str = "019dd6ba-268b-7f82-8f4c-9fde0edcfd55";

async fn opens_a_fork(replay: CodexReplay) {
    let mut input = codex::session_input(&replay, RuntimeMode::FullAccess);
    input.title = None;
    input.native_thread = NativeThread::Fork {
        source: SOURCE.into(),
        through: FIRST_TURN.into(),
        id: "ours".into(),
    };
    let (session, _events) = codex::adapter(&replay).open_session(input).await.unwrap();
    // Codex names the new thread itself.
    assert_eq!(session.native_thread_id(), FORK);
    replay.script.finished().await.unwrap();
    session.close().await;
}

#[tokio::test]
async fn a_fork_branches_the_source_through_its_boundary_turn() {
    opens_a_fork(fork_replay(false)).await;
}

#[tokio::test]
async fn an_archived_source_is_unarchived_and_forked_again() {
    opens_a_fork(fork_replay(true)).await;
}
