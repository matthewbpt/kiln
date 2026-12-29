//! One active Claude turn: maps CLI frames to provider events (providers.md §2.6) and holds
//! the turn's pending approvals/questions. Pure: callers feed frames and get events back.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use super::subagents::AGENT_TOOL;
use super::usage;
use crate::error::{ProviderError, Result};
use crate::events::{
    ApprovalDecision, FailureClass, InputIntent, ItemStatus, McpSignInNotice, PlanStep,
    PlanStepStatus, PrivateDetails, ProviderEvent, ProviderFailure, ProviderTurn, RequestKind,
    RuntimeRequest, RuntimeRequestStatus, SteerStatus, ThreadDisposition, TokenUsage, TurnItem,
    TurnItemKind, TurnStatus, TurnTerminal, UserInputOption, UserInputQuestion,
};
use crate::models::claude_reported_model_slug;
use crate::pending::PendingRequests;
use crate::provider::{RuntimeRequestResponse, TurnMessage};

pub(crate) type Events = Vec<ProviderEvent>;

/// Tools T3 intercepts in `can_use_tool`; their runtime requests stand for the tool call.
pub(super) const ASK_USER_QUESTION: &str = "AskUserQuestion";
pub(super) const EXIT_PLAN_MODE: &str = "ExitPlanMode";

/// What T3 tells Claude when it captures an `ExitPlanMode` plan (`ClaudeAdapterV2.ts:13616`).
pub const PLAN_CAPTURED_MESSAGE: &str = "The client captured your proposed plan. Stop here and wait for the user's feedback or implementation request in a later turn.";

/// The failure text for a 401 (`claude_result_is_error` fixture output).
pub const AUTH_FAILURE_MESSAGE: &str = "Claude could not authenticate. For subscription login, run `claude auth login` on this environment's machine, then start a new thread. For API-key authentication, check this instance's configured credentials.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum BlockKind {
    Text,
    Thinking,
}

#[derive(Default)]
struct BlockCounts {
    /// Blocks of this kind started (streamed or backfilled) for the message.
    started: usize,
    /// Blocks of this kind seen in `assistant` snapshots for the message.
    snapshotted: usize,
}

struct PendingPermission {
    cli_request_id: String,
    tool_use_id: String,
    tool_name: String,
    input: Value,
    suggestions: Option<Value>,
    kind: RequestKind,
    item_id: String,
}

struct PendingSteer {
    message_id: String,
    uuid: String,
}

pub(crate) struct ActiveTurn {
    pub turn_id: String,
    native_thread_id: String,
    /// The model the session asked for.
    model: Option<String>,
    /// The catalogue name of the model the conversation's latest reply came from.
    executed_model: Option<String>,
    items: HashMap<String, TurnItem>,
    stream_message_id: Option<String>,
    stream_blocks: HashMap<u64, String>,
    block_counts: HashMap<(String, BlockKind), BlockCounts>,
    pending: PendingRequests<PendingPermission>,
    steers: Vec<PendingSteer>,
    interrupted: bool,
    /// The uuid of the last assistant message of the conversation itself (not a subagent's):
    /// where `--resume-session-at` can rewind to.
    cursor: Option<String>,
    /// The model's context window: the last one a result reported for this session.
    context_window: Option<u64>,
    /// The merged `usage` of the assistant message being generated, and its id.
    message_usage: Option<(String, Value)>,
    /// The fill last reported, so an unchanged measurement is not sent again.
    token_usage: Option<TokenUsage>,
    /// The compaction item a `status: compacting` opened, until its boundary.
    compaction: Option<String>,
    /// A turn Claude started on its own (a wake); its `task-notification` result ends it.
    wake: bool,
    /// Usage-limit windows a `rate_limit_event` rejected during the turn, with their reset
    /// (`rejectedRateLimitTypes`, `rateLimitResetTimes`).
    rejected_limits: BTreeMap<String, Option<String>>,
    /// The last root assistant message was the CLI's rate-limit notice: its window and reset,
    /// when its `api_error_params` name them (`latestAssistantRateLimit`).
    assistant_limit: Option<(Option<String>, Option<String>)>,
}

impl ActiveTurn {
    pub fn start(
        turn_id: &str,
        native_thread_id: &str,
        model: Option<String>,
        context_window: Option<u64>,
        message: Option<&TurnMessage>,
        out: &mut Events,
    ) -> Self {
        let mut turn = Self {
            turn_id: turn_id.to_string(),
            native_thread_id: native_thread_id.to_string(),
            model,
            executed_model: None,
            items: HashMap::new(),
            stream_message_id: None,
            stream_blocks: HashMap::new(),
            block_counts: HashMap::new(),
            pending: PendingRequests::default(),
            steers: Vec::new(),
            interrupted: false,
            cursor: None,
            context_window,
            message_usage: None,
            token_usage: None,
            compaction: None,
            wake: false,
            rejected_limits: BTreeMap::new(),
            assistant_limit: None,
        };
        out.push(ProviderEvent::TurnUpdated {
            turn: turn.provider_turn(TurnStatus::Running),
        });
        if let Some(message) = message {
            turn.user_message(message, InputIntent::TurnStart, out);
        } else {
            turn.wake = true;
        }
        turn
    }

    fn provider_turn(&self, status: TurnStatus) -> ProviderTurn {
        ProviderTurn {
            id: self.turn_id.clone(),
            native_thread_id: self.native_thread_id.clone(),
            native_turn_id: None,
            status,
            model: self.executed_model.clone(),
            token_usage: self.token_usage.clone(),
        }
    }

    /// The context window a result reported, to carry into the session's next turn.
    pub fn context_window(&self) -> Option<u64> {
        self.context_window
    }

    /// Reports the context fill when `usage` measures one and it changed.
    fn report_usage(&mut self, usage: &Value, out: &mut Events) {
        let Some(measured) = usage::token_usage(usage, self.context_window) else {
            return;
        };
        if self.token_usage.as_ref() == Some(&measured) {
            return;
        }
        self.token_usage = Some(measured);
        out.push(ProviderEvent::TurnUpdated {
            turn: self.provider_turn(TurnStatus::Running),
        });
    }

    /// CLI notices and API errors arrive as assistant messages from `<synthetic>`.
    fn report_model(&mut self, model: &Value, out: &mut Events) {
        let Some(model) = model
            .as_str()
            .filter(|model| !model.is_empty() && *model != "<synthetic>")
        else {
            return;
        };
        let model = Some(claude_reported_model_slug(model));
        if self.executed_model != model {
            self.executed_model = model;
            out.push(ProviderEvent::TurnUpdated {
                turn: self.provider_turn(TurnStatus::Running),
            });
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

    pub fn steer(&mut self, message: &TurnMessage, uuid: &str, out: &mut Events) {
        self.steers.push(PendingSteer {
            message_id: message.message_id.clone(),
            uuid: uuid.to_string(),
        });
        out.push(self.steer_event(&message.message_id, SteerStatus::Pending));
        self.user_message(message, InputIntent::Steer, out);
    }

    /// Tells the user the MCP server needs a sign-in (`announceMcpSignIns`).
    pub fn announce_mcp_sign_in(&mut self, server: &str, out: &mut Events) {
        let id = format!("mcp-sign-in:{}:{server}", self.turn_id);
        let mut item = self.item(
            id.clone(),
            Some(&id),
            ItemStatus::Completed,
            TurnItemKind::SystemNotice {
                message: format!(
                    "The {server} MCP server needs a sign-in before Claude can use it."
                ),
                mcp_sign_in: Some(McpSignInNotice {
                    server: server.to_owned(),
                }),
            },
        );
        item.title = Some(format!("MCP server {server} needs a sign-in"));
        self.publish(item, out);
    }

    pub fn mark_interrupted(&mut self) {
        self.interrupted = true;
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    fn steer_event(&self, message_id: &str, status: SteerStatus) -> ProviderEvent {
        ProviderEvent::SteerUpdated {
            provider_turn_id: self.turn_id.clone(),
            message_id: message_id.to_string(),
            status,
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

    /// Feeds one SDK message (`stream_event`, `assistant`, `user`, `system`, `result`, …) of
    /// the conversation itself: a subagent's frames go to its child thread instead
    /// ([`super::subagents`]). Returns the terminal once the turn has ended.
    pub fn on_message(&mut self, frame: &Value, out: &mut Events) -> Option<TurnTerminal> {
        if !frame["parent_tool_use_id"].is_null() {
            return None;
        }
        match frame["type"].as_str()? {
            "stream_event" => self.on_stream_event(&frame["event"], out),
            "assistant" => {
                if let Some(uuid) = frame["uuid"].as_str() {
                    self.cursor = Some(uuid.to_owned());
                }
                self.assistant_limit = assistant_rate_limit(frame);
                if frame["isReplay"] != true {
                    self.report_model(&frame["message"]["model"], out);
                }
                self.on_assistant(&frame["message"], out)
            }
            "user" => self.on_tool_results(frame, out),
            "result" => return self.on_result(frame, out),
            "system" => self.on_system(frame, out),
            _ => {}
        }
        None
    }

    fn on_system(&mut self, frame: &Value, out: &mut Events) {
        match frame["subtype"].as_str() {
            Some("status") if frame["status"] == "compacting" => self.on_compacting(frame, out),
            Some("compact_boundary") => self.on_compact_boundary(frame, out),
            _ => {}
        }
    }

    /// `status: compacting` opens the compaction item (`ClaudeAdapterV2.ts:12162`).
    fn on_compacting(&mut self, frame: &Value, out: &mut Events) {
        if self.compaction.is_some() {
            return;
        }
        let Some(uuid) = frame["uuid"].as_str() else {
            return;
        };
        let mut item = self.item(
            uuid.to_owned(),
            Some(uuid),
            ItemStatus::Running,
            TurnItemKind::Compaction {
                before_token_count: None,
                after_token_count: None,
            },
        );
        item.title = Some("Compacting context".into());
        self.compaction = Some(item.id.clone());
        self.publish(item, out);
    }

    /// `compact_boundary` completes it with the token counts, and the context now holds what
    /// the boundary says is left.
    fn on_compact_boundary(&mut self, frame: &Value, out: &mut Events) {
        let metadata = &frame["compact_metadata"];
        let before = metadata["pre_tokens"].as_u64();
        let after = metadata["post_tokens"].as_u64().filter(|t| *t > 0);
        let id = match self.compaction.take() {
            Some(id) => id,
            None => {
                let Some(uuid) = frame["uuid"].as_str() else {
                    return;
                };
                let item = self.item(
                    uuid.to_owned(),
                    Some(uuid),
                    ItemStatus::Running,
                    TurnItemKind::Compaction {
                        before_token_count: None,
                        after_token_count: None,
                    },
                );
                self.items.insert(item.id.clone(), item);
                uuid.to_owned()
            }
        };
        self.update(&id, out, |item| {
            item.status = ItemStatus::Completed;
            item.title = Some("Context compacted".into());
            item.kind = TurnItemKind::Compaction {
                before_token_count: before,
                after_token_count: after,
            };
        });
        if let Some(after) = after {
            self.message_usage = None;
            self.token_usage = Some(TokenUsage {
                used_tokens: after,
                max_tokens: self.context_window,
                input_tokens: after,
                cached_input_tokens: 0,
                output_tokens: 0,
                reasoning_output_tokens: 0,
                prompt_cache_ttl_ms: None,
            });
            out.push(ProviderEvent::TurnUpdated {
                turn: self.provider_turn(TurnStatus::Running),
            });
        }
    }

    fn on_stream_event(&mut self, event: &Value, out: &mut Events) {
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                self.stream_message_id = event["message"]["id"].as_str().map(String::from);
                self.stream_blocks.clear();
                if let Some(id) = &self.stream_message_id {
                    let usage = event["message"]["usage"].clone();
                    self.message_usage = Some((id.clone(), usage.clone()));
                    self.report_usage(&usage, out);
                }
            }
            "message_delta" => {
                if let Some((id, current)) = self.message_usage.take() {
                    let merged = usage::merge_stream_usage(&current, &event["usage"]);
                    self.message_usage = Some((id, merged.clone()));
                    self.report_usage(&merged, out);
                }
            }
            "content_block_start" => {
                let Some(message_id) = self.stream_message_id.clone() else {
                    return;
                };
                let block = &event["content_block"];
                let (kind, text) = match block["type"].as_str() {
                    Some("text") => (BlockKind::Text, block["text"].as_str()),
                    Some("thinking") => (BlockKind::Thinking, block["thinking"].as_str()),
                    _ => return,
                };
                let counts = self
                    .block_counts
                    .entry((message_id.clone(), kind))
                    .or_default();
                let id = block_item_id(&message_id, kind, counts.started);
                counts.started += 1;
                if let Some(index) = event["index"].as_u64() {
                    self.stream_blocks.insert(index, id.clone());
                }
                self.append_block_text(&id, &message_id, kind, text.unwrap_or_default(), out);
            }
            "content_block_delta" => {
                let Some(id) = event["index"]
                    .as_u64()
                    .and_then(|i| self.stream_blocks.get(&i))
                    .cloned()
                else {
                    return;
                };
                let Some(message_id) = self.stream_message_id.clone() else {
                    return;
                };
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => self.append_block_text(
                        &id,
                        &message_id,
                        BlockKind::Text,
                        delta["text"].as_str().unwrap_or_default(),
                        out,
                    ),
                    Some("thinking_delta") => self.append_block_text(
                        &id,
                        &message_id,
                        BlockKind::Thinking,
                        delta["thinking"].as_str().unwrap_or_default(),
                        out,
                    ),
                    _ => {}
                }
            }
            "content_block_stop" => {
                let Some(id) = event["index"]
                    .as_u64()
                    .and_then(|i| self.stream_blocks.remove(&i))
                else {
                    return;
                };
                self.update(&id, out, |item| {
                    item.status = ItemStatus::Completed;
                    set_streaming(&mut item.kind, false);
                });
            }
            _ => {}
        }
    }

    /// Appends streamed text, creating the item on its first non-empty text.
    fn append_block_text(
        &mut self,
        id: &str,
        message_id: &str,
        kind: BlockKind,
        delta: &str,
        out: &mut Events,
    ) {
        if self.items.contains_key(id) {
            if !delta.is_empty() {
                self.update(id, out, |item| append_text(&mut item.kind, delta));
            }
            return;
        }
        if delta.is_empty() {
            return;
        }
        let item_kind = block_kind(kind, delta.to_string(), true);
        let item = self.item(
            id.to_string(),
            Some(message_id),
            ItemStatus::Running,
            item_kind,
        );
        self.publish(item, out);
    }

    fn on_assistant(&mut self, message: &Value, out: &mut Events) {
        let message_id = message["id"].as_str().unwrap_or_default().to_string();
        // A message that streamed already reported richer usage; the snapshot covers one that
        // did not.
        if self.message_usage.as_ref().map(|(id, _)| id.as_str()) != Some(message_id.as_str()) {
            self.message_usage = Some((message_id.clone(), message["usage"].clone()));
            self.report_usage(&message["usage"], out);
        }
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    self.backfill_block(&message_id, BlockKind::Text, block["text"].as_str(), out)
                }
                Some("thinking") => self.backfill_block(
                    &message_id,
                    BlockKind::Thinking,
                    block["thinking"].as_str(),
                    out,
                ),
                Some("tool_use") => self.start_tool_call(block, out),
                _ => {}
            }
        }
    }

    /// A snapshot block that did not stream becomes a completed item.
    fn backfill_block(
        &mut self,
        message_id: &str,
        kind: BlockKind,
        text: Option<&str>,
        out: &mut Events,
    ) {
        let counts = self
            .block_counts
            .entry((message_id.to_string(), kind))
            .or_default();
        let index = counts.snapshotted;
        counts.snapshotted += 1;
        if index < counts.started {
            return;
        }
        counts.started = index + 1;
        let text = text.unwrap_or_default();
        if text.is_empty() {
            return;
        }
        let item = self.item(
            block_item_id(message_id, kind, index),
            Some(message_id),
            ItemStatus::Completed,
            block_kind(kind, text.to_string(), false),
        );
        self.publish(item, out);
    }

    fn start_tool_call(&mut self, block: &Value, out: &mut Events) {
        let Some(id) = block["id"].as_str() else {
            return;
        };
        let name = block["name"].as_str().unwrap_or_default();
        self.ensure_tool_call(id, name, &block["input"], out);
    }

    fn ensure_tool_call(&mut self, id: &str, name: &str, input: &Value, out: &mut Events) {
        // A subagent launch is its `subagent` item, not a tool call (`CA:12748`).
        if self.items.contains_key(id)
            || matches!(name, ASK_USER_QUESTION | EXIT_PLAN_MODE | AGENT_TOOL)
        {
            return;
        }
        let kind = tool_item_kind(name, input);
        let mut item = self.item(id.to_string(), Some(id), ItemStatus::Running, kind);
        item.title = Some(name.to_string());
        self.publish(item, out);
    }

    fn on_tool_results(&mut self, frame: &Value, out: &mut Events) {
        for block in frame["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_result" {
                continue;
            }
            let Some(id) = block["tool_use_id"].as_str() else {
                continue;
            };
            self.update(id, out, |item| apply_tool_result(item, block));
        }
    }

    /// A `rate_limit_event` during the turn: a rejected window (with no overage to fall back on)
    /// marks the turn limited; an allowed one clears it (`ClaudeAdapterV2.ts:11604-11645`).
    pub fn on_rate_limit(&mut self, info: &Value) {
        let kind = info["rateLimitType"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        let overage = overage_allowed(info);
        if info["status"] == "rejected" && !overage {
            self.rejected_limits
                .insert(kind, reset_at_from_epoch(&info["resetsAt"]));
        } else if matches!(info["status"].as_str(), Some("allowed" | "allowed_warning")) || overage
        {
            self.rejected_limits.remove(&kind);
        }
    }

    /// `usageLimited` (`ClaudeAdapterV2.ts:13098-13107`): the turn saw rate-limit evidence and
    /// its result is an API error that a limit explains.
    fn usage_limited(&self, result: &Value) -> bool {
        let api_status = result["api_error_status"].as_u64();
        (!self.rejected_limits.is_empty() || self.assistant_limit.is_some())
            && (result["subtype"] != "success" || api_status.is_none() || api_status == Some(429))
            && matches!(
                result["terminal_reason"].as_str(),
                None | Some("api_error" | "blocking_limit")
            )
    }

    /// When the limit lifts: the latest reset of every rejected window, unknown if any window's
    /// reset is (`ClaudeAdapterV2.ts:13155-13172`).
    fn limit_reset_at(&self) -> Option<String> {
        let mut resets: Vec<&Option<String>> = self.rejected_limits.values().collect();
        if let Some((Some(kind), reset)) = &self.assistant_limit
            && !self.rejected_limits.contains_key(kind)
        {
            resets.push(reset);
        }
        if resets.is_empty() || resets.iter().any(|reset| reset.is_none()) {
            return None;
        }
        // Same format throughout, so the latest sorts last.
        resets.into_iter().flatten().max().cloned()
    }

    fn on_result(&mut self, result: &Value, out: &mut Events) -> Option<TurnTerminal> {
        // A wake's result in a user turn (one replayed into it, or one Claude ran before the
        // queued prompt) is not that turn's end: the prompt's own result follows.
        if result["origin"]["kind"] == "task-notification" && !self.wake {
            return None;
        }
        let aborted = matches!(
            result["terminal_reason"].as_str(),
            Some("aborted_streaming" | "aborted_tools")
        );
        // Steers the result echoes were read by Claude (`markSteersAccepted`).
        let echoed: Vec<&str> = result["user_message_uuids"]
            .as_array()
            .map(|u| u.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut accepted = Vec::new();
        self.steers.retain(|steer| {
            let hit = echoed.contains(&steer.uuid.as_str());
            if hit {
                accepted.push(steer.message_id.clone());
            }
            !hit
        });
        for message_id in accepted {
            out.push(self.steer_event(&message_id, SteerStatus::Completed));
        }
        // A pending steer makes Claude abort the reply in flight and continue in the same turn.
        if !self.steers.is_empty() && !self.interrupted && aborted {
            self.settle_open_items(ItemStatus::Interrupted, out);
            return None;
        }
        let failure = failure_from_result(result, self.usage_limited(result)).map(|mut failure| {
            if failure.class == FailureClass::UsageLimit {
                failure.reset_at = self.limit_reset_at();
            }
            failure
        });
        let status = if self.interrupted || aborted {
            TurnStatus::Interrupted
        } else if result["subtype"] == "success" {
            if failure.is_some() {
                TurnStatus::Failed
            } else {
                TurnStatus::Completed
            }
        } else {
            let errors = result_errors(result).join("\n").to_lowercase();
            if errors.contains("interrupt") {
                TurnStatus::Interrupted
            } else if errors.contains("cancel") {
                TurnStatus::Cancelled
            } else {
                TurnStatus::Failed
            }
        };
        // A steer this result does not echo will be Claude's next native turn, so the run
        // continues; without echoes there is no proof that turn will come
        // (`ClaudeAdapterV2.ts:13186-13194`).
        if status == TurnStatus::Completed && !self.steers.is_empty() && !echoed.is_empty() {
            return None;
        }
        let failure = (status == TurnStatus::Failed).then(|| {
            failure.unwrap_or_else(|| ProviderFailure {
                class: FailureClass::ProviderError,
                message: "Claude ended the turn with an error.".into(),
                code: result["subtype"].as_str().map(String::from),
                retryable: None,
                reset_at: None,
            })
        });
        let usage = result.get("usage").cloned();
        // The result is where Claude names the context window it ran with.
        let window = result["modelUsage"]
            .as_object()
            .and_then(|models| {
                self.model
                    .as_ref()
                    .and_then(|model| models.get(model))
                    .or_else(|| models.values().next())
            })
            .and_then(|entry| entry["contextWindow"].as_u64())
            .filter(|w| *w > 0);
        if let Some(window) = window {
            self.context_window = Some(window);
            // The last request's usage is the context; the result's own sums every request.
            let last = self
                .message_usage
                .as_ref()
                .map(|(_, last)| last.clone())
                .or_else(|| usage.clone());
            if let Some(last) = last {
                self.report_usage(&last, out);
            }
        }
        Some(self.finish(status, failure, ThreadDisposition::Reusable, usage, out))
    }

    /// The process ended before the turn did.
    pub fn on_exit(&mut self, diagnostics: Option<String>, out: &mut Events) -> TurnTerminal {
        if self.interrupted {
            return self.finish(
                TurnStatus::Interrupted,
                None,
                ThreadDisposition::Reusable,
                None,
                out,
            );
        }
        let message = match diagnostics {
            Some(tail) => format!("Claude Code exited before the turn finished.\n{tail}"),
            None => "Claude Code exited before the turn finished.".into(),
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
        let steer_status = if status == TurnStatus::Completed {
            SteerStatus::Completed
        } else {
            SteerStatus::Cancelled
        };
        for steer in std::mem::take(&mut self.steers) {
            out.push(self.steer_event(&steer.message_id, steer_status));
        }
        // The run's failure item is made from the terminal (T3's `terminal-failure`).
        TurnTerminal {
            provider_turn_id: self.turn_id.clone(),
            native_thread_id: self.native_thread_id.clone(),
            status,
            failure,
            thread_disposition,
            usage,
            native_turn_id: self.cursor.clone(),
        }
    }

    /// Items still open when the reply stops (streams cut off, tools never answered).
    fn settle_open_items(&mut self, status: ItemStatus, out: &mut Events) {
        let mut open: Vec<String> = self
            .items
            .values()
            .filter(|item| matches!(item.status, ItemStatus::Running | ItemStatus::Pending))
            .filter(|item| {
                !matches!(
                    item.kind,
                    TurnItemKind::ApprovalRequest { .. } | TurnItemKind::UserInputRequest { .. }
                )
            })
            .map(|item| item.id.clone())
            .collect();
        open.sort();
        for id in open {
            self.update(&id, out, |item| {
                item.status = status;
                set_streaming(&mut item.kind, false);
            });
        }
        self.stream_blocks.clear();
    }

    /// A `can_use_tool` control request. Returns a response to send at once, or `None` when
    /// the request now waits for the user.
    pub fn on_permission_request(
        &mut self,
        cli_request_id: &str,
        request: &Value,
        out: &mut Events,
    ) -> Option<Value> {
        let tool_name = request["tool_name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let tool_use_id = request["tool_use_id"]
            .as_str()
            .unwrap_or(cli_request_id)
            .to_string();
        let input = request["input"].clone();

        if tool_name == EXIT_PLAN_MODE {
            if let Some(markdown) = input["plan"]
                .as_str()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                let item = self.item(
                    format!("{tool_use_id}:plan"),
                    Some(&tool_use_id),
                    ItemStatus::Completed,
                    TurnItemKind::ProposedPlan {
                        markdown: markdown.to_string(),
                        streaming: false,
                    },
                );
                self.publish(item, out);
            }
            return Some(json!({
                "behavior": "deny",
                "message": PLAN_CAPTURED_MESSAGE,
                "toolUseID": tool_use_id,
            }));
        }

        self.ensure_tool_call(&tool_use_id, &tool_name, &input, out);
        let item_id = format!("{tool_use_id}:request");
        let (kind, item_kind) = if tool_name == ASK_USER_QUESTION {
            (
                RequestKind::UserInput,
                TurnItemKind::UserInputRequest {
                    request_id: tool_use_id.clone(),
                    questions: user_input_questions(&input),
                    response_mode: None,
                },
            )
        } else {
            let kind = request_kind(&tool_name);
            let prompt = input["command"]
                .as_str()
                .filter(|c| !c.trim().is_empty())
                .or_else(|| request["title"].as_str())
                .or_else(|| request["description"].as_str())
                .or_else(|| request["decision_reason"].as_str())
                .unwrap_or(&tool_name)
                .to_string();
            (
                kind,
                TurnItemKind::ApprovalRequest {
                    request_id: tool_use_id.clone(),
                    request_kind: kind,
                    prompt: Some(prompt),
                    reason: None,
                    app_name: None,
                    options: None,
                },
            )
        };
        let entry = PendingPermission {
            cli_request_id: cli_request_id.to_string(),
            tool_use_id: tool_use_id.clone(),
            tool_name: tool_name.clone(),
            input,
            suggestions: request.get("permission_suggestions").cloned(),
            kind,
            item_id: item_id.clone(),
        };
        let mut opened = self.request_event(
            &tool_use_id,
            &entry,
            RuntimeRequestStatus::Pending,
            None,
            None,
        );
        if kind != RequestKind::UserInput {
            opened = opened.telling(PrivateDetails::ClaudeTool {
                tool: tool_name.clone(),
                input: entry.input.clone(),
            });
        }
        out.push(opened);
        let mut item = self.item(item_id, Some(&tool_use_id), ItemStatus::Waiting, item_kind);
        item.title = Some(tool_name);
        self.publish(item, out);
        self.pending.insert(tool_use_id, entry);
        None
    }

    fn request_event(
        &self,
        request_id: &str,
        entry: &PendingPermission,
        status: RuntimeRequestStatus,
        decision: Option<ApprovalDecision>,
        answers: Option<Map<String, Value>>,
    ) -> ProviderEvent {
        ProviderEvent::RuntimeRequestUpdated {
            runtime_request: RuntimeRequest {
                id: request_id.to_string(),
                provider_turn_id: self.turn_id.clone(),
                native_request_ref: Some(entry.cli_request_id.clone()),
                kind: entry.kind,
                status,
                decision,
                answers,
                private: None,
            },
        }
    }

    /// Answers a pending request. Returns the CLI request id and the `PermissionResult`.
    pub fn respond(
        &mut self,
        response: &RuntimeRequestResponse,
        out: &mut Events,
    ) -> Result<(String, Value)> {
        let entry = self
            .pending
            .take(&response.request_id)
            .ok_or_else(|| ProviderError::UnknownRuntimeRequest(response.request_id.clone()))?;
        let result = if entry.kind == RequestKind::UserInput {
            let answers = response.answers.clone().unwrap_or_default();
            let mut result = question_answer(&entry.input, &answers);
            result["toolUseID"] = json!(entry.tool_use_id);
            result
        } else {
            let decision = response.decision.unwrap_or(ApprovalDecision::Decline);
            if decision == ApprovalDecision::Cancel {
                self.interrupted = true;
            }
            permission_result(&entry, decision, response.feedback.as_deref())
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
        Ok((entry.cli_request_id, result))
    }

    /// The CLI withdrew a request (`control_cancel_request`).
    pub fn on_cancel_request(&mut self, cli_request_id: &str, out: &mut Events) {
        if let Some((request_id, entry)) = self
            .pending
            .take_where(|e| e.cli_request_id == cli_request_id)
        {
            self.cancel_request(&request_id, &entry, out);
        }
    }

    fn cancel_request(&mut self, request_id: &str, entry: &PendingPermission, out: &mut Events) {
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

/// `permissionResultFromDecision` (`ClaudeAdapterV2.ts:4962-5004`).
fn permission_result(
    entry: &PendingPermission,
    decision: ApprovalDecision,
    feedback: Option<&str>,
) -> Value {
    let suggestions = entry.suggestions.as_ref();
    let mut result = permission_decision(
        &entry.tool_name,
        &entry.input,
        suggestions,
        decision,
        feedback,
    );
    result["toolUseID"] = json!(entry.tool_use_id);
    result["decisionClassification"] = json!(match decision {
        ApprovalDecision::Accept => "user_temporary",
        ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways => "user_permanent",
        ApprovalDecision::Decline | ApprovalDecision::Cancel => "user_reject",
    });
    result
}

/// What Claude is told of a decision, whichever way it takes answers.
pub(super) fn permission_decision(
    tool_name: &str,
    input: &Value,
    suggestions: Option<&Value>,
    decision: ApprovalDecision,
    feedback: Option<&str>,
) -> Value {
    match decision {
        ApprovalDecision::Accept
        | ApprovalDecision::AcceptForSession
        | ApprovalDecision::AcceptAlways => {
            let mut result = json!({"behavior": "allow", "updatedInput": input});
            if decision != ApprovalDecision::Accept {
                result["updatedPermissions"] = session_permission_updates(tool_name, suggestions);
            }
            result
        }
        ApprovalDecision::Decline | ApprovalDecision::Cancel => {
            let feedback = feedback.map(str::trim).filter(|f| !f.is_empty());
            let message = match (feedback, decision) {
                (Some(f), _) => format!("The user declined this tool call and said:\n{f}"),
                (None, ApprovalDecision::Cancel) => "User cancelled tool execution.".into(),
                (None, _) => "User declined tool execution.".into(),
            };
            let mut result = json!({"behavior": "deny", "message": message});
            if decision == ApprovalDecision::Cancel {
                result["interrupt"] = json!(true);
            }
            result
        }
    }
}

/// `toSessionPermissionUpdates`: the CLI's suggestions re-targeted at the session, or a rule
/// allowing the tool.
fn session_permission_updates(tool_name: &str, suggestions: Option<&Value>) -> Value {
    let updates: Vec<Value> = suggestions
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| {
            let mut s = s.clone();
            s["destination"] = json!("session");
            s
        })
        .collect();
    if updates.is_empty() {
        json!([{"type": "addRules", "rules": [{"toolName": tool_name}], "behavior": "allow", "destination": "session"}])
    } else {
        Value::Array(updates)
    }
}

/// The answers to the `AskUserQuestion` that has this input.
pub(super) fn question_answer(input: &Value, answers: &Map<String, Value>) -> Value {
    json!({
        "behavior": "allow",
        "updatedInput": {"questions": input["questions"], "answers": sdk_answers(answers)},
    })
}

/// `claudeSdkUserInputAnswers`: every answer becomes a string; multi-select joins with ", ".
fn sdk_answers(answers: &Map<String, Value>) -> Value {
    let mapped: Map<String, Value> = answers
        .iter()
        .map(|(question, answer)| {
            let text = match answer {
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            (question.clone(), Value::String(text))
        })
        .collect();
    Value::Object(mapped)
}

/// `claudeUserInputQuestions`: AskUserQuestion input → questions keyed by their text.
pub(super) fn user_input_questions(input: &Value) -> Vec<UserInputQuestion> {
    let trimmed = |v: &Value| v.as_str().map(str::trim).unwrap_or_default().to_string();
    input["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, q)| {
            let question = trimmed(&q["question"]);
            if question.is_empty() {
                return None;
            }
            let header = Some(trimmed(&q["header"]))
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| format!("Question {}", index + 1));
            let options = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| {
                    let label = trimmed(&o["label"]);
                    if label.is_empty() {
                        return None;
                    }
                    let description = Some(trimmed(&o["description"]))
                        .filter(|d| !d.is_empty())
                        .unwrap_or_else(|| label.clone());
                    Some(UserInputOption {
                        label,
                        description,
                        value: None,
                        preview: o["preview"].as_str().map(String::from),
                    })
                })
                .collect();
            Some(UserInputQuestion {
                id: question.clone(),
                header,
                question,
                options,
                multi_select: q["multiSelect"] == true,
                allow_custom_answer: None,
                required: None,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolItem {
    Command,
    FileChange,
    WebSearch,
    TodoList,
    Dynamic,
}

/// How a native tool is shown and which approval kind it asks for.
struct ToolClassification {
    item: ToolItem,
    request_kind: RequestKind,
}

/// `CLAUDE_KNOWN_TOOL_CLASSIFICATIONS` (`ClaudeAdapterV2.ts:4168-4192`).
fn classify_tool(name: &str) -> ToolClassification {
    let normalized: String = name
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect();
    let (item, request_kind) = match normalized.as_str() {
        "bash" => (ToolItem::Command, RequestKind::Command),
        "edit" | "multiedit" | "notebookedit" | "write" => {
            (ToolItem::FileChange, RequestKind::FileChange)
        }
        "glob" | "grep" | "ls" | "read" => (ToolItem::Dynamic, RequestKind::FileRead),
        "webfetch" | "websearch" => (ToolItem::WebSearch, RequestKind::Command),
        "todowrite" => (ToolItem::TodoList, RequestKind::Command),
        _ => (ToolItem::Dynamic, RequestKind::Command),
    };
    ToolClassification { item, request_kind }
}

/// What allowing a call of the tool would allow.
pub(super) fn request_kind(tool: &str) -> RequestKind {
    classify_tool(tool).request_kind
}

pub(super) fn tool_item_kind(name: &str, input: &Value) -> TurnItemKind {
    let text = |key: &str| input[key].as_str().map(String::from);
    match classify_tool(name).item {
        ToolItem::Command => TurnItemKind::CommandExecution {
            input: text("command").unwrap_or_default(),
            output: None,
            exit_code: None,
        },
        ToolItem::FileChange => TurnItemKind::FileChange {
            file_name: text("file_path")
                .or_else(|| text("notebook_path"))
                .unwrap_or_else(|| name.to_string()),
            old_str: text("old_string"),
            new_str: text("new_string").or_else(|| text("content")),
            diff_str: None,
            changes: Vec::new(),
        },
        ToolItem::WebSearch => TurnItemKind::WebSearch {
            patterns: text("query").or_else(|| text("url")).map(|p| vec![p]),
        },
        ToolItem::TodoList => TurnItemKind::TodoList {
            steps: todo_steps(input),
        },
        ToolItem::Dynamic => TurnItemKind::DynamicTool {
            tool_name: name.to_string(),
            input: input.clone(),
            output: None,
        },
    }
}

/// `claudeTodoSteps`.
fn todo_steps(input: &Value) -> Vec<PlanStep> {
    input["todos"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, todo)| {
            let text = todo["content"].as_str().map(str::trim).unwrap_or_default();
            (!text.is_empty()).then(|| PlanStep {
                id: format!("todo-{index}"),
                text: text.to_string(),
                status: match todo["status"].as_str() {
                    Some("completed") => PlanStepStatus::Completed,
                    Some("in_progress") => PlanStepStatus::Running,
                    _ => PlanStepStatus::Pending,
                },
            })
        })
        .collect()
}

pub(super) fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Ends a tool call with its `tool_result` block: failed or completed, with its output.
pub(super) fn apply_tool_result(item: &mut TurnItem, block: &Value) {
    let output = tool_result_text(&block["content"]);
    item.status = if block["is_error"] == true {
        ItemStatus::Failed
    } else {
        ItemStatus::Completed
    };
    match &mut item.kind {
        TurnItemKind::CommandExecution { output: o, .. } => *o = Some(output),
        TurnItemKind::DynamicTool { output: o, .. } => *o = Some(Value::String(output)),
        _ => {}
    }
}

pub(super) fn block_item_id(message_id: &str, kind: BlockKind, index: usize) -> String {
    let kind = match kind {
        BlockKind::Text => "text",
        BlockKind::Thinking => "thinking",
    };
    format!("{message_id}:{kind}:{index}")
}

pub(super) fn block_kind(kind: BlockKind, text: String, streaming: bool) -> TurnItemKind {
    match kind {
        BlockKind::Text => TurnItemKind::AssistantMessage {
            text,
            streaming,
            delivery: None,
        },
        BlockKind::Thinking => TurnItemKind::Reasoning { text, streaming },
    }
}

fn append_text(kind: &mut TurnItemKind, delta: &str) {
    if let TurnItemKind::AssistantMessage { text, .. } | TurnItemKind::Reasoning { text, .. } = kind
    {
        text.push_str(delta);
    }
}

fn set_streaming(kind: &mut TurnItemKind, value: bool) {
    if let TurnItemKind::AssistantMessage { streaming, .. }
    | TurnItemKind::Reasoning { streaming, .. }
    | TurnItemKind::ProposedPlan { streaming, .. } = kind
    {
        *streaming = value;
    }
}

fn result_errors(result: &Value) -> Vec<&str> {
    result["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

const CONTEXT_WINDOW_FULL_ERROR: &str = "Claude stopped: the prompt exceeds the model's context window. Run /compact or start a new thread.";

/// The failure message a limited turn gets when no API status explains it (`failureHint`).
const USAGE_LIMIT_HINT: &str =
    "Claude usage limit reached. Send the message again once the limit resets.";

/// Overage lets the account keep going past a rejected window.
fn overage_allowed(info: &Value) -> bool {
    matches!(
        info["overageStatus"].as_str(),
        Some("allowed" | "allowed_warning")
    ) || info["isUsingOverage"] == true
        || info["overageInUse"] == true
}

/// `claudeUsageLimitResetAt`: epoch seconds as an ISO time.
fn reset_at_from_epoch(value: &Value) -> Option<String> {
    let millis = value.as_f64()? * 1000.0;
    if !millis.is_finite() || millis <= 0.0 || millis >= 8.64e15 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// A root assistant message that is the CLI's rate-limit notice (`error: "rate_limit"`): its
/// window and reset when `api_error_params` show a rejection without overage
/// (`isClaudeBlockedAssistantRateLimit`, `ClaudeAdapterV2.ts:12080-12095`).
fn assistant_rate_limit(frame: &Value) -> Option<(Option<String>, Option<String>)> {
    if frame["error"] != "rate_limit" {
        return None;
    }
    let info = &frame["api_error_params"]["rate_limit_info"];
    if info["status"] != "rejected" || overage_allowed(info) {
        return Some((None, None));
    }
    let kind = info["rateLimitType"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    Some((Some(kind), reset_at_from_epoch(&info["resetsAt"])))
}

/// `terminalResultError`: terminal reasons that fail a turn even under a `success` envelope.
/// A usage-limit `hint` names what `api_error` and `blocking_limit` meant.
fn terminal_reason_error(reason: Option<&str>, hint: Option<&'static str>) -> Option<&'static str> {
    Some(match reason? {
        "api_error" => hint.unwrap_or("Claude gave up after repeated API errors."),
        "malformed_tool_use_exhausted" => "Claude gave up after repeated malformed tool calls.",
        "budget_exhausted" => "Claude stopped: the turn's token budget was exhausted.",
        "structured_output_retry_exhausted" => {
            "Claude could not produce the requested structured output."
        }
        "tool_deferred_unavailable" => {
            "Claude could not resume a deferred tool call: the tool is no longer available."
        }
        "turn_setup_failed" => "Claude could not start the turn.",
        // blocking_limit also means context exhaustion; only rate-limit evidence sets the hint.
        "blocking_limit" => hint.unwrap_or(CONTEXT_WINDOW_FULL_ERROR),
        "prompt_too_long" => CONTEXT_WINDOW_FULL_ERROR,
        "rapid_refill_breaker" => {
            "Claude stopped: the context refilled too quickly after compaction."
        }
        "image_error" => "Claude stopped: an image in the conversation could not be processed.",
        "model_error" => "Claude stopped: the model returned an error.",
        _ => return None,
    })
}

/// The turn's failure, if the result reports one (`ClaudeAdapterV2.ts:5380-5452`, without
/// gateway reset times). As in TS, a `success` result with `is_error` but neither an API
/// status, a failing terminal reason nor usage-limit evidence (`usage_limited`) is not a failure.
fn failure_from_result(result: &Value, usage_limited: bool) -> Option<ProviderFailure> {
    // `failureHint`: what a limited turn's `api_error` / `blocking_limit` meant.
    let hint = usage_limited.then_some(USAGE_LIMIT_HINT);
    let api_status = result["api_error_status"].as_u64();
    let terminal_reason = result["terminal_reason"].as_str();
    let class = if api_status == Some(429)
        || usage_limited
        || result["api_error_type"] == "rate_limit_error"
    {
        FailureClass::UsageLimit
    } else {
        FailureClass::ProviderError
    };
    let failure = |message: String, code: String, retryable: Option<bool>| {
        Some(ProviderFailure {
            class,
            message,
            code: Some(code),
            retryable,
            reset_at: None,
        })
    };
    if result["subtype"] != "success" {
        let errors = result_errors(result);
        let message = errors
            .iter()
            .find(|e| !e.starts_with("[ede_diagnostic]"))
            .map(|e| e.to_string())
            .or_else(|| terminal_reason_error(terminal_reason, hint).map(String::from))
            .unwrap_or_else(|| errors.join("\n"));
        let code = result["subtype"].as_str().unwrap_or("error").to_string();
        return failure(message, code, None);
    }
    let code = match api_status {
        Some(status) => format!("api_error_{status}"),
        None => terminal_reason.unwrap_or("sdk_result_error").to_string(),
    };
    let result_text = result["result"].as_str().unwrap_or_default();
    let is_error = result["is_error"] == true;
    match api_status {
        Some(529) => {
            let message = "Claude API is overloaded (529). Try again shortly.";
            return failure(message.into(), code, Some(true));
        }
        Some(429) => {
            let message = "Claude API rate limit reached. Try again later.";
            return failure(message.into(), code, Some(true));
        }
        Some(401 | 403) if is_error => return failure(AUTH_FAILURE_MESSAGE.into(), code, None),
        _ => {}
    }
    if let Some(message) = terminal_reason_error(terminal_reason, hint) {
        let message = if hint.is_none()
            && terminal_reason == Some("api_error")
            && result_text.starts_with("API Error:")
        {
            result_text.chars().take(500).collect()
        } else {
            message.to_string()
        };
        return failure(message, code, None);
    }
    if is_error && api_status.is_some() {
        return failure(result_text.to_string(), code, None);
    }
    if let (true, Some(hint)) = (is_error, hint) {
        return failure(hint.to_string(), code, None);
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn turn() -> ActiveTurn {
        ActiveTurn::start("turn-1", "native-1", None, None, None, &mut Vec::new())
    }

    fn limit_notice(reset: Option<i64>) -> Value {
        json!({
            "type": "assistant", "parent_tool_use_id": null, "uuid": "u-limit", "error": "rate_limit",
            "message": {"id": "m-limit", "model": "<synthetic>", "role": "assistant",
                        "content": [{"type": "text", "text": "You've hit your session limit"}]},
            "api_error_params": {"rate_limit_info": {
                "status": "rejected", "rateLimitType": "five_hour", "resetsAt": reset}},
        })
    }

    fn blocking_limit_result() -> Value {
        json!({"type": "result", "subtype": "success", "is_error": true,
               "api_error_status": null, "terminal_reason": "blocking_limit",
               "result": "You've hit your session limit · resets 11:10am (Australia/Sydney)"})
    }

    fn failure_of(turn: &mut ActiveTurn, result: &Value) -> ProviderFailure {
        let terminal = turn.on_message(result, &mut Vec::new()).expect("terminal");
        assert_eq!(terminal.status, TurnStatus::Failed);
        terminal.failure.expect("failure")
    }

    #[test]
    fn only_the_conversations_own_replies_say_which_model_ran() {
        let mut turn = ActiveTurn::start(
            "turn-1",
            "native-1",
            Some("opus".into()),
            None,
            None,
            &mut Vec::new(),
        );
        let mut say = |model: &str, parent: Value, replayed: bool| {
            let mut out = Vec::new();
            turn.on_message(
                &json!({"type": "assistant", "parent_tool_use_id": parent, "isReplay": replayed,
                    "message": {"id": "m", "model": model, "content": []}}),
                &mut out,
            );
            turn.provider_turn(TurnStatus::Running).model
        };
        // Asking for a model says nothing of what ran.
        assert_eq!(say("<synthetic>", Value::Null, false), None);
        assert_eq!(say("claude-sonnet-5-5", json!("toolu_1"), false), None);
        assert_eq!(say("claude-sonnet-5-5", Value::Null, true), None);
        let ran = Some("claude-opus-4-5".to_owned());
        assert_eq!(say("claude-opus-4-5-20251101", Value::Null, false), ran);
        assert_eq!(say("<synthetic>", Value::Null, false), ran);
        assert_eq!(say("claude-haiku-5-5", json!("toolu_1"), false), ran);
    }

    /// Without an API status, only the rate-limit notice tells a usage limit from a full context.
    #[test]
    fn a_limit_notice_makes_a_blocking_limit_a_usage_limit_with_its_reset() {
        let mut limited = turn();
        limited.on_message(&limit_notice(Some(1_796_316_000)), &mut Vec::new());
        let failure = failure_of(&mut limited, &blocking_limit_result());
        assert_eq!(failure.class, FailureClass::UsageLimit);
        assert_eq!(failure.message, USAGE_LIMIT_HINT);
        assert_eq!(
            failure.reset_at.as_deref(),
            Some("2026-12-03T16:40:00.000Z")
        );

        let failure = failure_of(&mut turn(), &blocking_limit_result());
        assert_eq!(failure.class, FailureClass::ProviderError);
        assert_eq!(failure.message, CONTEXT_WINDOW_FULL_ERROR);
    }

    #[test]
    fn the_reset_is_unknown_when_a_rejected_window_does_not_name_one() {
        let mut limited = turn();
        limited.on_rate_limit(&json!({"status": "rejected", "rateLimitType": "seven_day"}));
        limited.on_message(&limit_notice(Some(1_796_316_000)), &mut Vec::new());
        let failure = failure_of(&mut limited, &blocking_limit_result());
        assert_eq!(failure.class, FailureClass::UsageLimit);
        assert_eq!(failure.reset_at, None);
    }

    #[test]
    fn an_allowed_window_or_overage_is_no_limit() {
        let mut cleared = turn();
        cleared.on_rate_limit(
            &json!({"status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1}),
        );
        cleared.on_rate_limit(&json!({"status": "allowed", "rateLimitType": "five_hour"}));
        assert_eq!(
            failure_of(&mut cleared, &blocking_limit_result()).class,
            FailureClass::ProviderError
        );

        let mut overage = turn();
        overage.on_rate_limit(&json!({"status": "rejected", "rateLimitType": "five_hour",
                                      "overageStatus": "allowed"}));
        assert_eq!(
            failure_of(&mut overage, &blocking_limit_result()).class,
            FailureClass::ProviderError
        );
    }

    /// The reason every client shows is untouched; the exact input goes only to the server.
    #[test]
    fn an_approval_tells_the_server_its_exact_input_and_clients_nothing_new() {
        let input = json!({"command": "ls", "dangerouslyDisableSandbox": true});
        let mut out = Vec::new();
        turn().on_permission_request(
            "cli-1",
            &json!({"tool_name": "Bash", "tool_use_id": "t1", "input": input}),
            &mut out,
        );
        let reason = out.iter().find_map(|event| match event {
            ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                TurnItemKind::ApprovalRequest { reason, .. } => Some(reason.clone()),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(reason, Some(None));
        let private = out.iter().find_map(|event| match event {
            ProviderEvent::RuntimeRequestUpdated { runtime_request } => {
                assert!(
                    !serde_json::to_string(runtime_request)
                        .unwrap()
                        .contains("private")
                );
                runtime_request.private.clone()
            }
            _ => None,
        });
        assert_eq!(
            private,
            Some(PrivateDetails::ClaudeTool {
                tool: "Bash".into(),
                input,
            })
        );
    }
}
