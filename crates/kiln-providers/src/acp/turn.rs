//! One active ACP turn: maps `session/update` notifications to provider events
//! (providers.md §4.3) and holds the turn's pending approvals and questions.
//! Pure: callers feed notifications and get events back.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::elicitation::ElicitationForm;
use crate::error::{ProviderError, Result};
use crate::events::{
    ApprovalDecision, FailureClass, InputIntent, ItemStatus, PlanStep, PlanStepStatus,
    PrivateDetails, ProviderEvent, ProviderFailure, ProviderTurn, RequestKind, RuntimeRequest,
    RuntimeRequestStatus, ThreadDisposition, TokenUsage, TurnItem, TurnItemKind, TurnStatus,
    TurnTerminal, UserInputQuestion,
};
use crate::pending::PendingRequests;
use crate::provider::{RuntimeRequestResponse, TurnMessage};

pub(crate) type Events = Vec<ProviderEvent>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Assistant,
    Reasoning,
}

struct OpenText {
    kind: TextKind,
    item_id: String,
}

/// A tool call as the agent has described it so far (`tool_call` + `tool_call_update`s).
#[derive(Debug, Clone, Default)]
struct ToolState {
    title: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    raw_input: Value,
    raw_output: Value,
    content: Vec<Value>,
    locations: Vec<Value>,
}

/// What a pending request is waiting to be answered with.
enum Answer {
    /// A permission request: pick one of the agent's `options`.
    Approval { options: Vec<Value> },
    /// An agent question delivered as a permission request: the answer picks an option.
    Question {
        question_id: String,
        options: Vec<Value>,
    },
    /// An `elicitation/create` form.
    Elicitation { form: ElicitationForm },
}

struct PendingRequest {
    rpc_id: Value,
    native_ref: String,
    kind: RequestKind,
    item_id: String,
    answer: Answer,
}

pub(crate) struct ActiveTurn {
    pub turn_id: String,
    native_thread_id: String,
    model: Option<String>,
    items: HashMap<String, TurnItem>,
    tools: HashMap<String, ToolState>,
    open_text: Option<OpenText>,
    assistant_count: usize,
    reasoning_count: usize,
    pending: PendingRequests<PendingRequest>,
    /// Stop was requested: a cancelled prompt is an interruption, and tools the agent fails
    /// in response show as interrupted.
    pub interrupted: bool,
    usage: Option<Value>,
    context: Option<TokenUsage>,
}

/// The outcome of a permission request that needed no user.
pub(crate) enum Permission {
    /// Answer the agent with this result now.
    Immediate(Value),
    /// The request waits for the user.
    Waiting,
}

impl ActiveTurn {
    pub fn start(
        turn_id: &str,
        native_thread_id: &str,
        model: Option<String>,
        message: &TurnMessage,
        out: &mut Events,
    ) -> Self {
        let mut turn = Self {
            turn_id: turn_id.to_string(),
            native_thread_id: native_thread_id.to_string(),
            model,
            items: HashMap::new(),
            tools: HashMap::new(),
            open_text: None,
            assistant_count: 0,
            reasoning_count: 0,
            pending: PendingRequests::default(),
            interrupted: false,
            usage: None,
            context: None,
        };
        out.push(ProviderEvent::TurnUpdated {
            turn: turn.provider_turn(TurnStatus::Running),
        });
        let item = turn.item(
            format!("user:{}", message.message_id),
            None,
            ItemStatus::Completed,
            TurnItemKind::UserMessage {
                message_id: message.message_id.clone(),
                input_intent: InputIntent::TurnStart,
                text: message.text.clone(),
            },
        );
        turn.publish(item, out);
        turn
    }

    fn provider_turn(&self, status: TurnStatus) -> ProviderTurn {
        ProviderTurn {
            id: self.turn_id.clone(),
            native_thread_id: self.native_thread_id.clone(),
            status,
            model: self.model.clone(),
            native_turn_id: None,
            token_usage: self.context.clone(),
        }
    }

    fn item(
        &self,
        id: String,
        native: Option<&str>,
        status: ItemStatus,
        kind: TurnItemKind,
    ) -> TurnItem {
        TurnItem {
            id,
            provider_turn_id: self.turn_id.clone(),
            native_item_ref: native.map(String::from),
            parent_item_id: None,
            status,
            title: None,
            kind,
        }
    }

    fn publish(&mut self, item: TurnItem, out: &mut Events) {
        out.push(ProviderEvent::TurnItemUpdated {
            turn_item: item.clone(),
        });
        self.items.insert(item.id.clone(), item);
    }

    fn update(&mut self, id: &str, out: &mut Events, change: impl FnOnce(&mut TurnItem)) {
        if let Some(item) = self.items.get_mut(id) {
            change(item);
            out.push(ProviderEvent::TurnItemUpdated {
                turn_item: item.clone(),
            });
        }
    }

    /// Feeds one `session/update` payload (`params.update`).
    pub fn on_update(&mut self, update: &Value, out: &mut Events) {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => self.on_chunk(TextKind::Assistant, &update["content"], out),
            "agent_thought_chunk" => self.on_chunk(TextKind::Reasoning, &update["content"], out),
            "tool_call" | "tool_call_update" => self.on_tool(update, out),
            "plan" => self.on_plan(&update["entries"], out),
            "usage_update" => {
                if let Some(used) = update["used"].as_u64() {
                    self.usage = Some(json!({"used": used, "size": update["size"]}));
                    let context = TokenUsage {
                        used_tokens: used,
                        max_tokens: update["size"].as_u64().filter(|size| *size > 0),
                        ..Default::default()
                    };
                    if self.context.as_ref() != Some(&context) {
                        self.context = Some(context);
                        out.push(ProviderEvent::TurnUpdated {
                            turn: self.provider_turn(TurnStatus::Running),
                        });
                    }
                }
            }
            // User echoes (history replay), mode/config/command/session-info changes and
            // extensions this adapter does not render.
            other => tracing::trace!(update = other, "ignoring session update"),
        }
    }

    fn on_chunk(&mut self, kind: TextKind, content: &Value, out: &mut Events) {
        if content["type"] != "text" {
            return;
        }
        let Some(delta) = content["text"].as_str().filter(|t| !t.is_empty()) else {
            return;
        };
        if self
            .open_text
            .as_ref()
            .is_some_and(|open| open.kind != kind)
        {
            self.close_text(out);
        }
        let id = match &self.open_text {
            Some(open) => open.item_id.clone(),
            None => {
                let (label, count) = match kind {
                    TextKind::Assistant => ("assistant", &mut self.assistant_count),
                    TextKind::Reasoning => ("reasoning", &mut self.reasoning_count),
                };
                let id = format!("{}:{label}:{count}", self.turn_id);
                *count += 1;
                let item = self.item(
                    id.clone(),
                    None,
                    ItemStatus::Running,
                    text_kind(kind, String::new(), true),
                );
                self.publish(item, out);
                self.open_text = Some(OpenText {
                    kind,
                    item_id: id.clone(),
                });
                id
            }
        };
        self.update(&id, out, |item| match &mut item.kind {
            TurnItemKind::AssistantMessage { text, .. } | TurnItemKind::Reasoning { text, .. } => {
                text.push_str(delta)
            }
            _ => {}
        });
    }

    /// Finishes the text item currently streaming, if any.
    fn close_text(&mut self, out: &mut Events) {
        if let Some(open) = self.open_text.take() {
            self.update(&open.item_id, out, |item| {
                item.status = ItemStatus::Completed;
                set_streaming(&mut item.kind, false);
            });
        }
    }

    fn on_tool(&mut self, update: &Value, out: &mut Events) {
        let Some(id) = update["toolCallId"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        self.close_text(out);
        let id = id.to_string();
        let state = self.tools.entry(id.clone()).or_default();
        merge_tool(state, update);
        self.publish_tool(&id, out);
    }

    fn publish_tool(&mut self, id: &str, out: &mut Events) {
        let Some(state) = self.tools.get(id) else {
            return;
        };
        let mut status = tool_status(state.status.as_deref());
        if self.interrupted && status == ItemStatus::Failed {
            status = ItemStatus::Interrupted;
        }
        let mut item = self.item(id.to_string(), Some(id), status, tool_item_kind(state));
        item.title = state.title.clone();
        // A tool awaiting approval keeps its waiting status until the request resolves.
        if let Some(existing) = self.items.get(id)
            && existing.status == ItemStatus::Waiting
            && matches!(status, ItemStatus::Pending | ItemStatus::Running)
        {
            item.status = ItemStatus::Waiting;
        }
        if self.items.get(id) != Some(&item) {
            self.publish(item, out);
        }
    }

    fn on_plan(&mut self, entries: &Value, out: &mut Events) {
        let steps: Vec<PlanStep> = entries
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(index, entry)| {
                let text = entry["content"].as_str()?.trim();
                (!text.is_empty()).then(|| PlanStep {
                    id: format!("step-{}", index + 1),
                    text: text.to_string(),
                    status: match entry["status"].as_str() {
                        Some("completed") => PlanStepStatus::Completed,
                        Some("in_progress") => PlanStepStatus::Running,
                        _ => PlanStepStatus::Pending,
                    },
                })
            })
            .collect();
        let id = format!("{}:plan", self.turn_id);
        let all_done =
            !steps.is_empty() && steps.iter().all(|s| s.status == PlanStepStatus::Completed);
        let item = self.item(
            id,
            None,
            if all_done {
                ItemStatus::Completed
            } else {
                ItemStatus::Running
            },
            TurnItemKind::TodoList { steps },
        );
        if self.items.get(&item.id) != Some(&item) {
            self.publish(item, out);
        }
    }

    /// Records a tool call known only from a permission request (`kind`/`title`/…).
    fn ensure_tool_from_request(&mut self, tool_call: &Value, out: &mut Events) {
        if let Some(id) = tool_call["toolCallId"].as_str() {
            let known = self.tools.contains_key(id);
            let state = self.tools.entry(id.to_string()).or_default();
            if !known {
                merge_tool(state, tool_call);
            }
            let id = id.to_string();
            self.publish_tool(&id, out);
        }
    }

    // ---- pending requests ---------------------------------------------------------------

    /// A permission request's `toolCall` with what the agent already told us about that call
    /// filled in where the request left it out (some agents send only the id), so policy sees
    /// the call's kind, input and changed paths (`withTrackedPermissionToolCall`).
    pub fn tracked_tool_call(&self, tool_call: &Value) -> Value {
        let mut merged = tool_call.clone();
        let Some(state) = tool_call["toolCallId"]
            .as_str()
            .and_then(|id| self.tools.get(id))
        else {
            return merged;
        };
        let fill = |merged: &mut Value, key: &str, value: Option<Value>| {
            if merged[key].is_null()
                && let Some(value) = value
            {
                merged[key] = value;
            }
        };
        fill(&mut merged, "title", state.title.clone().map(Value::String));
        fill(&mut merged, "kind", state.kind.clone().map(Value::String));
        fill(
            &mut merged,
            "rawInput",
            (!state.raw_input.is_null()).then(|| state.raw_input.clone()),
        );
        fill(
            &mut merged,
            "locations",
            (!state.locations.is_empty()).then(|| Value::Array(state.locations.clone())),
        );
        fill(
            &mut merged,
            "content",
            (!state.content.is_empty()).then(|| Value::Array(state.content.clone())),
        );
        merged
    }

    /// A `session/request_permission` the policy answered itself (`result`) or must ask about.
    pub fn on_permission_request(
        &mut self,
        rpc_id: Value,
        params: &Value,
        disposition: super::policy::Disposition,
        out: &mut Events,
    ) -> Permission {
        let tool_call = &params["toolCall"];
        let options = params["options"].as_array().cloned().unwrap_or_default();
        self.close_text(out);
        match disposition {
            super::policy::Disposition::Allow => {
                // Prefer allow-once; allow-always can persist beyond the session.
                let chosen = option_of_kind(&options, "allow_once")
                    .or_else(|| option_of_kind(&options, "allow_always"));
                return Permission::Immediate(outcome(chosen));
            }
            super::policy::Disposition::Deny => {
                return Permission::Immediate(outcome(option_of_kind(&options, "reject_once")));
            }
            super::policy::Disposition::Ask => {}
        }
        self.ensure_tool_from_request(tool_call, out);
        let native_ref = tool_call["toolCallId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let state = self.tools.get(&native_ref).cloned().unwrap_or_default();
        let kind = request_kind(state.kind.as_deref());
        let prompt = approval_prompt(&state, tool_call, &self.native_thread_id);
        let request_id = native_ref.clone();
        let item_id = format!("{native_ref}:request");
        self.open_request(
            request_id,
            PendingRequest {
                rpc_id,
                native_ref,
                kind,
                item_id,
                answer: Answer::Approval { options },
            },
            TurnItemKind::ApprovalRequest {
                request_id: String::new(),
                request_kind: kind,
                prompt: Some(prompt),
                reason: None,
                app_name: None,
                options: None,
            },
            Some(PrivateDetails::AcpPermission {
                tool_call: tool_call.clone(),
            }),
            out,
        );
        Permission::Waiting
    }

    /// An agent question that arrives as a permission request with choices as options.
    pub fn on_permission_question(
        &mut self,
        rpc_id: Value,
        params: &Value,
        question: UserInputQuestion,
        out: &mut Events,
    ) {
        self.close_text(out);
        let native_ref = params["toolCall"]["toolCallId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let options = params["options"].as_array().cloned().unwrap_or_default();
        let item_id = format!("{native_ref}:question");
        self.open_request(
            native_ref.clone(),
            PendingRequest {
                rpc_id,
                native_ref,
                kind: RequestKind::UserInput,
                item_id,
                answer: Answer::Question {
                    question_id: question.id.clone(),
                    options,
                },
            },
            TurnItemKind::UserInputRequest {
                request_id: String::new(),
                questions: vec![question],
                response_mode: None,
            },
            None,
            out,
        );
    }

    /// An `elicitation/create` form to ask the user.
    pub fn on_elicitation(&mut self, rpc_id: Value, form: ElicitationForm, out: &mut Events) {
        self.close_text(out);
        let native_ref = rpc_id_text(&rpc_id);
        let request_id = format!("elicitation:{native_ref}");
        let questions = form.questions.clone();
        self.open_request(
            request_id.clone(),
            PendingRequest {
                rpc_id,
                native_ref,
                kind: RequestKind::UserInput,
                item_id: format!("{request_id}:item"),
                answer: Answer::Elicitation { form },
            },
            TurnItemKind::UserInputRequest {
                request_id: String::new(),
                questions,
                response_mode: None,
            },
            None,
            out,
        );
    }

    fn open_request(
        &mut self,
        request_id: String,
        entry: PendingRequest,
        mut item_kind: TurnItemKind,
        private: Option<PrivateDetails>,
        out: &mut Events,
    ) {
        match &mut item_kind {
            TurnItemKind::ApprovalRequest { request_id: id, .. }
            | TurnItemKind::UserInputRequest { request_id: id, .. } => *id = request_id.clone(),
            _ => {}
        }
        let opened = self.request_event(
            &request_id,
            &entry,
            RuntimeRequestStatus::Pending,
            None,
            None,
        );
        out.push(match private {
            Some(private) => opened.telling(private),
            None => opened,
        });
        let item = self.item(
            entry.item_id.clone(),
            Some(&entry.native_ref),
            ItemStatus::Waiting,
            item_kind,
        );
        self.publish(item, out);
        // The tool call the request is about waits for it.
        if self
            .items
            .get(&entry.native_ref)
            .is_some_and(|i| matches!(i.status, ItemStatus::Pending | ItemStatus::Running))
        {
            self.update(&entry.native_ref.clone(), out, |item| {
                item.status = ItemStatus::Waiting
            });
        }
        self.pending.insert(request_id, entry);
    }

    fn request_event(
        &self,
        request_id: &str,
        entry: &PendingRequest,
        status: RuntimeRequestStatus,
        decision: Option<ApprovalDecision>,
        answers: Option<Map<String, Value>>,
    ) -> ProviderEvent {
        ProviderEvent::RuntimeRequestUpdated {
            runtime_request: RuntimeRequest {
                id: request_id.to_string(),
                provider_turn_id: self.turn_id.clone(),
                native_request_ref: Some(entry.native_ref.clone()),
                kind: entry.kind,
                status,
                decision,
                answers,
                private: None,
            },
        }
    }

    /// Answers a pending request. Returns the agent request id and its JSON-RPC result.
    pub fn respond(
        &mut self,
        response: &RuntimeRequestResponse,
        out: &mut Events,
    ) -> Result<(Value, Value)> {
        let entry = self
            .pending
            .take(&response.request_id)
            .ok_or_else(|| ProviderError::UnknownRuntimeRequest(response.request_id.clone()))?;
        let result = match &entry.answer {
            Answer::Approval { options } => {
                let decision = response.decision.unwrap_or(ApprovalDecision::Decline);
                outcome(select_for_decision(options, decision))
            }
            Answer::Question {
                question_id,
                options,
            } => {
                let chosen = response
                    .answers
                    .as_ref()
                    .and_then(|a| a.get(question_id))
                    .and_then(single_answer)
                    .and_then(|value| option_matching(options, &value));
                outcome(chosen)
            }
            Answer::Elicitation { form } => form.respond(response.answers.as_ref()),
        };
        out.push(self.request_event(
            &response.request_id,
            &entry,
            RuntimeRequestStatus::Resolved,
            response.decision,
            response.answers.clone(),
        ));
        let status = if matches!(&entry.answer, Answer::Approval { .. })
            && response.decision == Some(ApprovalDecision::Decline)
        {
            ItemStatus::Failed
        } else {
            ItemStatus::Completed
        };
        self.update(&entry.item_id, out, |item| item.status = status);
        // The tool call resumes once the request is resolved.
        if let Some(tool) = self.items.get(&entry.native_ref)
            && tool.status == ItemStatus::Waiting
        {
            let next = tool_status(
                self.tools
                    .get(&entry.native_ref)
                    .and_then(|t| t.status.as_deref()),
            );
            self.update(&entry.native_ref.clone(), out, |item| item.status = next);
        }
        Ok((entry.rpc_id, result))
    }

    /// Withdraws every pending request (Stop, or the turn ended). Returns what to answer the
    /// agent with so it is not left waiting.
    pub fn cancel_pending(&mut self, out: &mut Events) -> Vec<(Value, Value)> {
        let mut replies = Vec::new();
        for (request_id, entry) in self.pending.drain() {
            out.push(self.request_event(
                &request_id,
                &entry,
                RuntimeRequestStatus::Cancelled,
                None,
                None,
            ));
            self.update(&entry.item_id, out, |item| {
                item.status = ItemStatus::Cancelled
            });
            let result = match entry.answer {
                Answer::Elicitation { .. } => json!({"action": "cancel"}),
                _ => json!({"outcome": {"outcome": "cancelled"}}),
            };
            replies.push((entry.rpc_id, result));
        }
        replies
    }

    // ---- terminal -----------------------------------------------------------------------

    /// Ends the turn with the `session/prompt` response (`stop_reason`) or its error.
    pub fn finish(
        &mut self,
        prompt: std::result::Result<&Value, &crate::jsonrpc::RpcError>,
        out: &mut Events,
    ) -> (TurnTerminal, Vec<(Value, Value)>) {
        let (status, failure) = match prompt {
            Ok(result) => {
                let stop = result["stopReason"].as_str().unwrap_or("end_turn");
                match stop {
                    "cancelled" if self.interrupted => (TurnStatus::Interrupted, None),
                    "cancelled" => (TurnStatus::Cancelled, None),
                    "refusal" => unfinished(
                        stop,
                        "The agent refused this request. The agent's next turn won't include this message or its reply.",
                    ),
                    "max_tokens" => unfinished(
                        stop,
                        "The agent stopped because its reply reached the output token limit.",
                    ),
                    "max_turn_requests" => unfinished(
                        stop,
                        "The agent stopped because it reached its request limit for this turn.",
                    ),
                    "error" => (
                        TurnStatus::Failed,
                        Some(failure(
                            result["error"]["message"]
                                .as_str()
                                .unwrap_or("The agent reported an error."),
                            result["error"]["code"].as_i64().map(|c| c.to_string()),
                        )),
                    ),
                    _ => (TurnStatus::Completed, None),
                }
            }
            Err(error) if self.interrupted => {
                let _ = error;
                (TurnStatus::Interrupted, None)
            }
            Err(error) => (
                TurnStatus::Failed,
                Some(failure(&error.message, Some(error.code.to_string()))),
            ),
        };
        // The prompt response's own usage report (Antigravity sends token counts) wins over
        // the last context-usage update.
        if let Ok(result) = prompt
            && result["usage"].is_object()
        {
            self.usage = Some(result["usage"].clone());
        }
        self.conclude(status, failure, ThreadDisposition::Reusable, out)
    }

    /// The agent process went away mid-turn.
    pub fn on_exit(
        &mut self,
        diagnostics: Option<String>,
        harness: &str,
        out: &mut Events,
    ) -> (TurnTerminal, Vec<(Value, Value)>) {
        if self.interrupted {
            return self.conclude(
                TurnStatus::Interrupted,
                None,
                ThreadDisposition::Reusable,
                out,
            );
        }
        let mut message = format!("{harness} exited before the turn finished.");
        if let Some(tail) = diagnostics {
            message.push('\n');
            message.push_str(&tail);
        }
        let failure = ProviderFailure {
            class: FailureClass::TransportError,
            message,
            code: Some("process_exit".into()),
            retryable: Some(true),
            reset_at: None,
        };
        self.conclude(
            TurnStatus::Failed,
            Some(failure),
            ThreadDisposition::Broken,
            out,
        )
    }

    fn conclude(
        &mut self,
        status: TurnStatus,
        failure: Option<ProviderFailure>,
        thread_disposition: ThreadDisposition,
        out: &mut Events,
    ) -> (TurnTerminal, Vec<(Value, Value)>) {
        self.close_text(out);
        let item_status = match status {
            TurnStatus::Completed => ItemStatus::Completed,
            TurnStatus::Interrupted => ItemStatus::Interrupted,
            TurnStatus::Cancelled => ItemStatus::Cancelled,
            _ => ItemStatus::Failed,
        };
        let replies = self.cancel_pending(out);
        let mut open: Vec<String> = self
            .items
            .values()
            .filter(|item| {
                matches!(
                    item.status,
                    ItemStatus::Running | ItemStatus::Pending | ItemStatus::Waiting
                )
            })
            .map(|item| item.id.clone())
            .collect();
        open.sort();
        for id in open {
            self.update(&id, out, |item| item.status = item_status);
        }
        // The run's failure item is made from the terminal (T3's `terminal-failure`).
        let terminal = TurnTerminal {
            provider_turn_id: self.turn_id.clone(),
            native_thread_id: self.native_thread_id.clone(),
            status,
            failure,
            thread_disposition,
            usage: self.usage.take(),
            native_turn_id: None,
        };
        (terminal, replies)
    }
}

fn unfinished(stop: &str, message: &str) -> (TurnStatus, Option<ProviderFailure>) {
    (
        TurnStatus::Failed,
        Some(ProviderFailure {
            class: FailureClass::ProviderError,
            message: message.to_string(),
            code: Some(stop.to_string()),
            retryable: None,
            reset_at: None,
        }),
    )
}

fn failure(message: &str, code: Option<String>) -> ProviderFailure {
    ProviderFailure {
        class: FailureClass::ProviderError,
        message: message.to_string(),
        code,
        retryable: None,
        reset_at: None,
    }
}

fn text_kind(kind: TextKind, text: String, streaming: bool) -> TurnItemKind {
    match kind {
        TextKind::Assistant => TurnItemKind::AssistantMessage {
            text,
            streaming,
            delivery: None,
        },
        TextKind::Reasoning => TurnItemKind::Reasoning { text, streaming },
    }
}

fn set_streaming(kind: &mut TurnItemKind, value: bool) {
    match kind {
        TurnItemKind::AssistantMessage { streaming, .. }
        | TurnItemKind::Reasoning { streaming, .. } => *streaming = value,
        _ => {}
    }
}

fn rpc_id_text(id: &Value) -> String {
    id.as_str()
        .map(String::from)
        .unwrap_or_else(|| id.to_string())
}

fn tool_status(status: Option<&str>) -> ItemStatus {
    match status {
        Some("completed") => ItemStatus::Completed,
        Some("failed") => ItemStatus::Failed,
        Some("pending") => ItemStatus::Pending,
        _ => ItemStatus::Running,
    }
}

/// Merges a `tool_call` or `tool_call_update` into the call's state: present, non-null
/// fields replace; `content` replaces the whole collection (ACP semantics).
fn merge_tool(state: &mut ToolState, update: &Value) {
    let text = |key: &str| {
        update[key]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };
    if let Some(title) = text("title") {
        state.title = Some(title.to_string());
    }
    if let Some(kind) = text("kind") {
        state.kind = Some(kind.to_string());
    }
    if let Some(status) = text("status") {
        state.status = Some(status.to_string());
    }
    if !update["rawInput"].is_null() {
        state.raw_input = update["rawInput"].clone();
    }
    if !update["rawOutput"].is_null() {
        state.raw_output = update["rawOutput"].clone();
    }
    if let Some(content) = update["content"].as_array() {
        state.content = content.clone();
    }
    if let Some(locations) = update["locations"].as_array() {
        state.locations = locations.clone();
    }
}

fn tool_item_kind(state: &ToolState) -> TurnItemKind {
    let title = state.title.clone().unwrap_or_else(|| "Tool".into());
    match state.kind.as_deref() {
        Some("execute") => TurnItemKind::CommandExecution {
            input: command_of(&state.raw_input).unwrap_or(title),
            output: tool_output(state),
            exit_code: None,
        },
        Some("edit" | "delete" | "move") => {
            let diff = state.content.iter().find(|c| c["type"] == "diff");
            TurnItemKind::FileChange {
                file_name: diff
                    .and_then(|d| d["path"].as_str())
                    .or_else(|| state.locations.first().and_then(|l| l["path"].as_str()))
                    .or_else(|| path_of(&state.raw_input))
                    .map(String::from)
                    .unwrap_or(title),
                old_str: diff.and_then(|d| d["oldText"].as_str()).map(String::from),
                new_str: diff.and_then(|d| d["newText"].as_str()).map(String::from),
                diff_str: None,
                changes: Vec::new(),
            }
        }
        Some("search" | "fetch") => TurnItemKind::WebSearch {
            patterns: query_of(&state.raw_input).map(|q| vec![q]),
        },
        _ => TurnItemKind::DynamicTool {
            tool_name: title,
            input: state.raw_input.clone(),
            output: tool_output(state).map(Value::String),
        },
    }
}

const COMMAND_KEYS: [&str; 5] = [
    "command",
    "CommandLine",
    "command_line",
    "commandLine",
    "cmd",
];

fn command_of(raw_input: &Value) -> Option<String> {
    COMMAND_KEYS.iter().find_map(|key| match &raw_input[*key] {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Array(parts) => {
            let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        }
        _ => None,
    })
}

fn path_of(raw_input: &Value) -> Option<&str> {
    [
        "path",
        "filePath",
        "file_path",
        "AbsolutePath",
        "TargetFile",
    ]
    .iter()
    .find_map(|key| raw_input[*key].as_str())
}

fn query_of(raw_input: &Value) -> Option<String> {
    ["query", "Query", "url", "Url", "URL", "pattern"]
        .iter()
        .find_map(|key| raw_input[*key].as_str().map(String::from))
}

/// Text the tool reported: its `content` text blocks, else its raw output.
fn tool_output(state: &ToolState) -> Option<String> {
    let from_content: Vec<&str> = state
        .content
        .iter()
        .filter(|c| c["type"] == "content" && c["content"]["type"] == "text")
        .filter_map(|c| c["content"]["text"].as_str())
        .collect();
    if !from_content.is_empty() {
        return Some(from_content.join("\n"));
    }
    match &state.raw_output {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Object(map) => [
            "output",
            "combinedOutput",
            "combined_output",
            "stdout",
            "text",
        ]
        .iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))
        .map(String::from),
        _ => None,
    }
}

/// `providerRequestKind` (`adapter.ts:1717`).
fn request_kind(kind: Option<&str>) -> RequestKind {
    match kind {
        Some("read" | "search" | "fetch") => RequestKind::FileRead,
        Some("edit" | "delete" | "move") => RequestKind::FileChange,
        _ => RequestKind::Command,
    }
}

fn approval_prompt(state: &ToolState, tool_call: &Value, native_thread_id: &str) -> String {
    command_of(&state.raw_input)
        .or_else(|| state.title.clone())
        .or_else(|| tool_call["title"].as_str().map(String::from))
        .unwrap_or_else(|| format!("Session {native_thread_id}"))
}

// ---- permission options ----------------------------------------------------------------

fn option_of_kind(options: &[Value], kind: &str) -> Option<String> {
    options
        .iter()
        .find(|o| o["kind"] == kind)
        .and_then(|o| o["optionId"].as_str())
        .map(String::from)
}

/// `selectPermissionOptionId` (`adapter.ts:1782`): accept → allow_once; accept for the
/// session/always → allow_always, else allow_once; decline → reject_once; cancel → none.
pub(crate) fn select_for_decision(options: &[Value], decision: ApprovalDecision) -> Option<String> {
    match decision {
        ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways => {
            option_of_kind(options, "allow_always")
                .or_else(|| option_of_kind(options, "allow_once"))
        }
        ApprovalDecision::Accept => option_of_kind(options, "allow_once"),
        ApprovalDecision::Decline => option_of_kind(options, "reject_once"),
        ApprovalDecision::Cancel => None,
    }
}

/// `{outcome: selected}` for a chosen option, `{outcome: cancelled}` for none.
fn outcome(option_id: Option<String>) -> Value {
    match option_id {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

fn single_answer(answer: &Value) -> Option<String> {
    match answer {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) if items.len() == 1 => items[0].as_str().map(String::from),
        _ => None,
    }
}

/// The option an answer names: by id, else by a label that is unique.
fn option_matching(options: &[Value], value: &str) -> Option<String> {
    if let Some(exact) = options.iter().find(|o| o["optionId"] == value) {
        return exact["optionId"].as_str().map(String::from);
    }
    let label = |o: &Value| {
        let name = o["name"].as_str().unwrap_or_default().trim();
        if name.is_empty() {
            o["optionId"].as_str().unwrap_or_default().to_string()
        } else {
            name.to_string()
        }
    };
    let mut matching = options.iter().filter(|o| label(o) == value);
    let first = matching.next()?;
    matching
        .next()
        .is_none()
        .then(|| first["optionId"].as_str().map(String::from))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_permission_request_without_details_takes_them_from_the_tracked_call() {
        let message = TurnMessage {
            message_id: "m".into(),
            text: "t".into(),
            ..Default::default()
        };
        let mut out = Vec::new();
        let mut turn = ActiveTurn::start("turn", "thread", None, &message, &mut out);
        turn.on_update(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "kind": "edit",
                "title": "Edit a.rs", "locations": [{"path": "a.rs"}]}),
            &mut out,
        );
        let merged = turn.tracked_tool_call(&json!({"toolCallId": "c1"}));
        assert_eq!(merged["kind"], "edit");
        assert_eq!(merged["locations"], json!([{"path": "a.rs"}]));
        // What the request itself says wins.
        let merged = turn.tracked_tool_call(&json!({"toolCallId": "c1", "kind": "execute"}));
        assert_eq!(merged["kind"], "execute");
        // An unknown call is left alone.
        assert_eq!(
            turn.tracked_tool_call(&json!({"toolCallId": "zz"})),
            json!({"toolCallId": "zz"})
        );
    }
}
