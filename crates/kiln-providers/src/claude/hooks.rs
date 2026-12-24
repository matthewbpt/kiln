//! What Claude Code's hooks say of a CLI that runs a Terminal thread, as the events adapters emit.
//!
//! [`settings`] has the CLI post its hooks to Kiln; a [`HookReader`] follows one launch and turns
//! each payload into [`Step`]s. It knows nothing of runs: it names the turns itself, and says when
//! one starts. Payloads were recorded from Claude Code 2.1.358; fields and events it does not know
//! are ignored.

use std::time::Duration;

use serde_json::{Map, Value, json};

use super::turn::{tool_item_kind, tool_result_text};
use crate::events::{
    FailureClass, ItemStatus, ProviderEvent, ProviderFailure, ThreadDisposition, TurnItem,
    TurnItemKind, TurnStatus, TurnTerminal,
};
use crate::provider::HookEndpoint;

/// The hooks that can begin a turn, so Kiln may hold their answer ([`HookEndpoint::hold`]).
const HELD: [&str; 3] = ["UserPromptSubmit", "PreCompact", "PreToolUse"];
/// The hooks that only report.
const REPORTING: [&str; 6] = [
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "StopFailure",
    "PostCompact",
    "SessionEnd",
];
/// How long the CLI waits for an answer that Kiln does not hold.
const REPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// How much longer than Kiln holds an answer the CLI waits for it.
const HOLD_MARGIN: Duration = Duration::from_secs(2);

/// The `hooks` of the settings for one launch. If Kiln refuses a hook, is gone or takes too long,
/// Claude carries on.
pub(super) fn settings(endpoint: &HookEndpoint) -> Map<String, Value> {
    let hook = |timeout: Duration| {
        json!([{"hooks": [{
            "type": "http",
            "url": endpoint.url,
            "headers": {"Authorization": endpoint.authorization_header},
            "timeout": timeout.as_secs(),
        }]}])
    };
    let held = HELD.map(|event| (event, endpoint.hold + HOLD_MARGIN));
    let reporting = REPORTING.map(|event| (event, REPORT_TIMEOUT));
    held.into_iter()
        .chain(reporting)
        .map(|(event, timeout)| (event.to_owned(), hook(timeout)))
        .collect()
}

/// What a hook means for the thread, to be carried out in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// The CLI begins a turn. Events that name `provider_turn_id` follow.
    StartTurn {
        provider_turn_id: String,
        native_thread_id: String,
        /// What the user typed.
        prompt: String,
    },
    /// The running turn read another message.
    Steer {
        provider_turn_id: String,
        text: String,
    },
    Event(Box<ProviderEvent>),
}

struct Turn {
    id: String,
    native_thread_id: String,
    /// Claude's id for the prompt; every hook of the turn carries it.
    prompt_id: Option<String>,
    replies: usize,
    compactions: usize,
    /// The compaction item still open.
    compacting: Option<TurnItem>,
    /// The turn is a `/compact` the user typed, so it ends with the compaction.
    only_compacts: bool,
}

/// Follows one launch of the CLI through its hooks.
#[derive(Default)]
pub struct HookReader {
    turn: Option<Turn>,
    /// The turn that ended last. Another program's Stop hook can have Claude carry on with it.
    last: Option<Turn>,
    /// Typed while a turn ran. Claude reads them at the turn's next tool result; what is left
    /// when it ends becomes a turn of its own, which no prompt hook announces.
    queued: Vec<String>,
}

fn text(payload: &Value, key: &str) -> Option<String> {
    payload[key].as_str().map(str::to_owned)
}

impl HookReader {
    /// Reads one hook's payload. Payloads must come in the order the CLI sent them.
    pub fn read(&mut self, payload: &Value) -> Vec<Step> {
        let mut out = Vec::new();
        // A subagent's own work, not the thread's turn.
        if payload["agent_id"].is_string() {
            return out;
        }
        let manual = payload["trigger"] == "manual";
        match payload["hook_event_name"].as_str().unwrap_or_default() {
            "UserPromptSubmit" => {
                let Some(prompt) = text(payload, "prompt") else {
                    return out;
                };
                match &self.turn {
                    Some(turn)
                        if turn.prompt_id.is_some()
                            && turn.prompt_id == text(payload, "prompt_id") =>
                    {
                        self.queued.push(prompt);
                    }
                    _ => {
                        // One taken back from the queue is typed again, or was dropped.
                        self.queued.clear();
                        self.start(payload, prompt, &mut out);
                    }
                }
            }
            "PreToolUse" => {
                self.follow_queue(payload, &mut out);
                self.tool(payload, ItemStatus::Running, None, &mut out);
            }
            "PostToolUse" => {
                self.follow_queue(payload, &mut out);
                let output = &payload["tool_response"];
                self.tool(payload, ItemStatus::Completed, Some(output), &mut out);
                self.steer(&mut out);
            }
            "PostToolUseFailure" => {
                self.follow_queue(payload, &mut out);
                let output = &payload["error"];
                self.tool(payload, ItemStatus::Failed, Some(output), &mut out);
                self.steer(&mut out);
            }
            "Stop" => {
                self.follow_queue(payload, &mut out);
                self.reply(payload, &mut out);
                self.end(TurnStatus::Completed, None, &mut out);
            }
            "StopFailure" => {
                self.follow_queue(payload, &mut out);
                let message = text(payload, "last_assistant_message")
                    .or_else(|| text(payload, "error_details"))
                    .unwrap_or_else(|| "Claude ended the turn with an error.".into());
                let failure = failure(FailureClass::ProviderError, message, text(payload, "error"));
                self.end(TurnStatus::Failed, Some(failure), &mut out);
            }
            "PreCompact" => {
                if manual {
                    let prompt = match payload["custom_instructions"].as_str() {
                        Some(more) if !more.is_empty() => format!("/compact {more}"),
                        _ => "/compact".into(),
                    };
                    self.start(payload, prompt, &mut out);
                }
                if let Some(turn) = &mut self.turn {
                    turn.only_compacts = manual;
                    turn.compactions += 1;
                    let id = format!("{}:compaction:{}", turn.id, turn.compactions);
                    let mut item = turn.item(id, ItemStatus::Running, compaction());
                    item.title = Some("Compacting context".into());
                    turn.compacting = Some(item.clone());
                    out.push(event(item));
                }
            }
            "PostCompact" => {
                let Some(turn) = &mut self.turn else {
                    return out;
                };
                if let Some(mut item) = turn.compacting.take() {
                    item.status = ItemStatus::Completed;
                    item.title = Some("Context compacted".into());
                    out.push(event(item));
                }
                if turn.only_compacts {
                    self.end(TurnStatus::Completed, None, &mut out);
                }
            }
            // Also `/clear` and `/resume`, after which the CLI goes on with another session.
            "SessionEnd" => {
                self.queued.clear();
                self.end(TurnStatus::Interrupted, None, &mut out);
            }
            _ => {}
        }
        out
    }

    /// The CLI is gone. `crashed`: neither the user nor Kiln ended it.
    pub fn exited(&mut self, crashed: bool) -> Vec<Step> {
        let mut out = Vec::new();
        let (status, failure) = if crashed {
            let message = "Claude Code exited before the turn finished.".into();
            let code = Some("process_exit".into());
            let failure = failure(FailureClass::TransportError, message, code);
            (TurnStatus::Failed, Some(failure))
        } else {
            (TurnStatus::Interrupted, None)
        };
        self.end(status, failure, &mut out);
        out
    }

    /// Begins a turn. One still open is over: a hook was missed, or the user pressed Esc, which
    /// fires none.
    fn start(&mut self, payload: &Value, prompt: String, out: &mut Vec<Step>) {
        self.end(TurnStatus::Interrupted, None, out);
        let turn = Turn {
            id: format!("provider-turn:claude-terminal:{}", uuid::Uuid::new_v4()),
            native_thread_id: text(payload, "session_id").unwrap_or_default(),
            prompt_id: text(payload, "prompt_id"),
            replies: 0,
            compactions: 0,
            compacting: None,
            only_compacts: false,
        };
        out.push(Step::StartTurn {
            provider_turn_id: turn.id.clone(),
            native_thread_id: turn.native_thread_id.clone(),
            prompt,
        });
        self.turn = Some(turn);
    }

    /// Work on a prompt no hook announced: Claude took up what was queued, all of it at once.
    fn follow_queue(&mut self, payload: &Value, out: &mut Vec<Step>) {
        let prompt_id = text(payload, "prompt_id");
        let latest = self.turn.as_ref().or(self.last.as_ref());
        if !self.queued.is_empty() && latest.is_some_and(|turn| turn.prompt_id != prompt_id) {
            let prompt = std::mem::take(&mut self.queued).join("\n");
            self.start(payload, prompt, out);
        }
    }

    /// The turn a hook belongs to: the open one, or the one that just ended if Claude carried on
    /// with it.
    fn turn_of(&mut self, payload: &Value) -> Option<&mut Turn> {
        let prompt_id = text(payload, "prompt_id");
        match &mut self.turn {
            Some(turn) => Some(turn),
            None => self
                .last
                .as_mut()
                .filter(|turn| turn.prompt_id.is_some() && turn.prompt_id == prompt_id),
        }
    }

    fn tool(
        &mut self,
        payload: &Value,
        status: ItemStatus,
        output: Option<&Value>,
        out: &mut Vec<Step>,
    ) {
        let (Some(id), Some(turn)) = (text(payload, "tool_use_id"), self.turn_of(payload)) else {
            return;
        };
        let name = payload["tool_name"].as_str().unwrap_or_default();
        // The input as it ran: another hook may have changed it since the call was announced.
        let mut kind = tool_item_kind(name, &payload["tool_input"]);
        if let Some(output) = output {
            match &mut kind {
                TurnItemKind::CommandExecution { output: shown, .. } => {
                    *shown = Some(command_output(output));
                }
                TurnItemKind::DynamicTool { output: shown, .. } => {
                    *shown = Some(tool_output(output))
                }
                _ => {}
            }
        }
        let mut item = turn.item(id.clone(), status, kind);
        item.native_item_ref = Some(id);
        item.title = Some(name.to_owned());
        out.push(event(item));
    }

    fn steer(&mut self, out: &mut Vec<Step>) {
        if let Some(turn) = &self.turn {
            out.extend(self.queued.drain(..).map(|text| Step::Steer {
                provider_turn_id: turn.id.clone(),
                text,
            }));
        }
    }

    fn reply(&mut self, payload: &Value, out: &mut Vec<Step>) {
        let reply = text(payload, "last_assistant_message").filter(|text| !text.trim().is_empty());
        if let (Some(text), Some(turn)) = (reply, self.turn_of(payload)) {
            turn.replies += 1;
            let kind = TurnItemKind::AssistantMessage {
                text,
                streaming: false,
                delivery: None,
            };
            let id = format!("{}:reply:{}", turn.id, turn.replies);
            out.push(event(turn.item(id, ItemStatus::Completed, kind)));
        }
    }

    fn end(&mut self, status: TurnStatus, failure: Option<ProviderFailure>, out: &mut Vec<Step>) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        out.push(Step::Event(Box::new(ProviderEvent::TurnTerminal(
            TurnTerminal {
                provider_turn_id: turn.id.clone(),
                native_thread_id: turn.native_thread_id.clone(),
                status,
                failure,
                thread_disposition: ThreadDisposition::Reusable,
                usage: None,
                native_turn_id: None,
            },
        ))));
        self.last = Some(turn);
    }
}

impl Turn {
    fn item(&self, id: String, status: ItemStatus, kind: TurnItemKind) -> TurnItem {
        TurnItem {
            id,
            provider_turn_id: self.id.clone(),
            native_item_ref: None,
            parent_item_id: None,
            status,
            title: None,
            kind,
        }
    }
}

fn event(turn_item: TurnItem) -> Step {
    Step::Event(Box::new(ProviderEvent::TurnItemUpdated { turn_item }))
}

fn compaction() -> TurnItemKind {
    TurnItemKind::Compaction {
        before_token_count: None,
        after_token_count: None,
    }
}

fn failure(class: FailureClass, message: String, code: Option<String>) -> ProviderFailure {
    ProviderFailure {
        class,
        message,
        code,
        retryable: None,
        reset_at: None,
    }
}

/// A command's output, from the `Bash` tool's response or its error text.
fn command_output(response: &Value) -> String {
    match response {
        Value::Object(_) => ["stdout", "stderr"]
            .iter()
            .filter_map(|stream| response[stream].as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        other => tool_result_text(other),
    }
}

/// Text where the response is text (an MCP tool's content blocks), else the response as it is.
fn tool_output(response: &Value) -> Value {
    let read = tool_result_text(response);
    if read.is_empty() {
        response.clone()
    } else {
        Value::String(read)
    }
}
