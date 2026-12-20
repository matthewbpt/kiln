//! Claude's own subagents (its `Agent` tool), as T3's adapter projects them: each one a
//! [`NativeSubagent`] snapshot, and its conversation (thinking, replies, tool calls, result) as
//! items of its child thread, kept out of the parent turn (`ClaudeAdapterV2.ts`, `updateClaudeSubagentNode`).
//!
//! Subagents belong to the session, not a turn: background ones outlive the turn that launched
//! them, and their frames arrive between turns too.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::turn::{Events, tool_item_kind, tool_result_text};
use crate::events::{ItemStatus, NativeSubagent, ProviderEvent, TurnItem, TurnItemKind};

/// The tool Claude launches a subagent with. T3 never matches `Task`.
const AGENT_TOOL: &str = "Agent";
/// Launches and owners whose frames are held until their `task_started` (`CA:5877-5878`).
const PENDING_CAP: usize = 64;
const PENDING_FRAME_CAP: usize = 256;

/// What an `Agent` call said before its task started.
#[derive(Default)]
struct Launch {
    model: Option<String>,
    /// The subagent that made the call, by its own launch's tool-use id.
    owner_tool_use_id: Option<String>,
}

struct Subagent {
    snapshot: NativeSubagent,
    backgrounded: bool,
    /// The last reply's text and its message id: a result that repeats it is not shown again.
    last_text: Option<(Option<String>, String)>,
    /// Child tool calls still running, by tool-use id.
    open_calls: HashMap<String, TurnItem>,
}

/// How a frame goes on after the subagents have seen it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// The parent turn (or the idle buffer) sees it too.
    Parent,
    /// It was a subagent's own: the parent never sees it.
    Consumed,
}

#[derive(Default)]
pub(crate) struct Subagents {
    launches: Vec<(String, Launch)>,
    by_task: HashMap<String, Subagent>,
    task_by_tool_use: HashMap<String, String>,
    /// Frames of launches whose task has not started yet, oldest owner first.
    pending: Vec<(String, Vec<Value>)>,
    /// Tasks Claude ran in the background as part of another subagent: they never wake the root.
    nested: HashSet<String>,
    seen: usize,
}

impl Subagents {
    /// Whether `task_id` is a subagent's own background task (`spawn_depth > 1`).
    pub fn is_nested(&self, task_id: &str) -> bool {
        self.nested.contains(task_id)
    }

    /// Takes in a frame. `turn` is the running turn, if any; `parent_model` the session's model.
    pub fn on_frame(
        &mut self,
        frame: &Value,
        turn: Option<&str>,
        parent_model: Option<&str>,
        out: &mut Events,
    ) -> Route {
        let parent = frame["parent_tool_use_id"].as_str();
        let kind = frame["type"].as_str().unwrap_or_default();
        if let Some(parent) = parent {
            if kind == "stream_event" {
                // Only snapshots reach a child thread (`CA:11881`).
                return Route::Consumed;
            }
            match self.task_by_tool_use.get(parent).cloned() {
                Some(task_id) => self.on_child_frame(&task_id, parent, frame, out),
                None => self.hold(parent, frame),
            }
            return Route::Consumed;
        }
        match (kind, frame["subtype"].as_str().unwrap_or_default()) {
            ("assistant", _) => self.remember_launches(frame, None, parent_model),
            ("user", _) => self.on_launch_results(frame, None, out),
            ("system", "task_started") => self.on_task_started(frame, turn, out),
            ("system", "task_progress") => self.on_task_progress(frame, out),
            ("system", "task_notification") => self.on_task_notification(frame, out),
            _ => {}
        }
        Route::Parent
    }

    /// Ends the subagents a turn launched that are still running: the turn was stopped.
    pub fn end_turn(&mut self, turn_id: &str, status: ItemStatus, out: &mut Events) {
        let mut open: Vec<String> = self
            .by_task
            .values()
            .filter(|s| s.snapshot.status == ItemStatus::Running)
            .filter(|s| s.snapshot.provider_turn_id == turn_id)
            .map(|s| s.snapshot.task_id.clone())
            .collect();
        open.sort();
        for task_id in open {
            self.settle(&task_id, status, None, out);
        }
    }

    /// Ends every subagent still running: Claude exited. A stopped turn's subagents end
    /// cancelled, the rest failed (`CA:10703-10743`).
    pub fn end_all(&mut self, status: ItemStatus, out: &mut Events) {
        let mut open: Vec<String> = self
            .by_task
            .values()
            .filter(|s| s.snapshot.status == ItemStatus::Running)
            .map(|s| s.snapshot.task_id.clone())
            .collect();
        open.sort();
        for task_id in open {
            self.settle(&task_id, status, None, out);
        }
    }

    fn hold(&mut self, tool_use_id: &str, frame: &Value) {
        if let Some((_, frames)) = self.pending.iter_mut().find(|(id, _)| id == tool_use_id) {
            if frames.len() < PENDING_FRAME_CAP {
                frames.push(frame.clone());
            } else {
                tracing::warn!(tool_use_id, "subagent frames dropped before its start");
            }
            return;
        }
        self.pending
            .push((tool_use_id.to_owned(), vec![frame.clone()]));
        if self.pending.len() > PENDING_CAP {
            let (dropped, _) = self.pending.remove(0);
            tracing::warn!(
                tool_use_id = dropped,
                "subagent frames dropped before its start"
            );
        }
    }

    /// `Agent` calls in an assistant frame: what each launch says before its task starts
    /// (`rememberClaudeSubagentLaunch`). `"inherit"` is the session's model for a root launch;
    /// a nested one takes its owner's when it starts.
    fn remember_launches(
        &mut self,
        frame: &Value,
        owner: Option<&str>,
        parent_model: Option<&str>,
    ) {
        for block in frame["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_use" || block["name"] != AGENT_TOOL {
                continue;
            }
            let Some(id) = block["id"].as_str() else {
                continue;
            };
            if self.task_by_tool_use.contains_key(id) {
                continue;
            }
            let model = match block["input"]["model"].as_str().map(str::trim) {
                Some("inherit") => owner
                    .is_none()
                    .then(|| parent_model.map(String::from))
                    .flatten(),
                Some(requested) if !requested.is_empty() => Some(canonical_model(requested)),
                _ => None,
            };
            let launch = Launch {
                model,
                owner_tool_use_id: owner.map(String::from),
            };
            self.launches.retain(|(known, _)| known != id);
            self.launches.push((id.to_owned(), launch));
            if self.launches.len() > PENDING_CAP {
                self.launches.remove(0);
            }
        }
    }

    fn on_task_started(&mut self, frame: &Value, turn: Option<&str>, out: &mut Events) {
        // Background shells stay what BG1 makes of them.
        if frame["task_type"] == "local_bash" {
            return;
        }
        let (Some(task_id), Some(tool_use_id)) =
            (frame["task_id"].as_str(), frame["tool_use_id"].as_str())
        else {
            // `context: fork` skills name no tool call; out of scope.
            return;
        };
        if frame["spawn_depth"].as_u64().is_some_and(|depth| depth > 1) {
            self.nested.insert(task_id.to_owned());
        }
        // A finished subagent resumed with `SendMessage` starts again under a new tool-use id;
        // reopening it is out of scope.
        if self.by_task.contains_key(task_id) {
            return;
        }
        let launch = self
            .launches
            .iter()
            .position(|(id, _)| id == tool_use_id)
            .map(|i| self.launches.remove(i).1)
            .unwrap_or_default();
        let owner = launch
            .owner_tool_use_id
            .as_deref()
            .and_then(|id| self.task_by_tool_use.get(id))
            .and_then(|task| self.by_task.get(task));
        // The turn that launched it: the running one, else its owner's.
        let Some(provider_turn_id) = owner
            .map(|owner| owner.snapshot.provider_turn_id.clone())
            .or_else(|| turn.map(String::from))
        else {
            // A root launch between turns: the wake turn will replay it.
            return;
        };
        let model = launch
            .model
            .or_else(|| owner.and_then(|owner| owner.snapshot.model.clone()));
        let owner_task_id = owner.map(|owner| owner.snapshot.task_id.clone());
        self.seen += 1;
        let text = |key: &str| frame[key].as_str().map(String::from);
        let snapshot = NativeSubagent {
            task_id: task_id.to_owned(),
            provider_turn_id,
            owner_task_id,
            title: text("description"),
            prompt: text("prompt").unwrap_or_default(),
            model,
            status: ItemStatus::Running,
            progress: None,
            result: None,
            ordinal: self.seen,
        };
        self.by_task.insert(
            task_id.to_owned(),
            Subagent {
                snapshot,
                backgrounded: frame["is_backgrounded"] == true,
                last_text: None,
                open_calls: HashMap::new(),
            },
        );
        self.task_by_tool_use
            .insert(tool_use_id.to_owned(), task_id.to_owned());
        self.publish(task_id, out);
        // Frames that came before the start now have somewhere to go.
        if let Some(i) = self.pending.iter().position(|(id, _)| id == tool_use_id) {
            let (_, frames) = self.pending.remove(i);
            for held in frames {
                self.on_child_frame(task_id, tool_use_id, &held, out);
            }
        }
    }

    /// `task_progress`: the running subagent's progress line. Background tasks' progress is
    /// not shown (`CA:12618-12642`).
    fn on_task_progress(&mut self, frame: &Value, out: &mut Events) {
        let Some(task_id) = frame["task_id"].as_str() else {
            return;
        };
        let progress = frame["description"].as_str().unwrap_or_default().trim();
        let Some(subagent) = self.by_task.get_mut(task_id) else {
            return;
        };
        if progress.is_empty()
            || subagent.backgrounded
            || subagent.snapshot.status != ItemStatus::Running
            || subagent.snapshot.progress.as_deref() == Some(progress)
        {
            return;
        }
        subagent.snapshot.progress = Some(progress.to_owned());
        self.publish(task_id, out);
    }

    /// `task_notification`: the subagent ended, its summary the result so far.
    fn on_task_notification(&mut self, frame: &Value, out: &mut Events) {
        let Some(task_id) = frame["task_id"].as_str() else {
            return;
        };
        if !self.by_task.contains_key(task_id) {
            return;
        }
        let status = match frame["status"].as_str() {
            Some("completed") => ItemStatus::Completed,
            Some("stopped") => ItemStatus::Cancelled,
            _ => ItemStatus::Failed,
        };
        let summary = frame["summary"].as_str().map(String::from);
        self.settle(task_id, status, summary, out);
    }

    /// Tool results of `Agent` calls in a user frame: a foreground launch's result ends it
    /// (`CA:12791-12820`); a background launch's acknowledgement does not.
    fn on_launch_results(&mut self, frame: &Value, own: Option<&str>, out: &mut Events) {
        let blocks: Vec<&Value> = frame["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .collect();
        let structured = (blocks.len() == 1).then(|| &frame["tool_use_result"]);
        for block in blocks {
            let Some(id) = block["tool_use_id"].as_str() else {
                continue;
            };
            // A foreground fork's stream opens with a placeholder result for its own launch.
            if own == Some(id) {
                continue;
            }
            let Some(task_id) = self.task_by_tool_use.get(id).cloned() else {
                continue;
            };
            let failed = block["is_error"] == true;
            if !failed && async_launch_ack(block, structured) {
                continue;
            }
            let status = if failed {
                ItemStatus::Failed
            } else {
                ItemStatus::Completed
            };
            let result = subagent_result_text(&block["content"]);
            let result = (!result.is_empty()).then_some(result);
            self.settle(&task_id, status, result, out);
        }
    }

    /// A frame of the subagent's own conversation.
    fn on_child_frame(&mut self, task_id: &str, own: &str, frame: &Value, out: &mut Events) {
        match frame["type"].as_str().unwrap_or_default() {
            "assistant" => {
                self.remember_launches(frame, Some(own), None);
                self.on_child_assistant(task_id, frame, out);
            }
            "user" => {
                self.on_launch_results(frame, Some(own), out);
                self.on_child_tool_results(task_id, frame, out);
            }
            _ => {}
        }
    }

    fn on_child_assistant(&mut self, task_id: &str, frame: &Value, out: &mut Events) {
        let message = &frame["message"];
        // "<synthetic>" names CLI notices, not the subagent's model.
        let model = message["model"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != "<synthetic>")
            .map(canonical_model);
        let Some(subagent) = self.by_task.get_mut(task_id) else {
            return;
        };
        if let Some(model) = model
            && subagent.snapshot.status == ItemStatus::Running
            && subagent.snapshot.model.as_ref() != Some(&model)
        {
            subagent.snapshot.model = Some(model);
            self.publish(task_id, out);
        }
        let Some(subagent) = self.by_task.get_mut(task_id) else {
            return;
        };
        let uuid = frame["uuid"].as_str().unwrap_or_default();
        let turn_id = subagent.snapshot.provider_turn_id.clone();
        let content = message["content"].as_array().cloned().unwrap_or_default();
        let thinking = content
            .iter()
            .filter(|b| b["type"] == "thinking")
            .filter_map(|b| b["thinking"].as_str())
            .filter(|t| !t.trim().is_empty());
        for (index, text) in thinking.enumerate() {
            let id = format!("{uuid}:thinking:{index}");
            let mut item = child_item(&id, &turn_id, ItemStatus::Completed, reasoning(text));
            item.title = Some("Thinking".into());
            emit_item(task_id, item, out);
        }
        let text: String = content
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        if !text.is_empty() {
            let message_id = message["id"].as_str().map(String::from);
            subagent.last_text = Some(match subagent.last_text.take() {
                Some((last_id, last)) if message_id.is_some() && last_id == message_id => {
                    (message_id, format!("{last}\n{text}"))
                }
                _ => (message_id, text.clone()),
            });
            let kind = TurnItemKind::AssistantMessage {
                text,
                streaming: false,
            };
            emit_item(
                task_id,
                child_item(uuid, &turn_id, ItemStatus::Completed, kind),
                out,
            );
        }
        for block in content.iter().filter(|b| b["type"] == "tool_use") {
            let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) else {
                continue;
            };
            if name == AGENT_TOOL || subagent.open_calls.contains_key(id) {
                continue;
            }
            let mut item = child_item(
                id,
                &turn_id,
                ItemStatus::Running,
                tool_item_kind(name, &block["input"]),
            );
            item.title = Some(name.to_owned());
            subagent.open_calls.insert(id.to_owned(), item.clone());
            emit_item(task_id, item, out);
        }
    }

    fn on_child_tool_results(&mut self, task_id: &str, frame: &Value, out: &mut Events) {
        let Some(subagent) = self.by_task.get_mut(task_id) else {
            return;
        };
        for block in frame["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_result" {
                continue;
            }
            let Some(mut item) = block["tool_use_id"]
                .as_str()
                .and_then(|id| subagent.open_calls.remove(id))
            else {
                continue;
            };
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
            emit_item(task_id, item, out);
        }
    }

    /// Ends a subagent (or fills in a fuller result of one that ended): its open tool calls end
    /// with it, and its result joins its child thread unless its last reply already said it.
    fn settle(
        &mut self,
        task_id: &str,
        status: ItemStatus,
        result: Option<String>,
        out: &mut Events,
    ) {
        let Some(subagent) = self.by_task.get_mut(task_id) else {
            return;
        };
        let was_running = subagent.snapshot.status == ItemStatus::Running;
        // A later report fills in the result but does not change how it ended.
        let status = if was_running {
            status
        } else {
            subagent.snapshot.status
        };
        let result = result.filter(|r| !r.trim().is_empty());
        if !was_running && (result.is_none() || result == subagent.snapshot.result) {
            return;
        }
        let call_status = if matches!(status, ItemStatus::Cancelled | ItemStatus::Interrupted) {
            ItemStatus::Interrupted
        } else {
            ItemStatus::Failed
        };
        let mut open: Vec<TurnItem> = subagent.open_calls.drain().map(|(_, item)| item).collect();
        open.sort_by(|a, b| a.id.cmp(&b.id));
        for mut item in open {
            item.status = call_status;
            emit_item(task_id, item, out);
        }
        subagent.snapshot.status = status;
        if result.is_some() {
            subagent.snapshot.result = result.clone();
        }
        let turn_id = subagent.snapshot.provider_turn_id.clone();
        let already_shown = status == ItemStatus::Completed
            && result.as_deref().is_some_and(|result| {
                subagent
                    .last_text
                    .as_ref()
                    .is_some_and(|(_, last)| normalize(last) == normalize(result))
            });
        self.publish(task_id, out);
        if let Some(result) = result.filter(|_| !already_shown) {
            let kind = TurnItemKind::AssistantMessage {
                text: result,
                streaming: false,
            };
            let id = format!("task:{task_id}:result");
            emit_item(
                task_id,
                child_item(&id, &turn_id, ItemStatus::Completed, kind),
                out,
            );
        }
    }

    fn publish(&self, task_id: &str, out: &mut Events) {
        if let Some(subagent) = self.by_task.get(task_id) {
            out.push(ProviderEvent::SubagentUpdated {
                subagent: subagent.snapshot.clone(),
            });
        }
    }
}

fn child_item(id: &str, turn_id: &str, status: ItemStatus, kind: TurnItemKind) -> TurnItem {
    TurnItem {
        id: id.to_owned(),
        provider_turn_id: turn_id.to_owned(),
        native_item_ref: Some(id.to_owned()),
        parent_item_id: None,
        status,
        title: None,
        kind,
    }
}

fn reasoning(text: &str) -> TurnItemKind {
    TurnItemKind::Reasoning {
        text: text.to_owned(),
        streaming: false,
    }
}

fn emit_item(task_id: &str, turn_item: TurnItem, out: &mut Events) {
    out.push(ProviderEvent::SubagentItemUpdated {
        task_id: task_id.to_owned(),
        turn_item,
    });
}

/// `normalizeClaudeResultText`.
fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Claude reports dated model ids (`claude-haiku-4-5-20251001`); the catalog names them
/// without the date (`resolveClaudeReportedModelSlug`).
fn canonical_model(model: &str) -> String {
    match model.rsplit_once('-') {
        Some((base, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => {
            base.to_owned()
        }
        _ => model.to_owned(),
    }
}

const TOOLS_USED_OPEN: &str = "<tools-used-before-summary>";
const TOOLS_USED_CLOSE: &str = "</tools-used-before-summary>";

/// A background launch's acknowledgement (`isClaudeSubagentAsyncLaunchAck`).
fn async_launch_ack(block: &Value, structured: Option<&Value>) -> bool {
    if let Some(value) = structured
        && (value["isAsync"] == true || value["status"] == "async_launched")
    {
        return true;
    }
    strip_tools_used(&raw_result_text(&block["content"]))
        .starts_with("Async agent launched successfully.")
}

fn raw_result_text(content: &Value) -> String {
    match content {
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => tool_result_text(other),
    }
}

fn strip_tools_used(text: &str) -> &str {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix(TOOLS_USED_OPEN)
        && let Some(end) = rest.find(TOOLS_USED_CLOSE)
        && !rest[..end].contains('<')
    {
        return rest[end + TOOLS_USED_CLOSE.len()..].trim_start();
    }
    text
}

/// The report a foreground `Agent` result carries, without the notes Claude adds for the
/// parent model (`claudeSubagentResultText`).
pub(crate) fn subagent_result_text(content: &Value) -> String {
    let raw = raw_result_text(content);
    let mut text = strip_tools_used(&raw).to_owned();
    strip_usage_trailer(&mut text);
    strip_agent_id_trailer(&mut text);
    const FRAME: &str = "[Subagent hand-back] The text below is the final report of a subagent ";
    const FRAME_END: &str = " The report follows:\n";
    if let Some(rest) = text.strip_prefix(FRAME)
        && let Some(end) = rest.find(FRAME_END)
        && !rest[..end].contains('\n')
    {
        let report = &rest[end + FRAME_END.len()..];
        return report
            .split('\n')
            .map(|line| line.strip_prefix("  ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
    }
    text
}

/// `(?:^|\n)<usage>[^<]*</usage>\s*$`.
fn strip_usage_trailer(text: &mut String) {
    let trimmed = text.trim_end();
    if !trimmed.ends_with("</usage>") {
        return;
    }
    let Some(start) = trimmed.rfind("<usage>") else {
        return;
    };
    let inner = &trimmed[start + "<usage>".len()..trimmed.len() - "</usage>".len()];
    if inner.contains('<') || (start > 0 && !trimmed[..start].ends_with('\n')) {
        return;
    }
    text.truncate(start.saturating_sub(usize::from(start > 0)));
}

/// `(?:^|\n)agentId: ([\w-]+) \(use SendMessage with to: '\1'[^\n]*\)\s*$`.
fn strip_agent_id_trailer(text: &mut String) {
    let trimmed = text.trim_end();
    let start = trimmed.rfind('\n').map_or(0, |i| i + 1);
    let line = &trimmed[start..];
    let Some(rest) = line.strip_prefix("agentId: ") else {
        return;
    };
    let Some((id, tail)) = rest.split_once(' ') else {
        return;
    };
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    if id.is_empty()
        || !id.chars().all(word)
        || !tail.starts_with(&format!("(use SendMessage with to: '{id}'"))
        || !tail.ends_with(')')
    {
        return;
    }
    text.truncate(start.saturating_sub(usize::from(start > 0)));
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_foreground_report_loses_the_notes_for_the_parent_model() {
        let content = json!([{"type": "text", "text": "<tools-used-before-summary>Read</tools-used-before-summary>\n[Subagent hand-back] The text below is the final report of a subagent (Explore). The report follows:\n  line one\n    indented\nagentId: a1b2-c3 (use SendMessage with to: 'a1b2-c3' to continue)\n<usage>total_tokens: 5</usage>"}]);
        assert_eq!(subagent_result_text(&content), "line one\n  indented");
    }

    #[test]
    fn a_plain_report_is_kept() {
        let content = json!([{"type": "text", "text": "Here it is.\n\nagentId: nope"}]);
        assert_eq!(
            subagent_result_text(&content),
            "Here it is.\n\nagentId: nope"
        );
    }

    fn agent_call(id: &str, owner: Option<&str>) -> Value {
        json!({"type": "assistant", "parent_tool_use_id": owner, "uuid": format!("u-{id}"),
               "message": {"id": format!("m-{id}"), "model": "claude-sonnet-4-6", "content": [
                   {"type": "tool_use", "id": id, "name": "Agent",
                    "input": {"description": "Look", "prompt": "Look around"}}]}})
    }

    fn started(task_id: &str, tool_use_id: &str) -> Value {
        json!({"type": "system", "subtype": "task_started", "task_id": task_id,
               "tool_use_id": tool_use_id, "description": "Look", "task_type": "local_agent",
               "prompt": "Look around"})
    }

    fn bash_call(id: &str, owner: &str) -> Value {
        json!({"type": "assistant", "parent_tool_use_id": owner, "uuid": format!("u-{id}"),
               "message": {"id": format!("m-{id}"), "model": "claude-sonnet-4-6", "content": [
                   {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": "ls"}}]}})
    }

    fn statuses(out: &Events) -> Vec<(String, ItemStatus)> {
        out.iter()
            .map(|event| match event {
                ProviderEvent::SubagentUpdated { subagent } => {
                    (format!("subagent {}", subagent.task_id), subagent.status)
                }
                ProviderEvent::SubagentItemUpdated { turn_item, .. } => {
                    (format!("item {}", turn_item.id), turn_item.status)
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_stopped_turn_interrupts_its_subagents_and_their_open_tool_calls() {
        let mut subagents = Subagents::default();
        let mut out = Vec::new();
        assert_eq!(
            subagents.on_frame(&agent_call("toolu_a", None), Some("turn-1"), None, &mut out),
            Route::Parent
        );
        subagents.on_frame(
            &started("task-a", "toolu_a"),
            Some("turn-1"),
            None,
            &mut out,
        );
        let route = subagents.on_frame(
            &bash_call("toolu_b", "toolu_a"),
            Some("turn-1"),
            None,
            &mut out,
        );
        assert_eq!(route, Route::Consumed);
        out.clear();

        subagents.end_turn("turn-2", ItemStatus::Interrupted, &mut out);
        assert!(out.is_empty(), "another turn's stop leaves it running");
        subagents.end_turn("turn-1", ItemStatus::Interrupted, &mut out);
        assert_eq!(
            statuses(&out),
            [
                ("item toolu_b".to_owned(), ItemStatus::Interrupted),
                ("subagent task-a".to_owned(), ItemStatus::Interrupted),
            ]
        );
        out.clear();
        subagents.end_all(ItemStatus::Failed, &mut out);
        assert!(out.is_empty(), "an ended subagent stays as it ended");
    }

    #[test]
    fn frames_before_the_start_are_held_and_replayed() {
        let mut subagents = Subagents::default();
        let mut out = Vec::new();
        subagents.on_frame(&agent_call("toolu_a", None), Some("turn-1"), None, &mut out);
        let route = subagents.on_frame(
            &bash_call("toolu_b", "toolu_a"),
            Some("turn-1"),
            None,
            &mut out,
        );
        assert_eq!(route, Route::Consumed);
        assert!(out.is_empty());
        subagents.on_frame(
            &started("task-a", "toolu_a"),
            Some("turn-1"),
            None,
            &mut out,
        );
        // The held frame also names the subagent's model.
        assert_eq!(
            statuses(&out),
            [
                ("subagent task-a".to_owned(), ItemStatus::Running),
                ("subagent task-a".to_owned(), ItemStatus::Running),
                ("item toolu_b".to_owned(), ItemStatus::Running),
            ]
        );
    }

    #[test]
    fn a_root_launch_between_turns_waits_for_the_wake_turn() {
        let mut subagents = Subagents::default();
        let mut out = Vec::new();
        subagents.on_frame(&agent_call("toolu_a", None), None, Some("opus"), &mut out);
        subagents.on_frame(&started("task-a", "toolu_a"), None, Some("opus"), &mut out);
        assert!(out.is_empty());
        subagents.on_frame(
            &started("task-a", "toolu_a"),
            Some("wake-1"),
            Some("opus"),
            &mut out,
        );
        let [ProviderEvent::SubagentUpdated { subagent }] = out.as_slice() else {
            panic!("{out:?}");
        };
        assert_eq!(subagent.provider_turn_id, "wake-1");
    }

    #[test]
    fn dated_models_lose_their_date() {
        assert_eq!(
            canonical_model("claude-haiku-4-5-20251001"),
            "claude-haiku-4-5"
        );
        assert_eq!(canonical_model("claude-sonnet-4-6"), "claude-sonnet-4-6");
        assert_eq!(canonical_model("haiku"), "haiku");
    }
}
