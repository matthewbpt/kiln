//! One active Codex turn: maps app-server notifications and server requests to provider
//! events (providers.md §3.3) and holds the turn's pending approvals and questions. Pure:
//! callers feed frames and get events back, like `claude::turn`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::elicitation::Elicitation;
use crate::error::{ProviderError, Result};
use crate::events::{
    ApprovalDecision, FailureClass, FileChangeEntry, InputIntent, ItemStatus, McpSignInNotice,
    PlanStep, PlanStepStatus, PrivateDetails, ProviderEvent, ProviderFailure, ProviderTurn,
    RequestKind, RuntimeRequest, RuntimeRequestStatus, SteerStatus, ThreadDisposition, TokenUsage,
    TurnItem, TurnItemKind, TurnStatus, TurnTerminal, UserInputOption, UserInputQuestion,
};
use crate::pending::PendingRequests;
use crate::provider::{RuntimeMode, RuntimeRequestResponse, TurnMessage};

pub(crate) type Events = Vec<ProviderEvent>;

/// What the session knows that decides how a server request is answered.
pub(crate) struct RequestPolicy<'a> {
    /// Full access auto-approves commands and file changes Codex still asks about.
    pub full_access: bool,
    /// Kinds the user approved "for the session"; they are approved again without asking.
    pub allowance: &'a mut Vec<RequestKind>,
}

/// What to do with a server request after the turn has looked at it.
pub(crate) enum RequestAction {
    /// Answer now with this result.
    Reply(Value),
    /// The request waits for the user; the turn emitted it.
    Wait,
    /// Not something this adapter handles; answer with a JSON-RPC error.
    Unsupported,
}

enum Responder {
    Command,
    FileChange,
    Permissions,
    Elicitation(Elicitation),
    UserInput,
}

struct PendingCodexRequest {
    rpc_id: Value,
    responder: Responder,
    kind: RequestKind,
    item_id: String,
    native_ref: String,
    /// For permission requests: what Codex asked for, granted back on accept.
    permissions: Value,
    /// For questions: our question id → Codex's id.
    native_question_ids: Vec<(String, String)>,
}

pub(crate) struct ActiveTurn {
    pub turn_id: String,
    pub native_turn_id: String,
    pub runtime_mode: RuntimeMode,
    pub(super) native_thread_id: String,
    mirror_user_messages: bool,
    /// A question that doesn't hold up the turn is shown as what Codex says: it is answered by
    /// the next message, which only the CLI takes.
    asks_in_words: bool,
    model: Option<String>,
    items: HashMap<String, TurnItem>,
    /// Items in the order they first appeared, so settling is deterministic.
    order: Vec<String>,
    pending: PendingRequests<PendingCodexRequest>,
    /// Agent messages with `delivery: "async"`.
    async_messages: HashSet<String>,
    /// Those that started with choices: the question replaces them, so they do not stream.
    asking: HashSet<String>,
    /// Running command processes by item id, to terminate on interrupt.
    processes: HashMap<String, String>,
    interrupted: bool,
    failure: Option<ProviderFailure>,
    usage: Option<Value>,
    /// The context fill last reported, so an unchanged one is not sent again.
    token_usage: Option<TokenUsage>,
}

impl ActiveTurn {
    pub fn start(
        turn_id: &str,
        native_turn_id: &str,
        native_thread_id: &str,
        runtime_mode: RuntimeMode,
        model: Option<String>,
        message: &TurnMessage,
        out: &mut Events,
    ) -> Self {
        let mut turn = Self::new(
            turn_id,
            native_turn_id,
            native_thread_id,
            runtime_mode,
            model,
        );
        out.push(ProviderEvent::TurnUpdated {
            turn: turn.provider_turn(TurnStatus::Running),
        });
        turn.user_message(message, InputIntent::TurnStart, out);
        turn
    }

    pub(super) fn new(
        turn_id: &str,
        native_turn_id: &str,
        native_thread_id: &str,
        runtime_mode: RuntimeMode,
        model: Option<String>,
    ) -> Self {
        Self {
            turn_id: turn_id.to_string(),
            native_turn_id: native_turn_id.to_string(),
            native_thread_id: native_thread_id.to_string(),
            mirror_user_messages: false,
            asks_in_words: false,
            runtime_mode,
            model,
            items: HashMap::new(),
            order: Vec::new(),
            pending: PendingRequests::default(),
            async_messages: HashSet::new(),
            asking: HashSet::new(),
            processes: HashMap::new(),
            interrupted: false,
            failure: None,
            usage: None,
            token_usage: None,
        }
    }

    pub(super) fn mirror_user_messages(&mut self, mirror: bool) {
        self.mirror_user_messages = mirror;
    }

    pub(super) fn ask_in_words(&mut self) {
        self.asks_in_words = true;
    }

    pub(super) fn has_request(&self, id: &str) -> bool {
        self.pending.contains(id)
    }

    pub(super) fn provider_turn(&self, status: TurnStatus) -> ProviderTurn {
        ProviderTurn {
            id: self.turn_id.clone(),
            native_thread_id: self.native_thread_id.clone(),
            native_turn_id: Some(self.native_turn_id.clone()),
            status,
            model: self.model.clone(),
            token_usage: self.token_usage.clone(),
        }
    }

    fn user_message(&mut self, message: &TurnMessage, intent: InputIntent, out: &mut Events) {
        let item = self.item(
            format!("user:{}", message.message_id),
            None,
            ItemStatus::Completed,
            TurnItemKind::UserMessage {
                message_id: message.message_id.clone(),
                input_intent: intent,
                text: message.text.clone(),
            },
        );
        self.publish(item, out);
    }

    /// A steer was written: show it as pending until Codex acknowledges it.
    pub fn steer_sent(&mut self, message: &TurnMessage, out: &mut Events) {
        out.push(self.steer_event(&message.message_id, SteerStatus::Pending));
        self.user_message(message, InputIntent::Steer, out);
    }

    fn steer_event(&self, message_id: &str, status: SteerStatus) -> ProviderEvent {
        ProviderEvent::SteerUpdated {
            provider_turn_id: self.turn_id.clone(),
            message_id: message_id.to_string(),
            status,
        }
    }

    pub fn mark_interrupted(&mut self) {
        self.interrupted = true;
    }

    /// Process ids of commands still running, for `thread/backgroundTerminals/terminate`.
    pub fn running_processes(&self) -> Vec<String> {
        let mut processes: Vec<_> = self.processes.values().cloned().collect();
        processes.sort();
        processes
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

    /// Tells the user an MCP server failed to start for want of a sign-in
    /// (`emitMcpStartupFailures`).
    pub fn announce_mcp_sign_in(&mut self, server: &str, message: &str, out: &mut Events) {
        let id = format!("mcp-startup-failed:{}:{server}", self.turn_id);
        let mut item = self.item(
            id.clone(),
            Some(&id),
            ItemStatus::Completed,
            TurnItemKind::SystemNotice {
                message: message.to_owned(),
                mcp_sign_in: Some(McpSignInNotice {
                    server: server.to_owned(),
                }),
            },
        );
        item.title = Some(format!("MCP server {server} failed to start"));
        self.publish(item, out);
    }

    fn publish(&mut self, mut item: TurnItem, out: &mut Events) {
        if let TurnItemKind::AssistantMessage { delivery, .. } = &mut item.kind
            && self.async_messages.contains(&item.id)
        {
            *delivery = Some("async".into());
        }
        out.push(ProviderEvent::TurnItemUpdated {
            turn_item: item.clone(),
        });
        if !self.items.contains_key(&item.id) {
            self.order.push(item.id.clone());
        }
        self.items.insert(item.id.clone(), item);
    }

    /// Changes an item and emits its new snapshot. Returns whether the item existed.
    fn update(&mut self, id: &str, out: &mut Events, change: impl FnOnce(&mut TurnItem)) -> bool {
        match self.items.get_mut(id) {
            Some(item) => {
                change(item);
                out.push(ProviderEvent::TurnItemUpdated {
                    turn_item: item.clone(),
                });
                true
            }
            None => false,
        }
    }

    /// Feeds one notification for this thread. Returns the terminal once the turn has ended.
    pub fn on_notification(
        &mut self,
        method: &str,
        params: &Value,
        out: &mut Events,
    ) -> Option<TurnTerminal> {
        // Notifications name their turn; those for other turns (subagents, a previous turn's
        // stragglers) are not ours.
        let named = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        if let Some(turn_id) = named
            && turn_id != self.native_turn_id
        {
            return None;
        }
        match method {
            "item/started" => self.on_item(&params["item"], false, out),
            "item/completed" => self.on_item(&params["item"], true, out),
            "item/agentMessage/delta"
                if !params["itemId"]
                    .as_str()
                    .is_some_and(|id| self.asking.contains(id)) =>
            {
                self.append_text(params, TextKind::Assistant, "", out);
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                self.append_text(params, TextKind::Reasoning, "", out);
            }
            "item/reasoning/summaryPartAdded" => {
                // A new summary section starts after the first.
                if params["summaryIndex"].as_u64().unwrap_or(0) > 0 {
                    self.append_text(params, TextKind::Reasoning, "\n\n", out);
                }
            }
            "item/plan/delta" => {
                self.append_text(params, TextKind::Plan, "", out);
            }
            "item/commandExecution/outputDelta" => self.on_command_output(params, out),
            "turn/plan/updated" => self.on_plan_updated(params, out),
            "thread/tokenUsage/updated" => {
                self.usage = params.get("tokenUsage").cloned();
                // `codexProviderTurnTokenUsage`: the last request is the context in use.
                if let Some(measured) = self.usage.as_ref().and_then(context_usage)
                    && self.token_usage.as_ref() != Some(&measured)
                {
                    self.token_usage = Some(measured);
                    out.push(ProviderEvent::TurnUpdated {
                        turn: self.provider_turn(TurnStatus::Running),
                    });
                }
            }
            "model/rerouted" => {
                if let Some(model) = params["toModel"].as_str() {
                    self.model = Some(model.to_string());
                    out.push(ProviderEvent::TurnUpdated {
                        turn: self.provider_turn(TurnStatus::Running),
                    });
                }
            }
            "error" => self.on_error(params),
            "serverRequest/resolved" => self.on_request_resolved(&params["requestId"], out),
            "turn/completed" => return Some(self.on_completed(&params["turn"], out)),
            _ => {}
        }
        None
    }

    fn on_item(&mut self, item: &Value, completed: bool, out: &mut Events) {
        let Some(id) = item["id"].as_str() else {
            return;
        };
        let status = item_status(item, completed);
        match item["type"].as_str().unwrap_or_default() {
            "agentMessage" => {
                if item["delivery"] == "async" && !self.asks_in_words {
                    self.async_messages.insert(id.to_owned());
                    if let Some(questions) = item["questions"].as_array().filter(|q| !q.is_empty())
                    {
                        if completed {
                            self.ask_by_message(id, questions, out);
                        } else {
                            self.asking.insert(id.to_owned());
                        }
                        return;
                    }
                }
                let text = item["text"].as_str().unwrap_or_default();
                self.upsert_text(id, TextKind::Assistant, text, completed, out);
            }
            "reasoning" => {
                if completed {
                    let text = reasoning_text(item);
                    self.upsert_text(id, TextKind::Reasoning, &text, true, out);
                }
            }
            "plan" => {
                let text = item["text"].as_str().unwrap_or_default();
                self.upsert_text(id, TextKind::Plan, text, completed, out);
            }
            "commandExecution" => self.on_command_item(id, item, status, completed, out),
            // Codex streams nothing for a file change until it settles, so only the end counts.
            "fileChange" if completed => self.on_file_change_item(id, item, status, out),
            "mcpToolCall" | "dynamicToolCall" => {
                let mut published =
                    self.item(id.to_string(), Some(id), status, tool_item_kind(item));
                published.title = item["title"]
                    .as_str()
                    .filter(|title| !title.is_empty())
                    .map(str::to_owned);
                self.publish(published, out);
            }
            "webSearch" => {
                let published = self.item(
                    id.to_string(),
                    Some(id),
                    if completed {
                        ItemStatus::Completed
                    } else {
                        ItemStatus::Running
                    },
                    TurnItemKind::WebSearch {
                        patterns: web_search_patterns(item),
                    },
                );
                self.publish(published, out);
            }
            "userMessage" if completed && self.mirror_user_messages => {
                let text = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|part| part["type"] == "text")
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let item = self.item(
                    id.to_owned(),
                    Some(id),
                    ItemStatus::Completed,
                    TurnItemKind::UserMessage {
                        message_id: id.to_owned(),
                        input_intent: InputIntent::TurnStart,
                        text,
                    },
                );
                self.publish(item, out);
            }
            _ => {}
        }
    }

    fn upsert_text(
        &mut self,
        id: &str,
        kind: TextKind,
        text: &str,
        completed: bool,
        out: &mut Events,
    ) {
        let existing = match self.items.get(id).map(|i| &i.kind) {
            Some(
                TurnItemKind::AssistantMessage { text, .. }
                | TurnItemKind::Reasoning { text, .. }
                | TurnItemKind::ProposedPlan { markdown: text, .. },
            ) => Some(text.clone()),
            _ => None,
        };
        // Deltas are authoritative until the item completes with its final text.
        let final_text = if completed && !text.is_empty() {
            text.to_string()
        } else {
            existing.clone().unwrap_or_else(|| text.to_string())
        };
        if existing.is_none() && final_text.is_empty() && completed {
            // An item that never carried text (empty reasoning) is not worth showing.
            return;
        }
        let status = if completed {
            ItemStatus::Completed
        } else {
            ItemStatus::Running
        };
        let item = self.item(
            id.to_string(),
            Some(id),
            status,
            kind.make(final_text, !completed),
        );
        // A reasoning item appears with its first text rather than empty.
        if !completed && kind == TextKind::Reasoning && existing.is_none() {
            return;
        }
        self.publish(item, out);
    }

    fn append_text(&mut self, params: &Value, kind: TextKind, prefix: &str, out: &mut Events) {
        let Some(id) = params["itemId"].as_str() else {
            return;
        };
        let delta = format!("{prefix}{}", params["delta"].as_str().unwrap_or_default());
        if delta.is_empty() {
            return;
        }
        if !self.items.contains_key(id) {
            let item = self.item(
                id.to_string(),
                Some(id),
                ItemStatus::Running,
                kind.make(String::new(), true),
            );
            self.publish(item, out);
        }
        self.update(id, out, |item| match &mut item.kind {
            TurnItemKind::AssistantMessage { text, .. }
            | TurnItemKind::Reasoning { text, .. }
            | TurnItemKind::ProposedPlan { markdown: text, .. } => text.push_str(&delta),
            _ => {}
        });
    }

    fn on_command_item(
        &mut self,
        id: &str,
        item: &Value,
        status: ItemStatus,
        completed: bool,
        out: &mut Events,
    ) {
        match item["processId"].as_str() {
            Some(process) if !completed => {
                self.processes.insert(id.to_string(), process.to_string());
            }
            _ => {
                self.processes.remove(id);
            }
        }
        let streamed = match self.items.get(id).map(|i| &i.kind) {
            Some(TurnItemKind::CommandExecution { output, .. }) => output.clone(),
            _ => None,
        };
        let output = item["aggregatedOutput"]
            .as_str()
            .map(String::from)
            .or(streamed);
        let published = self.item(
            id.to_string(),
            Some(id),
            status,
            TurnItemKind::CommandExecution {
                input: item["command"].as_str().unwrap_or_default().to_string(),
                output,
                exit_code: item["exitCode"].as_i64(),
            },
        );
        self.publish(published, out);
    }

    fn on_command_output(&mut self, params: &Value, out: &mut Events) {
        let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str()) else {
            return;
        };
        self.update(id, out, |item| {
            if let TurnItemKind::CommandExecution { output, .. } = &mut item.kind {
                output.get_or_insert_with(String::new).push_str(delta);
            }
        });
    }

    fn on_file_change_item(
        &mut self,
        id: &str,
        item: &Value,
        status: ItemStatus,
        out: &mut Events,
    ) {
        let changes = item["changes"].as_array().cloned().unwrap_or_default();
        let Some(first) = changes.first() else {
            return;
        };
        let entries = changes
            .iter()
            .map(|change| {
                let operation = change["kind"]["type"].as_str().unwrap_or("update");
                match change["kind"]["move_path"].as_str() {
                    Some(moved) => FileChangeEntry {
                        operation: operation.to_string(),
                        path: moved.to_string(),
                        old_path: change["path"].as_str().map(String::from),
                    },
                    None => FileChangeEntry {
                        operation: operation.to_string(),
                        path: change["path"].as_str().unwrap_or_default().to_string(),
                        old_path: None,
                    },
                }
            })
            .collect();
        let diff = if changes.len() > 1 {
            changes
                .iter()
                .filter_map(|c| c["diff"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            first["diff"].as_str().unwrap_or_default().to_string()
        };
        let published = self.item(
            id.to_string(),
            Some(id),
            status,
            TurnItemKind::FileChange {
                file_name: first["path"].as_str().unwrap_or_default().to_string(),
                old_str: None,
                new_str: None,
                diff_str: Some(diff),
                changes: entries,
            },
        );
        self.publish(published, out);
    }

    fn on_plan_updated(&mut self, params: &Value, out: &mut Events) {
        let steps = params["plan"]
            .as_array()
            .map(|steps| {
                steps
                    .iter()
                    .enumerate()
                    .map(|(index, step)| PlanStep {
                        id: format!("step-{}", index + 1),
                        text: step["step"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .unwrap_or_else(|| format!("Step {}", index + 1)),
                        status: match step["status"].as_str() {
                            Some("completed") => PlanStepStatus::Completed,
                            Some("inProgress") => PlanStepStatus::Running,
                            _ => PlanStepStatus::Pending,
                        },
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Each update is a complete snapshot; nothing later completes the item.
        let item = self.item(
            format!("turn-plan:{}", self.native_turn_id),
            None,
            ItemStatus::Completed,
            TurnItemKind::TodoList { steps },
        );
        self.publish(item, out);
    }

    fn on_error(&mut self, params: &Value) {
        if params["willRetry"].as_bool() == Some(true) {
            // Codex retries on its own; the final outcome arrives with the turn.
            tracing::debug!(error = %params["error"], "Codex is retrying");
            return;
        }
        self.failure = Some(failure_from_error(&params["error"]));
    }

    fn on_completed(&mut self, turn: &Value, out: &mut Events) -> TurnTerminal {
        let (status, failure) = match turn["status"].as_str() {
            Some("interrupted") => (TurnStatus::Interrupted, None),
            Some("failed") => (
                TurnStatus::Failed,
                Some(
                    self.failure
                        .take()
                        .or_else(|| {
                            turn["error"]
                                .is_object()
                                .then(|| failure_from_error(&turn["error"]))
                        })
                        .unwrap_or_else(|| ProviderFailure {
                            class: FailureClass::ProviderError,
                            message: "Codex ended the turn with an error.".into(),
                            code: None,
                            retryable: None,
                            reset_at: None,
                        }),
                ),
            ),
            // A stop Codex finished anyway still counts as the stop the user asked for.
            _ if self.interrupted => (TurnStatus::Interrupted, None),
            _ => (TurnStatus::Completed, None),
        };
        let usage = self.usage.take();
        self.finish(status, failure, ThreadDisposition::Reusable, usage, out)
    }

    /// The session closed while the turn ran; Codex was asked to stop it.
    pub fn on_close(&mut self, out: &mut Events) -> TurnTerminal {
        self.finish(
            TurnStatus::Interrupted,
            None,
            ThreadDisposition::Reusable,
            None,
            out,
        )
    }

    /// The app-server went away before the turn ended.
    pub fn on_exit(&mut self, diagnostics: Option<String>, out: &mut Events) -> TurnTerminal {
        if self.interrupted {
            return self.finish(
                TurnStatus::Interrupted,
                None,
                ThreadDisposition::Broken,
                None,
                out,
            );
        }
        let message = match diagnostics {
            Some(tail) => format!("Codex app-server exited before the turn finished.\n{tail}"),
            None => "Codex app-server exited before the turn finished.".into(),
        };
        let failure = ProviderFailure {
            class: FailureClass::TransportError,
            message,
            code: Some("process_exit".into()),
            retryable: Some(true),
            reset_at: None,
        };
        self.finish(
            TurnStatus::Failed,
            Some(failure),
            ThreadDisposition::Broken,
            None,
            out,
        )
    }

    fn finish(
        &mut self,
        status: TurnStatus,
        failure: Option<ProviderFailure>,
        thread_disposition: ThreadDisposition,
        usage: Option<Value>,
        out: &mut Events,
    ) -> TurnTerminal {
        let item_status = match status {
            TurnStatus::Completed => ItemStatus::Completed,
            TurnStatus::Interrupted => ItemStatus::Interrupted,
            TurnStatus::Cancelled => ItemStatus::Cancelled,
            _ => ItemStatus::Failed,
        };
        self.settle_open_items(item_status, out);
        for (request_id, entry) in self.pending.drain() {
            self.cancel_request(&request_id, &entry, out);
        }
        // The run's failure item is made from the terminal (T3's `terminal-failure`).
        TurnTerminal {
            provider_turn_id: self.turn_id.clone(),
            native_thread_id: self.native_thread_id.clone(),
            status,
            failure,
            thread_disposition,
            usage,
            native_turn_id: None,
        }
    }

    /// Items still open when the turn stops (streams cut off, tools never finished).
    fn settle_open_items(&mut self, status: ItemStatus, out: &mut Events) {
        let open: Vec<String> = self
            .order
            .iter()
            .filter(|id| {
                self.items.get(*id).is_some_and(|item| {
                    matches!(item.status, ItemStatus::Running | ItemStatus::Pending)
                })
            })
            .cloned()
            .collect();
        for id in open {
            self.update(&id, out, |item| {
                item.status = status;
                match &mut item.kind {
                    TurnItemKind::AssistantMessage { streaming, .. }
                    | TurnItemKind::Reasoning { streaming, .. }
                    | TurnItemKind::ProposedPlan { streaming, .. } => *streaming = false,
                    _ => {}
                }
            });
        }
        self.processes.clear();
    }

    // ---- server requests -------------------------------------------------------------

    /// A server request tied to this turn (approvals, questions).
    pub fn on_request(
        &mut self,
        rpc_id: &Value,
        method: &str,
        params: &Value,
        policy: &mut RequestPolicy<'_>,
        out: &mut Events,
    ) -> RequestAction {
        match method {
            "item/commandExecution/requestApproval" => {
                let network = !params["networkApprovalContext"].is_null()
                    || params["proposedNetworkPolicyAmendments"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty());
                if let Some(action) = auto_approve(policy, RequestKind::Command, !network) {
                    return action;
                }
                let prompt = command_prompt(params);
                let native_ref = params["approvalId"]
                    .as_str()
                    .or(params["itemId"].as_str())
                    .unwrap_or_default();
                self.open_approval(
                    rpc_id,
                    params,
                    Responder::Command,
                    RequestKind::Command,
                    native_ref,
                    prompt,
                    out,
                );
            }
            "item/fileChange/requestApproval" => {
                if let Some(action) = auto_approve(policy, RequestKind::FileChange, true) {
                    return action;
                }
                let prompt = params["reason"]
                    .as_str()
                    .or(params["grantRoot"].as_str())
                    .map(String::from);
                let native_ref = params["itemId"].as_str().unwrap_or_default();
                self.open_approval(
                    rpc_id,
                    params,
                    Responder::FileChange,
                    RequestKind::FileChange,
                    native_ref,
                    prompt,
                    out,
                );
            }
            "item/permissions/requestApproval" => {
                let kind = permission_request_kind(&params["permissions"]);
                let prompt = params["reason"].as_str().map(String::from);
                let native_ref = params["itemId"].as_str().unwrap_or_default();
                self.open_approval(
                    rpc_id,
                    params,
                    Responder::Permissions,
                    kind,
                    native_ref,
                    prompt,
                    out,
                );
            }
            "item/tool/requestUserInput" => return self.open_user_input(rpc_id, params, out),
            _ => return RequestAction::Unsupported,
        }
        RequestAction::Wait
    }

    pub(super) fn open_elicitation(
        &mut self,
        rpc_id: &Value,
        params: &Value,
        elicitation: Elicitation,
        out: &mut Events,
    ) {
        let server_name = params["serverName"].as_str().unwrap_or_default();
        let native_ref = format!("mcp-elicitation:{server_name}");
        self.open_approval(
            rpc_id,
            params,
            Responder::Elicitation(elicitation),
            RequestKind::McpElicitation,
            &native_ref,
            params["message"].as_str().map(String::from),
            out,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn open_approval(
        &mut self,
        rpc_id: &Value,
        params: &Value,
        responder: Responder,
        kind: RequestKind,
        native_ref: &str,
        prompt: Option<String>,
        out: &mut Events,
    ) {
        let (request_id, native_item, app_name, options) = match &responder {
            Responder::Elicitation(elicitation) => {
                let (app_name, options) = elicitation.describe(params);
                // Codex reuses the native form reference for every call to this server.
                let id = format!("{}:{native_ref}:{rpc_id}", self.turn_id);
                (id, Some(native_ref), Some(app_name), Some(options))
            }
            _ => (
                self.unique_request_id(native_ref, rpc_id),
                params["itemId"].as_str(),
                None,
                None,
            ),
        };
        let item_id = if request_id == native_ref {
            format!(
                "{}:request",
                params["itemId"].as_str().unwrap_or(native_ref)
            )
        } else {
            format!("{request_id}:request")
        };
        let entry = PendingCodexRequest {
            rpc_id: rpc_id.clone(),
            responder,
            kind,
            item_id: item_id.clone(),
            native_ref: if kind == RequestKind::McpElicitation {
                native_ref.to_owned()
            } else {
                request_id.clone()
            },
            permissions: params["permissions"].clone(),
            native_question_ids: Vec::new(),
        };
        let method = match &entry.responder {
            Responder::Command => "item/commandExecution/requestApproval",
            Responder::FileChange => "item/fileChange/requestApproval",
            Responder::Permissions => "item/permissions/requestApproval",
            Responder::Elicitation(_) => super::elicitation::METHOD,
            Responder::UserInput => "item/tool/requestUserInput",
        };
        out.push(
            self.request_event(
                &request_id,
                &entry,
                RuntimeRequestStatus::Pending,
                None,
                None,
            )
            .telling(PrivateDetails::CodexApproval {
                method,
                params: params.clone(),
            }),
        );
        let item = self.item(
            item_id,
            native_item,
            ItemStatus::Waiting,
            TurnItemKind::ApprovalRequest {
                request_id: request_id.to_owned(),
                request_kind: kind,
                prompt,
                reason: params["reason"].as_str().map(String::from),
                app_name,
                options,
            },
        );
        self.publish(item, out);
        self.pending.insert(request_id, entry);
    }

    fn open_user_input(
        &mut self,
        rpc_id: &Value,
        params: &Value,
        out: &mut Events,
    ) -> RequestAction {
        let native_ref = params["itemId"].as_str().unwrap_or_default();
        let native_ref = &self.unique_request_id(native_ref, rpc_id);
        let mut native_question_ids = Vec::new();
        let questions = params["questions"]
            .as_array()
            .map(|questions| {
                questions
                    .iter()
                    .enumerate()
                    .map(|(index, question)| {
                        let native_id = question["id"].as_str().unwrap_or_default();
                        let id = non_empty(native_id, &format!("question-{}", index + 1));
                        native_question_ids.push((id.clone(), native_id.to_string()));
                        UserInputQuestion {
                            id,
                            header: non_empty(
                                question["header"].as_str().unwrap_or_default(),
                                "Question",
                            ),
                            question: non_empty(
                                question["question"].as_str().unwrap_or_default(),
                                "Choose an answer.",
                            ),
                            options: question["options"]
                                .as_array()
                                .map(|options| {
                                    options
                                        .iter()
                                        .enumerate()
                                        .map(|(i, option)| {
                                            let label = non_empty(
                                                option["label"].as_str().unwrap_or_default(),
                                                &format!("Option {}", i + 1),
                                            );
                                            UserInputOption {
                                                description: non_empty(
                                                    option["description"]
                                                        .as_str()
                                                        .unwrap_or_default(),
                                                    &label,
                                                ),
                                                label,
                                                preview: None,
                                                value: None,
                                            }
                                        })
                                        .collect()
                                })
                                .unwrap_or_default(),
                            multi_select: false,
                            allow_custom_answer: None,
                            required: None,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let item_id = format!("{native_ref}:request");
        let entry = PendingCodexRequest {
            rpc_id: rpc_id.clone(),
            responder: Responder::UserInput,
            kind: RequestKind::UserInput,
            item_id: item_id.clone(),
            native_ref: native_ref.to_string(),
            permissions: Value::Null,
            native_question_ids,
        };
        let secret = params["questions"]
            .as_array()
            .is_some_and(|questions| questions.iter().any(|q| q["isSecret"] == true));
        out.push(
            self.request_event(
                native_ref,
                &entry,
                RuntimeRequestStatus::Pending,
                None,
                None,
            )
            .telling(PrivateDetails::CodexQuestions { secret }),
        );
        let item = self.item(
            item_id,
            Some(native_ref),
            ItemStatus::Waiting,
            TurnItemKind::UserInputRequest {
                request_id: native_ref.to_string(),
                questions,
                response_mode: None,
            },
        );
        self.publish(item, out);
        self.pending.insert(native_ref.to_string(), entry);
        RequestAction::Wait
    }

    /// A question Codex asked without waiting for the answer: the turn carries on, and the
    /// answer arrives as the user's next message (`responseMode: "message"`).
    fn ask_by_message(&mut self, id: &str, questions: &[Value], out: &mut Events) {
        let request_id = format!("async:{id}");
        let questions = questions
            .iter()
            .enumerate()
            .map(|(index, question)| UserInputQuestion {
                id: index.to_string(),
                header: "Question".into(),
                question: non_empty(
                    question["title"].as_str().unwrap_or_default(),
                    "Choose an answer.",
                ),
                options: question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(i, label)| UserInputOption {
                        label: non_empty(
                            label.as_str().unwrap_or_default(),
                            &format!("Option {}", i + 1),
                        ),
                        description: String::new(),
                        value: None,
                        preview: None,
                    })
                    .collect(),
                multi_select: false,
                allow_custom_answer: None,
                required: None,
            })
            .collect();
        out.push(ProviderEvent::RuntimeRequestUpdated {
            runtime_request: RuntimeRequest {
                id: request_id.clone(),
                provider_turn_id: self.turn_id.clone(),
                native_request_ref: Some(request_id.clone()),
                kind: RequestKind::UserInput,
                status: RuntimeRequestStatus::Pending,
                decision: None,
                answers: None,
                private: None,
            },
        });
        let turn_item = self.item(
            format!("{id}:request"),
            Some(id),
            ItemStatus::Waiting,
            TurnItemKind::UserInputRequest {
                request_id,
                questions,
                response_mode: Some("message".into()),
            },
        );
        // Not tracked in `items`: the question outlives the turn, so the turn's end leaves it.
        out.push(ProviderEvent::TurnItemUpdated { turn_item });
    }

    /// Codex can ask twice about one item; the second request must not replace the first.
    fn unique_request_id(&self, native_ref: &str, rpc_id: &Value) -> String {
        if self.pending.contains(native_ref) {
            format!("{native_ref}#{rpc_id}")
        } else {
            native_ref.to_string()
        }
    }

    fn request_event(
        &self,
        request_id: &str,
        entry: &PendingCodexRequest,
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

    /// Answers a pending request. Returns the JSON-RPC id to answer, the result and the
    /// kind of request it was.
    pub fn respond(
        &mut self,
        response: &RuntimeRequestResponse,
        out: &mut Events,
    ) -> Result<(Value, Value, RequestKind)> {
        let entry = self
            .pending
            .take(&response.request_id)
            .ok_or_else(|| ProviderError::UnknownRuntimeRequest(response.request_id.clone()))?;
        let decision = response.decision.unwrap_or(ApprovalDecision::Decline);
        let result = match &entry.responder {
            Responder::Command | Responder::FileChange => {
                json!({"decision": decision_name(decision)})
            }
            Responder::Permissions => {
                let granted = matches!(
                    decision,
                    ApprovalDecision::Accept
                        | ApprovalDecision::AcceptForSession
                        | ApprovalDecision::AcceptAlways
                );
                if granted {
                    json!({
                        "permissions": entry.permissions,
                        "scope": if decision == ApprovalDecision::Accept { "turn" } else { "session" },
                    })
                } else {
                    json!({"permissions": {}, "scope": "turn"})
                }
            }
            Responder::Elicitation(elicitation) => elicitation.response(decision),
            Responder::UserInput => {
                let mut answers = Map::new();
                for (id, value) in response.answers.iter().flatten() {
                    let native = entry
                        .native_question_ids
                        .iter()
                        .find(|(ours, _)| ours == id)
                        .map(|(_, native)| native.clone());
                    if let Some(native) = native {
                        answers.insert(native, json!({"answers": answer_strings(value)}));
                    }
                }
                json!({"answers": answers})
            }
        };
        out.push(self.request_event(
            &response.request_id,
            &entry,
            RuntimeRequestStatus::Resolved,
            response.decision,
            response.answers.clone(),
        ));
        self.update(&entry.item_id, out, |item| {
            item.status = ItemStatus::Completed
        });
        Ok((entry.rpc_id, result, entry.kind))
    }

    /// Codex says a request it sent is settled (answered elsewhere or withdrawn).
    fn on_request_resolved(&mut self, rpc_id: &Value, out: &mut Events) {
        if let Some((request_id, entry)) = self.pending.take_where(|e| e.rpc_id == *rpc_id) {
            self.cancel_request(&request_id, &entry, out);
        }
    }

    fn cancel_request(&mut self, request_id: &str, entry: &PendingCodexRequest, out: &mut Events) {
        out.push(self.request_event(
            request_id,
            entry,
            RuntimeRequestStatus::Cancelled,
            None,
            None,
        ));
        self.update(&entry.item_id, out, |item| {
            item.status = ItemStatus::Cancelled
        });
    }
}

/// Full access, or an earlier "for this session", answers without asking the user. Requests
/// that widen network access (`eligible` false) always ask: they enforce the user's allowlist.
fn auto_approve(
    policy: &mut RequestPolicy<'_>,
    kind: RequestKind,
    eligible: bool,
) -> Option<RequestAction> {
    if !eligible {
        return None;
    }
    if policy.full_access {
        return Some(RequestAction::Reply(json!({"decision": "accept"})));
    }
    policy
        .allowance
        .contains(&kind)
        .then(|| RequestAction::Reply(json!({"decision": "acceptForSession"})))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Assistant,
    Reasoning,
    Plan,
}

impl TextKind {
    fn make(self, text: String, streaming: bool) -> TurnItemKind {
        match self {
            Self::Assistant => TurnItemKind::AssistantMessage {
                text,
                streaming,
                delivery: None,
            },
            Self::Reasoning => TurnItemKind::Reasoning { text, streaming },
            Self::Plan => TurnItemKind::ProposedPlan {
                markdown: text,
                streaming,
            },
        }
    }
}

/// `codexItemStatus`; an item that has not completed is running regardless of its status.
fn item_status(item: &Value, completed: bool) -> ItemStatus {
    match item["status"].as_str() {
        Some("completed") => ItemStatus::Completed,
        Some("failed") => ItemStatus::Failed,
        Some("declined") => ItemStatus::Cancelled,
        _ if completed => ItemStatus::Completed,
        _ => ItemStatus::Running,
    }
}

fn reasoning_text(item: &Value) -> String {
    let join = |key: &str| {
        item[key]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    };
    let summary = join("summary");
    if summary.is_empty() {
        join("content")
    } else {
        summary
    }
}

fn tool_item_kind(item: &Value) -> TurnItemKind {
    if item["type"] == "mcpToolCall" {
        let output = match (item["result"].is_null(), item["error"]["message"].as_str()) {
            (true, None) => None,
            (true, Some(error)) => Some(json!({"error": error})),
            (false, None) => Some(item["result"].clone()),
            (false, Some(error)) => Some(json!({"error": error, "result": item["result"]})),
        };
        TurnItemKind::DynamicTool {
            tool_name: format!(
                "{}.{}",
                item["server"].as_str().unwrap_or_default(),
                item["tool"].as_str().unwrap_or_default()
            ),
            input: item["arguments"].clone(),
            output,
        }
    } else {
        let tool_name = [
            item["namespace"]
                .as_str()
                .map(str::trim)
                .unwrap_or_default(),
            item["tool"].as_str().unwrap_or_default(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(".");
        let output = if !item["contentItems"].is_null() {
            Some(item["contentItems"].clone())
        } else if item["success"] == false {
            Some(json!({"success": false}))
        } else {
            None
        };
        TurnItemKind::DynamicTool {
            tool_name,
            input: item["arguments"].clone(),
            output,
        }
    }
}

/// `webSearchPatterns`: the distinct non-empty strings the search names.
fn web_search_patterns(item: &Value) -> Option<Vec<String>> {
    let action = &item["action"];
    let mut candidates: Vec<&str> = Vec::new();
    match action["type"].as_str() {
        Some("search") => {
            candidates.extend(
                action["queries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            );
            candidates.extend(action["query"].as_str());
        }
        Some("openPage") => candidates.extend(action["url"].as_str()),
        Some("findInPage") => {
            candidates.extend(action["pattern"].as_str());
            candidates.extend(action["url"].as_str());
        }
        _ => {}
    }
    candidates.extend(item["query"].as_str());
    let mut patterns: Vec<String> = Vec::new();
    for candidate in candidates {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !patterns.iter().any(|p| p == trimmed) {
            patterns.push(trimmed.to_string());
        }
    }
    (!patterns.is_empty()).then_some(patterns)
}

/// `codexCommandApprovalPrompt`.
fn command_prompt(params: &Value) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(command) = params["command"].as_str().filter(|c| !c.trim().is_empty()) {
        lines.push(command.to_string());
    }
    if let Some(cwd) = params["cwd"].as_str().filter(|c| !c.trim().is_empty()) {
        lines.push(format!("cwd {cwd}"));
    }
    let network = &params["networkApprovalContext"];
    if let (Some(protocol), Some(host)) = (network["protocol"].as_str(), network["host"].as_str()) {
        lines.push(format!("network {protocol} {host}"));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `providerRequestKindFromPermissions`.
fn permission_request_kind(permissions: &Value) -> RequestKind {
    let requests = |access: &str| {
        let legacy = permissions["fileSystem"][access]
            .as_array()
            .is_some_and(|paths| !paths.is_empty());
        let entries = permissions["fileSystem"]["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|e| e["access"] == access));
        legacy || entries
    };
    if requests("write") {
        RequestKind::FileChange
    } else if requests("read") {
        RequestKind::FileRead
    } else {
        RequestKind::Command
    }
}

/// `acceptAlways` has no Codex equivalent and goes as "for the session".
fn decision_name(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::Accept => "accept",
        ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways => "acceptForSession",
        ApprovalDecision::Decline => "decline",
        ApprovalDecision::Cancel => "cancel",
    }
}

fn answer_strings(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().map(plain_string).collect(),
        other => vec![plain_string(other)],
    }
}

fn plain_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn non_empty(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// The key of a `codexErrorInfo` enum value: a bare string, or the single key of an object.
fn error_code(info: &Value) -> Option<String> {
    match info {
        Value::String(code) => Some(code.clone()),
        Value::Object(map) => map.keys().next().cloned(),
        _ => None,
    }
}

/// `codexProviderTurnTokenUsage`: a `thread/tokenUsage/updated` report as a context measurement.
fn context_usage(report: &Value) -> Option<TokenUsage> {
    let count = |key: &str| report["last"][key].as_u64().unwrap_or(0);
    Some(TokenUsage {
        used_tokens: report["last"]["totalTokens"].as_u64()?,
        max_tokens: report["modelContextWindow"].as_u64().filter(|w| *w > 0),
        input_tokens: count("inputTokens"),
        cached_input_tokens: count("cachedInputTokens"),
        output_tokens: count("outputTokens"),
        reasoning_output_tokens: count("reasoningOutputTokens"),
        prompt_cache_ttl_ms: None,
    })
}

/// `codexUsageLimitError` / `codexTerminalFailureClass`.
pub(crate) fn failure_from_error(error: &Value) -> ProviderFailure {
    let info = &error["codexErrorInfo"];
    let code = error_code(info);
    let detail = info.as_object().and_then(|m| m.values().next());
    let exhaustion_429 = info["responseTooManyFailedAttempts"]["httpStatusCode"] == 429;
    let usage_limit = matches!(
        code.as_deref(),
        Some("usageLimitExceeded" | "rateLimitExceeded")
    ) || exhaustion_429;
    let transport = matches!(
        code.as_deref(),
        Some(
            "responseStreamDisconnected"
                | "responseStreamConnectionFailed"
                | "httpConnectionFailed"
        )
    ) && detail.is_some_and(|d| d["httpStatusCode"].is_null());
    let message = error["additionalDetails"]
        .as_str()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or(error["message"].as_str())
        .unwrap_or("Codex reported an error.")
        .to_string();
    // A ChatGPT sharing cap arrives under its own code, with no reset in the allowance snapshot.
    let sharing_cap = super::reset::sharing_cap_code(error, &message);
    let usage_limit = usage_limit || sharing_cap.is_some();
    let code = sharing_cap.map(String::from).or(code);
    let class = if usage_limit {
        FailureClass::UsageLimit
    } else if transport {
        FailureClass::TransportError
    } else {
        FailureClass::ProviderError
    };
    ProviderFailure {
        class,
        message,
        code,
        retryable: None,
        reset_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(error: Value) -> FailureClass {
        failure_from_error(&error).class
    }

    #[test]
    fn usage_limits_are_recognised_by_code_or_exhausted_429() {
        assert_eq!(
            class(json!({"message": "m", "codexErrorInfo": "usageLimitExceeded"})),
            FailureClass::UsageLimit
        );
        assert_eq!(
            class(
                json!({"message": "m", "codexErrorInfo": {"responseTooManyFailedAttempts": {"httpStatusCode": 429}}})
            ),
            FailureClass::UsageLimit
        );
        assert_eq!(
            class(
                json!({"message": "m", "codexErrorInfo": {"responseTooManyFailedAttempts": {"httpStatusCode": 500}}})
            ),
            FailureClass::ProviderError
        );
    }

    #[test]
    fn sharing_caps_are_usage_limits_under_their_own_code() {
        let failure = failure_from_error(&json!({
            "message": "m",
            "additionalDetails": "subscription_sharing_workplace_individual_usage_limit_exceeded",
        }));
        assert_eq!(failure.class, FailureClass::UsageLimit);
        assert_eq!(
            failure.code.as_deref(),
            Some("subscription_sharing_workplace_individual_usage_limit_exceeded")
        );
        let structured = failure_from_error(&json!({
            "message": "m",
            "codexErrorInfo": "usageLimitExceeded",
            "code": "subscription_sharing_usage_limit_exceeded",
        }));
        assert_eq!(
            structured.code.as_deref(),
            Some("subscription_sharing_usage_limit_exceeded")
        );
        let prose = failure_from_error(&json!({
            "message": "A user has reached their Subscription Sharing usage limit.",
        }));
        assert_eq!(
            prose.code.as_deref(),
            Some("subscription_sharing_usage_limit_exceeded")
        );
    }

    #[test]
    fn dropped_connections_are_transport_errors_but_http_failures_are_not() {
        assert_eq!(
            class(
                json!({"message": "m", "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": null}}})
            ),
            FailureClass::TransportError
        );
        assert_eq!(
            class(
                json!({"message": "m", "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 502}}})
            ),
            FailureClass::ProviderError
        );
        assert_eq!(class(json!({"message": "m"})), FailureClass::ProviderError);
    }

    #[test]
    fn additional_details_replace_the_message_and_the_code_is_the_info_key() {
        let failure = failure_from_error(&json!({
            "message": "generic", "additionalDetails": "  the real reason ",
            "codexErrorInfo": {"badRequest": {}}
        }));
        assert_eq!(failure.message, "the real reason");
        assert_eq!(failure.code.as_deref(), Some("badRequest"));
    }

    fn started_turn() -> ActiveTurn {
        let mut out = Vec::new();
        ActiveTurn::start(
            "turn-1",
            "native-turn",
            "thread",
            RuntimeMode::ApprovalRequired,
            None,
            &TurnMessage {
                message_id: "m".into(),
                text: "hi".into(),
                ..Default::default()
            },
            &mut out,
        )
    }

    #[test]
    fn a_completion_for_another_turn_does_not_end_this_one() {
        let mut turn = started_turn();
        let mut out = Vec::new();
        let stale =
            json!({"threadId": "thread", "turn": {"id": "old-turn", "status": "completed"}});
        assert!(
            turn.on_notification("turn/completed", &stale, &mut out)
                .is_none()
        );
        let ours =
            json!({"threadId": "thread", "turn": {"id": "native-turn", "status": "completed"}});
        assert!(
            turn.on_notification("turn/completed", &ours, &mut out)
                .is_some()
        );
    }

    fn command_request(
        id: u64,
        params: Value,
        policy: &mut RequestPolicy<'_>,
        turn: &mut ActiveTurn,
    ) -> RequestAction {
        turn.on_request(
            &json!(id),
            "item/commandExecution/requestApproval",
            &params,
            policy,
            &mut Vec::new(),
        )
    }

    #[test]
    fn a_second_request_for_the_same_item_does_not_replace_the_first() {
        let mut turn = started_turn();
        let mut allowance = Vec::new();
        let mut policy = RequestPolicy {
            full_access: false,
            allowance: &mut allowance,
        };
        let params = json!({"threadId": "thread", "turnId": "native-turn", "itemId": "item-1", "command": "ls"});
        assert!(matches!(
            command_request(7, params.clone(), &mut policy, &mut turn),
            RequestAction::Wait
        ));
        assert!(matches!(
            command_request(8, params, &mut policy, &mut turn),
            RequestAction::Wait
        ));
        let mut out = Vec::new();
        let answer = |id: &str| RuntimeRequestResponse {
            request_id: id.into(),
            decision: Some(ApprovalDecision::Accept),
            ..Default::default()
        };
        let (first, ..) = turn.respond(&answer("item-1"), &mut out).unwrap();
        let (second, ..) = turn.respond(&answer("item-1#8"), &mut out).unwrap();
        assert_eq!((first, second), (json!(7), json!(8)));
    }

    #[test]
    fn a_session_allowance_never_covers_network_access() {
        let mut turn = started_turn();
        let mut allowance = vec![RequestKind::Command];
        let mut policy = RequestPolicy {
            full_access: false,
            allowance: &mut allowance,
        };
        let plain = json!({"turnId": "native-turn", "itemId": "a", "command": "ls"});
        assert!(matches!(
            command_request(1, plain, &mut policy, &mut turn),
            RequestAction::Reply(reply) if reply == json!({"decision": "acceptForSession"})
        ));
        let network = json!({"turnId": "native-turn", "itemId": "b", "command": "curl x",
            "networkApprovalContext": {"protocol": "https", "host": "x"}});
        assert!(matches!(
            command_request(2, network, &mut policy, &mut turn),
            RequestAction::Wait
        ));
    }

    fn turn() -> ActiveTurn {
        ActiveTurn::new(
            "turn-1",
            "native-turn-1",
            "native-1",
            RuntimeMode::FullAccess,
            None,
        )
    }

    /// What T3 clients receive is Codex's own reason; the rest stays in the server.
    #[test]
    fn a_request_tells_the_server_its_params_and_whether_it_asks_for_a_secret() {
        let params = json!({
            "itemId": "i1", "command": "ls", "reason": "needs the network",
            "additionalPermissions": {"network": {"enabled": true}},
        });
        let mut out = Vec::new();
        turn().open_approval(
            &json!(0),
            &params,
            Responder::Command,
            RequestKind::Command,
            "i1",
            Some("ls".into()),
            &mut out,
        );
        let private = |out: &Events| {
            out.iter().find_map(|event| match event {
                ProviderEvent::RuntimeRequestUpdated { runtime_request } => {
                    runtime_request.private.clone()
                }
                _ => None,
            })
        };
        assert!(out.iter().any(|event| matches!(
            event,
            ProviderEvent::TurnItemUpdated { turn_item }
                if matches!(&turn_item.kind, TurnItemKind::ApprovalRequest { reason, .. }
                    if reason.as_deref() == Some("needs the network"))
        )));
        assert_eq!(
            private(&out),
            Some(PrivateDetails::CodexApproval {
                method: "item/commandExecution/requestApproval",
                params,
            })
        );

        for secret in [false, true] {
            let mut out = Vec::new();
            turn().open_user_input(
                &json!(1),
                &json!({"itemId": "i2", "questions": [
                    {"id": "a", "question": "Name?"},
                    {"id": "b", "question": "Key?", "isSecret": secret},
                ]}),
                &mut out,
            );
            assert_eq!(
                private(&out),
                Some(PrivateDetails::CodexQuestions { secret })
            );
        }
    }
}
