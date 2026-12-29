//! The Claude adapter driven through T3's recorded transcripts (replay transport).

mod support;

use kiln_providers::claude::AUTH_FAILURE_MESSAGE;
use kiln_providers::events::{ApprovalDecision, ProviderEvent, RequestKind, TurnItemKind};
use kiln_providers::provider::{
    InteractionMode, NativeThread, ProviderAdapter, RuntimeMode, RuntimePolicy,
    RuntimeRequestResponse, SteerInput, TurnMessage,
};
use serde_json::json;
use support::*;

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
            // The reply names the model that ran.
            "turn turn-1 running",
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

#[tokio::test]
async fn a_turn_reports_how_full_the_context_window_is() {
    let replay = replay("simple");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompt = &replay.prompts()[0];

    session
        .start_turn(turn("turn-1", "msg-1", prompt))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    session.close().await;

    // The assistant snapshot is the first measurement; the window is unknown until the result
    // names it (`modelUsage.<model>.contextWindow`), which also carries the final output count.
    let usages = token_usages(&seen);
    assert_eq!(
        usages,
        [
            json!({"usedTokens": 11_797, "maxTokens": null, "inputTokens": 11_796,
                   "cachedInputTokens": 9455, "outputTokens": 1, "reasoningOutputTokens": 0,
                   "promptCacheTtlMs": 3_600_000}),
            json!({"usedTokens": 11_797, "maxTokens": 200_000, "inputTokens": 11_796,
                   "cachedInputTokens": 9455, "outputTokens": 1, "reasoningOutputTokens": 0,
                   "promptCacheTtlMs": 3_600_000}),
        ]
    );
}

#[tokio::test]
async fn the_next_turn_starts_with_the_window_the_last_result_named() {
    let replay = replay("multi_turn");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();
    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    session
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    let second = collect_turn(&mut events).await;
    session.close().await;

    let usages = token_usages(&second);
    assert!(!usages.is_empty());
    assert!(
        usages
            .iter()
            .all(|usage| usage["maxTokens"].as_u64().is_some())
    );
}

#[tokio::test]
async fn a_rate_limit_event_updates_the_session_window() {
    // `simple` with the warning frame the CLI sends near a limit (`rate_limit_info` carries the
    // bucket, its 0-1 utilization and the reset in epoch seconds).
    let replay = replay("rate_limit_windows");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    session.close().await;

    let windows: Vec<_> = seen
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::UsageLimitsUpdated { windows } => {
                Some(serde_json::to_value(windows).unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        windows,
        [
            json!([{"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": 80.0,
                 "resetsAtEpochSecs": 1_790_000_000, "windowDurationMins": 300}])
        ]
    );
}

#[tokio::test]
async fn second_turn_reuses_the_same_process() {
    let replay = replay("multi_turn");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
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
            // The reply names the model that ran.
            "turn turn-1 running".into(),
            "item assistant_message msg_018QDgm81Jgo5XonK3Bm8dEc:text:0 completed: first fixture turn complete".into(),
            "terminal turn-1 completed".into(),
        ]
    );
    assert_eq!(
        describe_all(&second),
        [
            "turn turn-2 running".to_string(),
            format!("item user_message user:msg-2 completed: {}", prompts[1]),
            // The reply names the model that ran.
            "turn turn-2 running".into(),
            "item assistant_message msg_01PifXzuLoccLsnMjRC9hXJ8:text:0 completed: second fixture turn complete".into(),
            "terminal turn-2 completed".into(),
        ]
    );
    assert_eq!(replay.script.launches().len(), 1);
    session.close().await;
}

#[tokio::test]
async fn a_restarted_session_resumes_the_native_thread() {
    let replay = replay("multi_turn_restart");
    let prompts = replay.prompts();
    let session_id = replay.native_session_id();

    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    // The recorded process exits after the first turn.
    let exit = collect_until(&mut events, |e| {
        describe(e).as_deref() == Some("session stopped")
    })
    .await;
    assert_eq!(describe_all(&exit), ["session stopped"]);
    session.close().await;

    let input = session_input(
        NativeThread::Resume(session_id.clone()),
        policy(RuntimeMode::FullAccess),
    );
    let (resumed, mut events) = adapter(&replay).open_session(input).await.unwrap();
    assert_eq!(resumed.native_thread_id(), session_id);
    resumed
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    let second = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    assert_eq!(
        describe_all(&second),
        [
            "session starting".to_string(),
            "session ready".into(),
            "turn turn-2 running".into(),
            format!("item user_message user:msg-2 completed: {}", prompts[1]),
            // The reply names the model that ran.
            "turn turn-2 running".into(),
            "item assistant_message msg_01CiTVsN2HCfqr6Ge166z8hv:text:0 completed: second fixture turn complete".into(),
            "terminal turn-2 completed".into(),
        ]
    );
    let launches = replay.script.launches();
    assert_eq!(launches.len(), 2);
    assert!(
        launches[1]
            .args
            .windows(2)
            .any(|w| w == ["--resume", session_id.as_str()])
    );
    assert!(!launches[1].args.iter().any(|a| a == "--session-id"));
    resumed.close().await;
}

fn is_pending_request(event: &ProviderEvent) -> bool {
    describe(event).is_some_and(|d| d.starts_with("request ") && d.ends_with(" pending"))
}

#[tokio::test]
async fn declined_write_is_denied_and_the_reply_streams() {
    let replay = replay("tool_call_denied_write");
    let (session, mut events) = open(&replay, RuntimeMode::ApprovalRequired).await;
    let prompt = &replay.prompts()[0];

    session
        .start_turn(turn("turn-1", "msg-1", prompt))
        .await
        .unwrap();
    let before = collect_until(&mut events, is_pending_request).await;
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: "toolu_016StH6rgvnkDxU2MWt46gYE".into(),
            decision: Some(ApprovalDecision::Decline),
            ..Default::default()
        })
        .await
        .unwrap();
    let after = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let file = "/tmp/claude-replay-tool_call_denied_write/.claude-denied-write.txt";
    assert_eq!(
        describe_all(&before)[2..],
        [
            "turn turn-1 running".to_string(),
            format!("item user_message user:msg-1 completed: {prompt}"),
            format!("item file_change toolu_016StH6rgvnkDxU2MWt46gYE running: {file}"),
            "request toolu_016StH6rgvnkDxU2MWt46gYE file-change pending".into(),
        ]
    );
    assert_eq!(
        describe_all(&after),
        [
            "item approval_request toolu_016StH6rgvnkDxU2MWt46gYE:request waiting: file-change .claude-denied-write.txt",
            "request toolu_016StH6rgvnkDxU2MWt46gYE file-change resolved",
            "item approval_request toolu_016StH6rgvnkDxU2MWt46gYE:request completed: file-change .claude-denied-write.txt",
            &format!("item file_change toolu_016StH6rgvnkDxU2MWt46gYE failed: {file}"),
            "item assistant_message msg_011Cf3qYNcr3jSaN9m685qT7:text:0 completed: write permission denied",
            "terminal turn-1 completed",
        ]
    );
    // The reply streamed: partial snapshots preceded the completed one.
    let partials: Vec<String> = after
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                TurnItemKind::AssistantMessage {
                    text,
                    streaming: true,
                    ..
                } => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(
        partials.len() > 1,
        "expected streamed deltas, got {partials:?}"
    );
    assert_eq!(partials.last().unwrap(), "write permission denied");
    session.close().await;
}

#[tokio::test]
async fn streamed_usage_follows_the_message_start_and_its_deltas() {
    let replay = replay("tool_call_denied_write");
    let (session, mut events) = open(&replay, RuntimeMode::ApprovalRequired).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let mut seen = collect_until(&mut events, is_pending_request).await;
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: "toolu_016StH6rgvnkDxU2MWt46gYE".into(),
            decision: Some(ApprovalDecision::Decline),
            ..Default::default()
        })
        .await
        .unwrap();
    seen.extend(collect_turn(&mut events).await);
    session.close().await;

    // The first request starts at 3 + 7,276 + 14,316 input and 8 output tokens
    // (`message_start`); deltas then raise the output, never the input.
    let usages = token_usages(&seen);
    assert_eq!(usages[0]["inputTokens"], 21_595);
    assert_eq!(usages[0]["outputTokens"], 8);
    let outputs: Vec<u64> = usages
        .iter()
        .map(|usage| usage["outputTokens"].as_u64().unwrap())
        .collect();
    assert!(outputs.iter().any(|output| *output > 8), "{outputs:?}");
    assert!(
        usages
            .iter()
            .all(|usage| usage["usedTokens"].as_u64().unwrap() >= 21_595)
    );
}

#[tokio::test]
async fn accepted_write_runs_and_the_turn_completes() {
    let replay = replay("claude_auto_mode_unavailable");
    let (session, mut events) = open(&replay, RuntimeMode::Auto).await;
    let prompt = &replay.prompts()[0];

    session
        .start_turn(turn("turn-1", "msg-1", prompt))
        .await
        .unwrap();
    collect_until(&mut events, is_pending_request).await;
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: "toolu_01Ava4V88jxB18rLpkfqjgqx".into(),
            decision: Some(ApprovalDecision::Accept),
            ..Default::default()
        })
        .await
        .unwrap();
    let after = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let lines = describe_all(&after);
    assert_eq!(
        lines[1],
        "request toolu_01Ava4V88jxB18rLpkfqjgqx file-change resolved"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("item file_change toolu_01Ava4V88jxB18rLpkfqjgqx completed: "))
    );
    assert_eq!(
        lines[lines.len() - 2..],
        [
            "item assistant_message msg_011ChQYsQW2bEE4DRxsCGeWJ:text:0 completed: auto mode fixture written",
            "terminal turn-1 completed",
        ]
    );
    let resolved = after.iter().find_map(|e| match e {
        ProviderEvent::RuntimeRequestUpdated { runtime_request } => Some(runtime_request.clone()),
        _ => None,
    });
    assert_eq!(resolved.unwrap().decision, Some(ApprovalDecision::Accept));
    session.close().await;
}

#[tokio::test]
async fn interrupt_before_any_output_ends_the_turn_interrupted() {
    let replay = replay("turn_interrupt");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    session.interrupt_turn("turn-1").await.unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let lines = describe_all(&seen);
    assert_eq!(lines.last().unwrap(), "terminal turn-1 interrupted");
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("terminal")).count(),
        1
    );
    let written = replay.script.outbound_frames();
    assert_eq!(
        written.last().unwrap()["request"],
        json!({"subtype": "interrupt"})
    );
    // The recorded process exits after the interrupt, which ends the session.
    let exit = collect_until(&mut events, |e| {
        describe(e).as_deref() == Some("session stopped")
    })
    .await;
    assert_eq!(describe_all(&exit), ["session stopped"]);
    assert_eq!(
        session
            .interrupt_turn("turn-1")
            .await
            .unwrap_err()
            .to_string(),
        "the provider session has closed"
    );
    session.close().await;
}

#[tokio::test]
async fn interrupt_mid_tool_interrupts_the_running_command() {
    let replay = replay("turn_interrupt_mid_tool");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let before = collect_until(&mut events, |e| {
        describe(e).is_some_and(|d| d.starts_with("item command_execution"))
    })
    .await;
    session.interrupt_turn("turn-1").await.unwrap();
    let after = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let command =
        r#"node -e "console.log('interrupt fixture tool started'); setTimeout(() => {}, 30000)""#;
    let before = describe_all(&before);
    assert!(before[before.len() - 2].starts_with(
        "item reasoning msg_0134LoSqmeAtmiGfT8XBAnc4:thinking:0 completed: The user wants me to run"
    ));
    assert_eq!(
        before.last().unwrap(),
        &format!("item command_execution toolu_01FAyzzWN34naNJKvPcD7B1D running: {command}")
    );
    assert_eq!(
        describe_all(&after),
        [
            format!("item command_execution toolu_01FAyzzWN34naNJKvPcD7B1D interrupted: {command}"),
            "terminal turn-1 interrupted".into(),
        ]
    );
    session.close().await;
}

#[tokio::test]
async fn steering_joins_the_running_turn() {
    let replay = replay("message_steering");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    session
        .steer_turn(SteerInput {
            provider_turn_id: "turn-1".into(),
            message: TurnMessage {
                message_id: "msg-2".into(),
                text: prompts[1].clone(),
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    assert_eq!(
        describe_all(&seen)[2..],
        [
            "turn turn-1 running".to_string(),
            format!("item user_message user:msg-1 completed: {}", prompts[0]),
            "steer msg-2 pending".into(),
            format!("item user_message user:msg-2 completed: {}", prompts[1]),
            // The steer aborts the first reply's stream; Claude carries on in the same turn.
            // This 0.2.111 recording echoes no prompt uuids, so the steer completes with it.
            // The reply names the model that ran.
            "turn turn-1 running".into(),
            "item assistant_message msg_01Cjp5MnmN6F7wwrzNss9zVW:text:0 completed: steering fixture observed".into(),
            "steer msg-2 completed".into(),
            "terminal turn-1 completed".into(),
        ]
    );
    let steer = &replay.script.outbound_frames()[2];
    assert_eq!(steer["priority"], "next");
    assert!(steer["uuid"].is_string());
    session.close().await;
}

#[tokio::test]
async fn authentication_error_result_fails_the_turn_and_the_next_one_recovers() {
    let replay = replay("claude_result_is_error");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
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

    let failure = first.iter().find_map(|e| match e {
        ProviderEvent::TurnTerminal(t) => t.failure.clone(),
        _ => None,
    });
    assert_eq!(failure.unwrap().message, AUTH_FAILURE_MESSAGE);
    let first = describe_all(&first);
    assert_eq!(
        first[first.len() - 2..],
        [
            "item assistant_message 7f28a402-6d4c-491e-abbb-2b3c231a06f0:text:0 completed: Failed to authenticate. API Error: 401 Invalid authentication credentials",
            "terminal turn-1 failed provider_error api_error_401",
        ]
    );
    assert_eq!(
        describe_all(&second).last().unwrap(),
        "terminal turn-2 completed"
    );
    session.close().await;
}

#[tokio::test]
async fn rate_limited_result_is_a_usage_limit_failure() {
    let replay = replay("usage_limit");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let lines = describe_all(&seen);
    assert_eq!(
        lines.last().unwrap(),
        "terminal turn-1 failed usage_limit api_error_429"
    );
    // The run's single failure item is made from the terminal, not by the adapter.
    assert!(!lines.iter().any(|line| line.starts_with("item error")));
    session.close().await;
}

/// ORC5: the subscription's 5-hour limit. The rejected `rate_limit_event` (and the synthetic
/// assistant's `api_error_params`) name the reset; the failure carries it as T3's does
/// (`ClaudeAdapterV2.ts:13098-13180`), so the thread can show when the limit lifts.
#[tokio::test]
async fn a_session_limit_fails_the_turn_with_its_reset_time() {
    let replay = replay("claude_session_limit");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!("{seen:#?}");
    };
    let failure = terminal.failure.as_ref().expect("a failure");
    assert_eq!(
        serde_json::to_value(failure).unwrap(),
        json!({
            "class": "usage_limit",
            "message": "Claude API rate limit reached. Try again later.",
            "code": "api_error_429",
            "retryable": true,
            "resetAt": "2026-12-03T16:40:00.000Z",
        })
    );
    session.close().await;
}

#[tokio::test]
async fn web_search_and_tool_search_become_typed_tool_items() {
    let replay = replay("web_search");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let lines = describe_all(&seen);
    assert!(
        lines.contains(
            &"item dynamic_tool toolu_01KGz7z4A7CtpkSnPyMCS7EP completed: ToolSearch".to_string()
        ),
        "{lines:#?}"
    );
    assert!(
        lines.contains(&"item web_search toolu_011fKbh9ER69cDiCCpp93oRG completed".to_string()),
        "{lines:#?}"
    );
    assert!(lines[lines.len() - 2].starts_with("item assistant_message msg_01Cu2HWhZV3Mp5ukA4H97kP7:text:0 completed: web search fixture complete"));
    assert_eq!(lines.last().unwrap(), "terminal turn-1 completed");
    session.close().await;
}

/// Hand-built from the `ClaudeAdapterV2.test.ts` AskUserQuestion / ExitPlanMode cases: no
/// recorded Claude transcript covers plan mode.
#[tokio::test]
async fn plan_mode_questions_withdrawals_and_proposed_plan() {
    let replay = replay("claude_plan_questions");
    let input = session_input(
        NativeThread::Start(replay.native_session_id()),
        RuntimePolicy {
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Plan,
        },
    );
    let (session, mut events) = adapter(&replay).open_session(input).await.unwrap();

    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let asked = collect_until(&mut events, is_pending_request).await;
    let mut answers = serde_json::Map::new();
    answers.insert(
        "Choose a deployment target".into(),
        json!(["Production", "Staging"]),
    );
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: "toolu_question_1".into(),
            answers: Some(answers),
            ..Default::default()
        })
        .await
        .unwrap();
    let rest = collect_turn(&mut events).await;

    let question = asked.iter().find_map(|e| match e {
        ProviderEvent::RuntimeRequestUpdated { runtime_request } => Some(runtime_request.kind),
        _ => None,
    });
    assert_eq!(question, Some(RequestKind::UserInput));
    assert_eq!(
        describe_all(&rest),
        [
            "item user_input_request toolu_question_1:request waiting",
            "request toolu_question_1 user_input resolved",
            "item user_input_request toolu_question_1:request completed",
            "item command_execution toolu_bash_1 running: ls deploy/",
            "request toolu_bash_1 command pending",
            "item approval_request toolu_bash_1:request waiting: command ls deploy/",
            // The CLI withdrew the Bash request.
            "request toolu_bash_1 command cancelled",
            "item approval_request toolu_bash_1:request cancelled: command ls deploy/",
            "item proposed_plan toolu_exit_plan_1:plan completed: # Deployment plan\n\nValidate every region before promotion.",
            "item command_execution toolu_bash_1 completed: ls deploy/",
            "terminal turn-1 completed",
        ]
    );
    let questions = rest.iter().find_map(|e| match e {
        ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
            TurnItemKind::UserInputRequest { questions, .. } => Some(questions.clone()),
            _ => None,
        },
        _ => None,
    });
    let questions = questions.unwrap();
    assert_eq!(questions[0].id, "Choose a deployment target");
    assert_eq!(questions[0].header, "Target");
    assert!(questions[0].multi_select);
    assert_eq!(questions[0].options[1].label, "Staging");

    // Leaving plan mode switches Claude's permission mode live.
    session
        .apply_runtime_policy(policy(RuntimeMode::ApprovalRequired))
        .await
        .unwrap();
    replay.script.finished().await.unwrap();
    session.close().await;
}

#[tokio::test]
async fn models_come_from_the_initialize_reply() {
    let replay = replay("simple");
    let (session, _events) = open(&replay, RuntimeMode::FullAccess).await;

    let models = serde_json::to_value(session.models()).unwrap();
    // `default` is Claude Code's pointer at its default model and is skipped.
    assert_eq!(
        models,
        json!([
            {"slug": "opus", "name": "Opus 5.5", "isCustom": false, "capabilities": {"optionDescriptors": [
                {"type": "select", "id": "effort", "label": "Reasoning", "options": [
                    {"id": "default", "label": "Default", "isDefault": true},
                    {"id": "low", "label": "Low"},
                    {"id": "medium", "label": "Medium"},
                    {"id": "high", "label": "High"},
                    {"id": "xhigh", "label": "Extra High"},
                    {"id": "max", "label": "Max"}
                ]}
            ]}},
            {"slug": "haiku", "name": "Haiku 5.5", "isCustom": false, "capabilities": {"optionDescriptors": []}}
        ])
    );
    session.close().await;
}

/// Hand-built: a Cancel answer interrupts Claude, so its `aborted_tools` result must end the
/// turn even while a steer is still unread.
#[tokio::test]
async fn cancelling_an_approval_during_a_steer_ends_the_turn_interrupted() {
    let replay = replay("claude_steer_then_cancel");
    let (session, mut events) = open(&replay, RuntimeMode::ApprovalRequired).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    session
        .steer_turn(SteerInput {
            provider_turn_id: "turn-1".into(),
            message: TurnMessage {
                message_id: "msg-2".into(),
                text: prompts[1].clone(),
                ..Default::default()
            },
        })
        .await
        .unwrap();
    collect_until(&mut events, is_pending_request).await;
    session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: "toolu_cancel_1".into(),
            decision: Some(ApprovalDecision::Cancel),
            ..Default::default()
        })
        .await
        .unwrap();
    let after = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    assert_eq!(
        describe_all(&after)[1..],
        [
            "request toolu_cancel_1 command resolved",
            "item approval_request toolu_cancel_1:request completed: command make deploy",
            "item command_execution toolu_cancel_1 interrupted: make deploy",
            "steer msg-2 cancelled",
            "terminal turn-1 interrupted",
        ]
    );
    session.close().await;
}

/// Hand-built: `terminal_reason` can fail a turn under a `success` envelope (`terminalResultError`).
#[tokio::test]
async fn a_failing_terminal_reason_fails_a_success_result() {
    let replay = replay("claude_prompt_too_long");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();

    let Some(ProviderEvent::TurnTerminal(terminal)) = seen.last() else {
        panic!("no terminal")
    };
    let failure = terminal.failure.clone().unwrap();
    assert_eq!(
        describe_all(&seen).last().unwrap(),
        "terminal turn-1 failed provider_error prompt_too_long"
    );
    assert_eq!(
        failure.message,
        "Claude stopped: the prompt exceeds the model's context window. Run /compact or start a new thread."
    );
    session.close().await;
}

/// `simple` with its one expected prompt replaced, so the replay checks the exact stdin frame.
fn replay_expecting(content: serde_json::Value) -> kiln_providers::claude::replay::ClaudeReplay {
    let path = format!(
        "{}/tests/fixtures/claude/simple.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(path).unwrap();
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
            if entry["label"] == "prompt.offer:1" {
                entry["frame"]["message"]["message"]["content"] = content.clone();
            }
            entry.to_string()
        })
        .collect();
    kiln_providers::claude::replay::ClaudeReplay::parse(&lines.join("\n"), WORKSPACE).unwrap()
}

const PNG_1X1: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
];

#[tokio::test]
async fn a_message_with_attachments_reaches_claude_as_image_blocks_and_saved_paths() {
    use base64::Engine as _;
    use kiln_providers::provider::{TurnAttachment, TurnInput};
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("shot.png");
    let notes = dir.path().join("notes.txt");
    std::fs::write(&image, PNG_1X1).unwrap();
    std::fs::write(&notes, "hello").unwrap();
    let replay = replay_expecting(json!([
        {"type": "image", "source": {"type": "base64", "media_type": "image/png",
            "data": base64::engine::general_purpose::STANDARD.encode(PNG_1X1)}},
        {"type": "text", "text": format!(
            "what is this?\n\n[Attached image \"shot.png\" is saved at: {}]\n\n[Attached file \"notes.txt\" is saved at: {}]",
            image.display(), notes.display())},
    ]));
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;

    session
        .start_turn(TurnInput {
            provider_turn_id: "turn-1".into(),
            message: TurnMessage {
                message_id: "msg-1".into(),
                text: "what is this?".into(),
                attachments: vec![
                    TurnAttachment {
                        kind: "image".into(),
                        id: "t-1".into(),
                        name: "shot.png".into(),
                        mime_type: "image/png".into(),
                        path: image,
                    },
                    TurnAttachment {
                        kind: "file".into(),
                        id: "t-2".into(),
                        name: "notes.txt".into(),
                        mime_type: "text/plain".into(),
                        path: notes,
                    },
                ],
            },
        })
        .await
        .unwrap();
    collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// A `/compact` turn (captured from `claude` 2.1.333): the CLI reports `status: compacting`, then
/// a `compact_boundary` with the token counts, a synthetic summary message and an empty result.
/// The turn shows one compaction item (T3's `compaction`, `ClaudeAdapterV2.ts:12162`) and the
/// session goes on to the next turn.
#[tokio::test]
async fn a_compaction_shows_as_one_item_and_the_session_goes_on() {
    let replay = replay("claude_compact");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    session
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    let compacted = collect_turn(&mut events).await;
    let items: Vec<String> = describe_all(&compacted)
        .into_iter()
        .filter(|d| d.starts_with("item compaction") || d.starts_with("terminal"))
        .collect();
    assert_eq!(
        items,
        [
            "item compaction 2942b456-7ed8-4aea-8ac1-6c202232b4b6 running: Compacting context null→null",
            "item compaction 2942b456-7ed8-4aea-8ac1-6c202232b4b6 completed: Context compacted 39299→10686",
            "terminal turn-2 completed",
        ]
    );
    // The summary Claude continues from is not a message of the transcript.
    assert!(
        !describe_all(&compacted)
            .iter()
            .any(|d| d.contains("being continued"))
    );
    // After compacting, the context holds what the boundary says is left.
    assert_eq!(
        token_usages(&compacted).last().unwrap()["usedTokens"],
        10_686
    );

    session
        .start_turn(turn("turn-3", "msg-3", &prompts[2]))
        .await
        .unwrap();
    let after = collect_turn(&mut events).await;
    assert_eq!(
        describe_all(&after).last().unwrap(),
        "terminal turn-3 completed"
    );
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// Waits for the adapter to ask for a turn of its own, and says what it asked with.
async fn wake_requested(events: &mut kiln_providers::provider::EventStream) -> serde_json::Value {
    let seen = collect_until(events, |e| matches!(e, ProviderEvent::WakeRequested { .. })).await;
    serde_json::to_value(seen.last().unwrap()).unwrap()
}

/// T3's `claude_background_task_wake` recording: a background Bash finishes after the turn
/// that started it, and Claude starts a turn on its own (`task_notification`, then `init`,
/// assistant, result). The adapter asks for a turn to carry it, which replays what Claude
/// already said without writing a prompt, and the session then takes the next user turn.
#[tokio::test]
async fn a_background_task_finishing_after_the_turn_starts_a_wake_turn() {
    let replay = replay("claude_background_task_wake");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    let first = collect_turn(&mut events).await;
    assert_eq!(
        describe_all(&first).last().unwrap(),
        "terminal turn-1 completed"
    );

    let wake = wake_requested(&mut events).await;
    assert_eq!(
        wake["notice"],
        json!({
            "source": {"kind": "command"},
            "outcome": "completed",
            "summary": "Command \"Background sleep test\" finished (exit 0)",
        })
    );
    assert_eq!(
        wake["detail"],
        "Background command \"Background sleep test\" completed (exit code 0)"
    );

    session
        .start_wake_turn(turn("turn-2", "msg-2", ""))
        .await
        .unwrap();
    let woke = collect_turn(&mut events).await;
    let woke = describe_all(&woke);
    assert!(woke.contains(&"turn turn-2 running".to_owned()), "{woke:?}");
    assert!(
        woke.iter()
            .any(|d| d.starts_with("item assistant_message") && d.ends_with("completed: WAKE_DONE")),
        "{woke:?}"
    );
    assert!(
        !woke.iter().any(|d| d.starts_with("item user_message")),
        "{woke:?}"
    );
    assert_eq!(woke.last().unwrap(), "terminal turn-2 completed");

    session
        .start_turn(turn("turn-3", "msg-3", &prompts[1]))
        .await
        .unwrap();
    let after = describe_all(&collect_turn(&mut events).await);
    assert!(
        after.iter().any(|d| d.ends_with("completed: USER_REPLY")),
        "{after:?}"
    );
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// T3's `claude_background_monitor_wake`: a Monitor's stream ends after its turn. The wake
/// names the monitor (told from a background shell by the tool that started it).
#[tokio::test]
async fn a_monitor_ending_after_the_turn_starts_a_wake_turn() {
    let replay = replay("claude_background_monitor_wake");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    let wake = wake_requested(&mut events).await;
    assert_eq!(
        wake["notice"],
        json!({
            "source": {"kind": "monitor"},
            "outcome": "completed",
            "summary": "Monitor \"Background monitor test\" finished",
        })
    );
    // The recording ends with Claude's exit right after the wake.
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// T3's `claude_background_wake_before_queued_prompt`: background subagents report back both
/// between turns (a wake of its own) and while a prompt waits in Claude's queue, where Claude
/// runs the wake first. That wake's result is not the prompt turn's end.
#[tokio::test]
async fn a_wake_run_ahead_of_a_queued_prompt_does_not_end_the_prompts_turn() {
    let replay = replay("claude_background_wake_before_queued_prompt");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();
    let last_text = |events: &[ProviderEvent]| {
        describe_all(events)
            .into_iter()
            .rev()
            .find(|d| d.starts_with("item assistant_message"))
            .unwrap()
    };

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    assert!(last_text(&collect_turn(&mut events).await).ends_with("LAUNCHED"));
    wake_requested(&mut events).await;
    session
        .start_wake_turn(turn("wake-1", "msg-w1", ""))
        .await
        .unwrap();
    let woke = collect_turn(&mut events).await;
    assert!(last_text(&woke).ends_with("A_REPORTED"));
    assert_eq!(
        describe_all(&woke).last().unwrap(),
        "terminal wake-1 completed"
    );

    session
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    assert!(last_text(&collect_turn(&mut events).await).ends_with("B_STOPPED"));

    session
        .start_turn(turn("turn-3", "msg-3", &prompts[2]))
        .await
        .unwrap();
    let third = collect_turn(&mut events).await;
    assert!(
        last_text(&third).ends_with("RESUMED"),
        "{:?}",
        describe_all(&third)
    );
    assert_eq!(
        describe_all(&third).last().unwrap(),
        "terminal turn-3 completed"
    );

    session
        .start_turn(turn("turn-4", "msg-4", &prompts[3]))
        .await
        .unwrap();
    assert!(last_text(&collect_turn(&mut events).await).ends_with("ALL_DONE"));
    replay.script.finished().await.unwrap();
    session.close().await;
}

#[tokio::test]
async fn a_new_model_reaches_the_running_cli_with_set_model() {
    use kiln_providers::models::{ModelSelection, OptionValue};
    let path = format!(
        "{}/tests/fixtures/claude/multi_turn.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let set_model = r#"{"type":"expect_outbound","label":"query.set_model","frame":{"type":"query.set_model","model":"claude-opus-5-5"}}"#;
    let lines: Vec<String> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .flat_map(|line| {
            let before = line
                .contains(r#""label":"prompt.offer:2""#)
                .then(|| set_model.to_string());
            before.into_iter().chain([line.to_string()])
        })
        .collect();
    let replay =
        kiln_providers::claude::replay::ClaudeReplay::parse(&lines.join("\n"), WORKSPACE).unwrap();
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();

    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    // Options are launch arguments, so changing them takes a new process.
    let with_effort = ModelSelection::new("claude-opus-5-5")
        .with_option("effort", OptionValue::Text("high".into()));
    assert!(matches!(
        session.apply_model_selection(with_effort).await,
        Err(kiln_providers::error::ProviderError::Unsupported { .. })
    ));
    session
        .apply_model_selection(ModelSelection::new("claude-opus-5-5"))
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
