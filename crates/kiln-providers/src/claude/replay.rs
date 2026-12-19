//! Replays T3's recorded Claude transcripts (protocol `claude-agent-sdk.query`) against the
//! raw CLI adapter. Those fixtures sit at the Agent SDK boundary, so SDK-layer entries are
//! translated to the CLI frames the SDK would have exchanged (fa800c2:docs/reference/providers.md §7.3):
//!
//! | fixture entry                      | raw CLI step                                              |
//! |------------------------------------|-----------------------------------------------------------|
//! | `expect_outbound query.open`       | a launch whose argv carries the recorded options          |
//! | (implicit)                         | the `initialize` control request, answered with a canned reply |
//! | `expect_outbound prompt.offer`     | a stdin line equal to the recorded `SDKUserMessage`       |
//! | `emit_inbound permission.request`  | `control_request {subtype:"can_use_tool", …}`             |
//! | `expect_outbound permission.response` | `control_response {subtype:"success", response}`       |
//! | `expect_outbound query.interrupt`  | `control_request {subtype:"interrupt"}`, answered success  |
//! | other `emit_inbound` frames        | verbatim (they are CLI stdout lines)                      |
//! | `runtime_exit`                     | EOF                                                       |

use serde_json::{Map, Value, json};

use crate::error::{ProviderError, Result};
use crate::replay::{ReplayScript, ReplayStep, Transcript, TranscriptEntry};
use crate::transport::LaunchSpec;

pub struct ClaudeReplay {
    pub transcript: Transcript,
    pub script: ReplayScript,
}

impl ClaudeReplay {
    pub fn parse(ndjson: &str, workspace: &str) -> Result<Self> {
        let transcript = Transcript::parse(ndjson, workspace)?;
        if transcript.protocol != "claude-agent-sdk.query" {
            return Err(ProviderError::Protocol(format!(
                "not a Claude Agent SDK transcript: {}",
                transcript.protocol
            )));
        }
        let steps = translate(&transcript.entries)?;
        let script = ReplayScript::new(steps, Box::new(answer_initialize));
        Ok(Self { transcript, script })
    }

    /// The Claude session id the recording used (`metadata.nativeSessionId`).
    pub fn native_session_id(&self) -> String {
        self.transcript.metadata["nativeSessionId"]
            .as_str()
            .unwrap_or("00000000-0000-4000-8000-000000000000")
            .to_string()
    }

    /// The prompts the recording offered, in order.
    pub fn prompts(&self) -> Vec<String> {
        self.transcript.metadata["prompts"]
            .as_array()
            .map(|p| {
                p.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The models a canned `initialize` reply reports (shape from `claude` 2.1.332, fa800c2:docs/reference/providers.md §2.4).
pub fn canned_initialize_response() -> Value {
    json!({
        "commands": [],
        "agents": [],
        "output_style": "default",
        "available_output_styles": ["default"],
        "models": [
            {"value": "default", "displayName": "Default (recommended)", "description": "Use the default model"},
            {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5",
             "supportsEffort": true, "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
             "supportsAdaptiveThinking": true, "supportsFastMode": true, "supportsAutoMode": true, "supportsThinkingOff": false},
            {"value": "haiku", "resolvedModel": "claude-haiku-5-5", "displayName": "Haiku 5.5",
             "supportsEffort": false, "supportsAdaptiveThinking": false}
        ],
        "account": {},
        "pid": 1,
        "claude_code_version": "2.1.332",
        "current_permission_mode": "default"
    })
}

fn answer_initialize(frame: &Value) -> Option<Value> {
    (frame["type"] == "control_request" && frame["request"]["subtype"] == "initialize").then(|| {
        json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": frame["request_id"],
                "response": canned_initialize_response(),
            }
        })
    })
}

fn translate(entries: &[TranscriptEntry]) -> Result<Vec<ReplayStep>> {
    let mut steps = Vec::new();
    let mut permission_ids = Vec::<String>::new();
    for entry in entries {
        match entry {
            TranscriptEntry::TranscriptStart { .. } => {}
            TranscriptEntry::RuntimeExit { .. } => steps.push(ReplayStep::Exit),
            TranscriptEntry::EmitInbound {
                label,
                frame,
                after_ms,
            } => {
                let label = label.clone().unwrap_or_default();
                let frame = if frame["type"] == "permission.request" {
                    let request_id = format!("replay-permission-{}", permission_ids.len() + 1);
                    permission_ids.push(request_id.clone());
                    can_use_tool_request(&request_id, frame)
                } else {
                    frame.clone()
                };
                steps.push(ReplayStep::Emit {
                    label,
                    frame,
                    after_ms: after_ms.unwrap_or(0),
                });
            }
            TranscriptEntry::ExpectOutbound { label, frame } => {
                let label = label.clone().unwrap_or_default();
                let kind = frame["type"].as_str().unwrap_or_default();
                let step = match kind {
                    "query.open" => {
                        let options = frame["options"].clone();
                        ReplayStep::Launch {
                            label,
                            check: Box::new(move |spec| check_launch(&options, spec)),
                        }
                    }
                    "prompt.offer" => {
                        let mut message = frame["message"].clone();
                        // Prompt uuids differ on every run (the TS harness ignores them too).
                        if let Some(map) = message.as_object_mut() {
                            map.insert("uuid".into(), json!("<optional>"));
                        }
                        ReplayStep::Expect {
                            label,
                            frame: message,
                            reply: None,
                        }
                    }
                    "permission.response" => {
                        let request_id = permission_ids.last().cloned().ok_or_else(|| {
                            ProviderError::Protocol(format!("{label} without a permission request"))
                        })?;
                        ReplayStep::Expect {
                            label,
                            frame: json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "success",
                                    "request_id": request_id,
                                    "response": frame["result"],
                                }
                            }),
                            reply: None,
                        }
                    }
                    "query.interrupt" => {
                        control_expectation(label, json!({"subtype": "interrupt"}))
                    }
                    "query.set_model" => control_expectation(
                        label,
                        json!({"subtype": "set_model", "model": frame["model"]}),
                    ),
                    "query.set_permission_mode" => control_expectation(
                        label,
                        json!({"subtype": "set_permission_mode", "mode": frame["mode"]}),
                    ),
                    other => {
                        return Err(ProviderError::Protocol(format!(
                            "{label}: SDK frame {other} has no CLI equivalent"
                        )));
                    }
                };
                steps.push(step);
            }
        }
    }
    Ok(steps)
}

fn control_expectation(label: String, request: Value) -> ReplayStep {
    ReplayStep::Expect {
        label,
        frame: json!({"type": "control_request", "request_id": "<any>", "request": request}),
        reply: Some(json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": "<request_id>", "response": {}}
        })),
    }
}

/// The CLI request the SDK turned into a `canUseTool` call (`processControlRequest`).
fn can_use_tool_request(request_id: &str, frame: &Value) -> Value {
    let options = &frame["options"];
    let mut request = Map::new();
    request.insert("subtype".into(), json!("can_use_tool"));
    request.insert("tool_name".into(), frame["toolName"].clone());
    request.insert("input".into(), frame["input"].clone());
    for (sdk, cli) in [
        ("suggestions", "permission_suggestions"),
        ("blockedPath", "blocked_path"),
        ("decisionReason", "decision_reason"),
        ("title", "title"),
        ("displayName", "display_name"),
        ("description", "description"),
        ("toolUseID", "tool_use_id"),
        ("agentID", "agent_id"),
    ] {
        if let Some(value) = options.get(sdk) {
            request.insert(cli.into(), value.clone());
        }
    }
    json!({"type": "control_request", "request_id": request_id, "request": request})
}

/// Checks that the argv carries every recorded `query.open` option (`stableClaudeQueryOptions`).
fn check_launch(options: &Value, spec: &LaunchSpec) -> std::result::Result<(), String> {
    let args = &spec.args;
    let value_of = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let expect = |flag: &str, want: Option<String>| -> std::result::Result<(), String> {
        let got = value_of(flag);
        if got == want {
            Ok(())
        } else {
            Err(format!("{flag}: expected {want:?}, got {got:?}"))
        }
    };
    let text = |key: &str| options[key].as_str().map(String::from);

    expect("--model", text("model"))?;
    expect("--permission-mode", text("permissionMode"))?;
    expect("--session-id", text("sessionId"))?;
    expect("--resume", text("resume"))?;
    let tools = match &options["tools"] {
        Value::Array(list) => Some(
            list.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(","),
        ),
        Value::Object(_) => Some("default".into()),
        _ => None,
    };
    expect("--tools", tools)?;
    let skip = args
        .iter()
        .any(|a| a == "--allow-dangerously-skip-permissions");
    if skip != (options["allowDangerouslySkipPermissions"] == true) {
        return Err(format!(
            "--allow-dangerously-skip-permissions present: {skip}"
        ));
    }
    if let Some(allowed) = options["allowedTools"].as_array() {
        let got = value_of("--allowedTools").unwrap_or_default();
        let got: Vec<&str> = got.split(',').collect();
        for tool in allowed.iter().filter_map(Value::as_str) {
            if !got.contains(&tool) {
                return Err(format!("--allowedTools lacks {tool}"));
            }
        }
    }
    let settings = value_of("--settings").and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let want_settings = options.get("settings").cloned();
    if settings != want_settings {
        return Err(format!(
            "--settings: expected {want_settings:?}, got {settings:?}"
        ));
    }
    for unsupported in ["resumeSessionAt", "forkSession"] {
        if options.get(unsupported).is_some() {
            return Err(format!(
                "{unsupported} is not supported by the CLI adapter yet"
            ));
        }
    }
    Ok(())
}
