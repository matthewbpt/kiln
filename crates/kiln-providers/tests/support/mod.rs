#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kiln_providers::claude::replay::ClaudeReplay;
use kiln_providers::claude::{ClaudeAdapter, ClaudeAdapterConfig};
use kiln_providers::events::ProviderEvent;
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{
    EventStream, InteractionMode, NativeThread, OpenSessionInput, ProviderAdapter, ProviderSession,
    RuntimeMode, RuntimePolicy, TurnInput, TurnMessage,
};
use serde_json::Value;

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
        resume_session_at: None,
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
            ..Default::default()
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
/// The context measurements the turn reported, in order (`tokenUsage` of each turn update).
pub fn token_usages(events: &[ProviderEvent]) -> Vec<Value> {
    let mut usages: Vec<Value> = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::TurnUpdated { turn } if turn.token_usage.is_some() => {
                Some(serde_json::to_value(turn.token_usage.as_ref()).unwrap())
            }
            _ => None,
        })
        .collect();
    // An update about something else repeats the last measurement.
    usages.dedup();
    usages
}

pub fn describe_all(events: &[ProviderEvent]) -> Vec<String> {
    events.iter().filter_map(describe).collect()
}

pub fn describe(event: &ProviderEvent) -> Option<String> {
    let v = serde_json::to_value(event).unwrap();
    let s = |v: &Value| v.as_str().unwrap_or("-").to_string();
    Some(match v["type"].as_str().unwrap() {
        "provider_session.updated" => format!("session {}", s(&v["session"]["status"])),
        // Context measurements are checked on their own (`token_usages`).
        "turn_token_usage.updated" => return None,
        "provider_turn.updated" if !v["turn"]["tokenUsage"].is_null() => return None,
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
                "compaction" => format!(
                    ": {} {}→{}",
                    s(&item["title"]),
                    item["beforeTokenCount"],
                    item["afterTokenCount"]
                ),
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

// ---- Codex ----------------------------------------------------------------------------

pub mod codex {
    use super::*;
    use kiln_providers::codex::replay::{CodexReplay, SocketReplay};
    use kiln_providers::codex::socket::SocketLauncher;
    use kiln_providers::codex::{CodexAdapter, CodexAdapterConfig};
    use kiln_providers::transport::Launcher;

    /// Plays the replay over standard input and output or, in a test binary named `*_socket`,
    /// through the production launcher and a real Unix socket.
    pub fn launcher(replay: &CodexReplay) -> Arc<dyn Launcher> {
        if env!("CARGO_CRATE_NAME").ends_with("_socket") {
            let codex = SocketReplay(replay.script.clone());
            Arc::new(SocketLauncher::new(Arc::new(codex)))
        } else {
            Arc::new(replay.script.clone())
        }
    }

    pub fn replay(name: &str) -> CodexReplay {
        let path = format!(
            "{}/tests/fixtures/codex/{name}.ndjson",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        CodexReplay::parse(&text, WORKSPACE).expect("transcript parses")
    }

    pub fn adapter(replay: &CodexReplay) -> CodexAdapter {
        CodexAdapter::new(CodexAdapterConfig::default(), launcher(replay))
    }

    /// A second adapter sharing the replay script, as a restarted server would see it.
    pub fn adapter_for(replay: &CodexReplay) -> CodexAdapter {
        adapter(replay)
    }

    /// The session input the recording was made with.
    pub fn session_input(replay: &CodexReplay, runtime_mode: RuntimeMode) -> OpenSessionInput {
        let mut input = super::session_input(NativeThread::start_new(), policy(runtime_mode));
        input.model_selection = ModelSelection::new(replay.model());
        input.append_system_prompt = None;
        input.title = Some(format!("Replay fixture: {}", replay.scenario()));
        input
    }

    pub async fn open(
        replay: &CodexReplay,
        runtime_mode: RuntimeMode,
    ) -> (Box<dyn ProviderSession>, EventStream) {
        adapter(replay)
            .open_session(session_input(replay, runtime_mode))
            .await
            .expect("session opens")
    }
}
