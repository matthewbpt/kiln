#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use t3_providers::claude::replay::ClaudeReplay;
use t3_providers::claude::{ClaudeAdapter, ClaudeAdapterConfig};
use t3_providers::events::ProviderEvent;
use t3_providers::models::ModelSelection;
use t3_providers::provider::{
    EventStream, InteractionMode, NativeThread, OpenSessionInput, ProviderAdapter, ProviderSession,
    RuntimeMode, RuntimePolicy, TurnInput, TurnMessage,
};

pub const WORKSPACE: &str = "/tmp/t3r-replay-workspace";

pub fn replay(name: &str) -> ClaudeReplay {
    let path = format!(
        "{}/tests/fixtures/claude/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    ClaudeReplay::parse(&text, WORKSPACE).expect("transcript parses")
}

pub fn policy(runtime_mode: RuntimeMode) -> RuntimePolicy {
    RuntimePolicy {
        runtime_mode,
        interaction_mode: InteractionMode::Default,
    }
}

pub fn session_input(
    native_thread: NativeThread,
    runtime_policy: RuntimePolicy,
) -> OpenSessionInput {
    OpenSessionInput {
        thread_id: "thread-1".into(),
        cwd: PathBuf::from(WORKSPACE),
        model_selection: ModelSelection::new("claude-sonnet-4-6"),
        runtime_policy,
        native_thread,
        mcp: None,
        additional_directories: vec![],
        append_system_prompt: Some("T3 runtime instructions".into()),
        title: None,
    }
}

pub fn adapter(replay: &ClaudeReplay) -> ClaudeAdapter {
    ClaudeAdapter::new(
        ClaudeAdapterConfig::default(),
        Arc::new(replay.script.clone()),
    )
}

pub async fn open(
    replay: &ClaudeReplay,
    runtime_mode: RuntimeMode,
) -> (Box<dyn ProviderSession>, EventStream) {
    let input = session_input(
        NativeThread::Start(replay.native_session_id()),
        policy(runtime_mode),
    );
    adapter(replay)
        .open_session(input)
        .await
        .expect("session opens")
}

pub fn turn(turn_id: &str, message_id: &str, text: &str) -> TurnInput {
    TurnInput {
        provider_turn_id: turn_id.into(),
        message: TurnMessage {
            message_id: message_id.into(),
            text: text.into(),
        },
    }
}

/// Collects events up to and including the first one `stop` accepts.
pub async fn collect_until(
    events: &mut EventStream,
    stop: impl Fn(&ProviderEvent) -> bool,
) -> Vec<ProviderEvent> {
    let mut seen = Vec::new();
    let wait = async {
        while let Some(event) = events.recv().await {
            let done = stop(&event);
            seen.push(event);
            if done {
                return true;
            }
        }
        false
    };
    let finished = tokio::time::timeout(Duration::from_secs(10), wait).await;
    match finished {
        Ok(true) => seen,
        _ => panic!(
            "stop condition never reached; saw:\n{}",
            describe_all(&seen).join("\n")
        ),
    }
}

pub async fn collect_turn(events: &mut EventStream) -> Vec<ProviderEvent> {
    collect_until(events, |e| matches!(e, ProviderEvent::TurnTerminal(_))).await
}

/// One line per event, ignoring intermediate streaming snapshots.
pub fn describe_all(events: &[ProviderEvent]) -> Vec<String> {
    events.iter().filter_map(describe).collect()
}

pub fn describe(event: &ProviderEvent) -> Option<String> {
    let v = serde_json::to_value(event).unwrap();
    let s = |v: &Value| v.as_str().unwrap_or("-").to_string();
    Some(match v["type"].as_str().unwrap() {
        "provider_session.updated" => format!("session {}", s(&v["session"]["status"])),
        "provider_turn.updated" => {
            format!("turn {} {}", s(&v["turn"]["id"]), s(&v["turn"]["status"]))
        }
        "turn_item.updated" => {
            let item = &v["turnItem"];
            if item["streaming"] == true {
                return None;
            }
            let detail = match item["type"].as_str().unwrap() {
                "user_message" | "assistant_message" | "reasoning" => {
                    format!(": {}", s(&item["text"]))
                }
                "command_execution" => format!(": {}", s(&item["input"])),
                "file_change" => format!(": {}", s(&item["fileName"])),
                "dynamic_tool" => format!(": {}", s(&item["toolName"])),
                "proposed_plan" => format!(": {}", s(&item["markdown"])),
                "approval_request" => {
                    format!(": {} {}", s(&item["requestKind"]), s(&item["prompt"]))
                }
                "error" => format!(
                    ": {} {}",
                    s(&item["failure"]["class"]),
                    s(&item["failure"]["code"])
                ),
                _ => String::new(),
            };
            format!(
                "item {} {} {}{detail}",
                s(&item["type"]),
                s(&item["id"]),
                s(&item["status"])
            )
        }
        "runtime_request.updated" => {
            let r = &v["runtimeRequest"];
            format!(
                "request {} {} {}",
                s(&r["id"]),
                s(&r["kind"]),
                s(&r["status"])
            )
        }
        "steer.updated" => format!("steer {} {}", s(&v["messageId"]), s(&v["status"])),
        "turn.terminal" => {
            let failure = if v["failure"].is_null() {
                String::new()
            } else {
                format!(
                    " {} {}",
                    s(&v["failure"]["class"]),
                    s(&v["failure"]["code"])
                )
            };
            format!(
                "terminal {} {}{failure}",
                s(&v["providerTurnId"]),
                s(&v["status"])
            )
        }
        other => other.to_string(),
    })
}
