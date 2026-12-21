//! Native Codex child threads share their owner's app-server session but keep separate turns.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use super::turn::{ActiveTurn, Events};
use super::usage::TurnUsage;
use crate::background::{
    BackgroundKind, BackgroundReport, BackgroundTask, NoticeOutcome, WakeNotice,
};
use crate::events::{CodexSubagent, ItemStatus, ProviderEvent, TurnItemKind, TurnStatus};
use crate::provider::RuntimeMode;

pub(super) fn spawned<'a>(method: &str, item: &'a Value) -> Vec<&'a str> {
    match (method, item["type"].as_str()) {
        ("item/completed", Some("collabAgentToolCall")) if item["tool"] == "spawnAgent" => {
            item["receiverThreadIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        }
        ("item/started" | "item/completed", Some("subAgentActivity"))
            if item["kind"] == "started" =>
        {
            item["agentThreadId"].as_str().into_iter().collect()
        }
        _ => vec![],
    }
}

#[derive(Default)]
pub(super) struct Subagents {
    pub children: BTreeMap<String, Child>,
    pub stopping: bool,
    pub non_completed_root_turns: HashSet<String>,
}

pub(super) struct Child {
    pub report: CodexSubagent,
    pub active: Option<ActiveTurn>,
    pub usage: TurnUsage,
    runtime_mode: RuntimeMode,
}

impl Child {
    fn publish(&self, out: &mut Events) {
        out.push(ProviderEvent::CodexSubagentUpdated {
            subagent: Box::new(self.report.clone()),
        });
    }

    pub fn model(&mut self, model: Option<&str>, effort: Option<&str>, out: &mut Events) {
        let model = model
            .filter(|model| !model.trim().is_empty())
            .map(str::to_owned);
        let effort = effort.map(str::to_owned);
        if model
            .as_ref()
            .is_some_and(|model| Some(model) != self.report.model.as_ref())
            || effort
                .as_ref()
                .is_some_and(|effort| Some(effort) != self.report.effort.as_ref())
        {
            self.report.model = model.or_else(|| self.report.model.take());
            self.report.effort = effort.or_else(|| self.report.effort.take());
            self.publish(out);
        }
    }

    pub fn start(&mut self, native: &str, parent_turn: Option<&str>, out: &mut Events) -> bool {
        if self
            .report
            .turn
            .as_ref()
            .is_some_and(|turn| turn.native_turn_id.as_deref() == Some(native))
        {
            return false;
        }
        self.report.turn_ordinal += 1;
        self.usage.start();
        self.report.turn_token_usage = None;
        if self.report.turn_ordinal > 1
            && let Some(parent_turn) = parent_turn
        {
            self.report.parent_provider_turn_id = parent_turn.to_owned();
        }
        self.report.status = ItemStatus::Running;
        self.report.result = None;
        self.report.progress = None;
        let mut turn = ActiveTurn::new(
            native,
            native,
            &self.report.native_thread_id,
            self.runtime_mode,
            self.report.model.clone(),
        );
        turn.mirror_user_messages(self.report.turn_ordinal > 1);
        self.report.turn = Some(turn.provider_turn(TurnStatus::Running));
        self.active = Some(turn);
        self.publish(out);
        true
    }

    pub fn notify(&mut self, method: &str, params: &Value, out: &mut Events) -> bool {
        let Some(turn) = self.active.as_mut() else {
            return false;
        };
        let mut child_events = Vec::new();
        let terminal = turn.on_notification(method, params, &mut child_events);
        let mut changed = false;
        for event in child_events {
            match event {
                ProviderEvent::TurnItemUpdated { turn_item }
                    if !is_request_item(&turn_item.kind) =>
                {
                    let progress = match &turn_item.kind {
                        TurnItemKind::CommandExecution { input, .. } => Some(input.clone()),
                        TurnItemKind::DynamicTool { tool_name, .. } => {
                            Some(turn_item.title.clone().unwrap_or_else(|| tool_name.clone()))
                        }
                        _ => None,
                    };
                    if let Some(progress) = progress
                        && turn_item.status == ItemStatus::Running
                        && self.report.progress.as_ref() != Some(&progress)
                    {
                        self.report.progress = Some(progress);
                        changed = true;
                    }
                    if let TurnItemKind::AssistantMessage {
                        text,
                        streaming: false,
                        ..
                    } = &turn_item.kind
                        && method == "item/completed"
                        && params["item"]["phase"] == "final_answer"
                        && self.report.result.as_ref() != Some(text)
                    {
                        self.report.result = Some(text.clone());
                        changed = true;
                    }
                    out.push(ProviderEvent::CodexSubagentItem {
                        native_thread_id: self.report.native_thread_id.clone(),
                        turn_item,
                    });
                }
                ProviderEvent::TurnUpdated { turn } => {
                    self.report.turn = Some(turn);
                    changed = true;
                }
                event => out.push(event),
            }
        }
        if let Some(terminal) = terminal {
            self.report.turn = Some(turn.provider_turn(terminal.status));
            self.report.turn_token_usage = Some(self.usage.complete(terminal.status));
            self.active = None;
            let status = match terminal.status {
                TurnStatus::Completed => ItemStatus::Completed,
                TurnStatus::Failed => ItemStatus::Failed,
                TurnStatus::Interrupted => ItemStatus::Interrupted,
                TurnStatus::Cancelled => ItemStatus::Cancelled,
                TurnStatus::Pending | TurnStatus::Running => return false,
            };
            if is_open(self.report.status) {
                self.report.status = status;
            }
            self.publish(out);
            return true;
        }
        if changed {
            self.publish(out);
        }
        false
    }

    pub fn finish(&mut self, status: ItemStatus, out: &mut Events) {
        let was_active = self.active.is_some();
        if let Some(mut turn) = self.active.take() {
            turn.on_close(&mut Vec::new());
            let turn_status = if status == ItemStatus::Interrupted {
                TurnStatus::Interrupted
            } else {
                TurnStatus::Cancelled
            };
            self.report.turn = Some(turn.provider_turn(turn_status));
            self.report.turn_token_usage = Some(self.usage.complete(turn_status));
        }
        if is_open(self.report.status) || was_active {
            if is_open(self.report.status) {
                self.report.status = status;
            }
            self.publish(out);
        }
    }
}

impl Subagents {
    pub fn observe_spawn(
        &mut self,
        method: &str,
        params: &Value,
        root: &str,
        root_turn: Option<&ActiveTurn>,
        out: &mut Events,
    ) -> Vec<String> {
        let parent = params["threadId"].as_str().unwrap_or_default();
        let parent_turn = if parent == root {
            root_turn
        } else {
            self.children
                .get(parent)
                .and_then(|child| child.active.as_ref())
        };
        let (Some(parent_turn), Some(spawn_id)) = (parent_turn, params["item"]["id"].as_str())
        else {
            return vec![];
        };
        if params["turnId"].as_str() != Some(parent_turn.native_turn_id.as_str()) {
            return vec![];
        }
        let parent_turn_id = parent_turn.turn_id.clone();
        let runtime_mode = parent_turn.runtime_mode;
        let item = &params["item"];
        let mut registered = Vec::new();
        for (index, id) in spawned(method, item).into_iter().enumerate() {
            if self.children.contains_key(id) || id == root {
                continue;
            }
            let v2 = item["type"] == "subAgentActivity";
            let ordinal = if v2 {
                self.children
                    .values()
                    .filter(|child| child.report.parent_provider_turn_id == parent_turn_id)
                    .count()
                    + 1
            } else {
                index + 1
            };
            let child = Child {
                report: CodexSubagent {
                    native_thread_id: id.to_owned(),
                    parent_native_thread_id: (parent != root).then(|| parent.to_owned()),
                    parent_provider_turn_id: parent_turn_id.clone(),
                    native_item_id: format!("{spawn_id}:{id}"),
                    spawn_item_id: spawn_id.to_owned(),
                    title: item["agentPath"].as_str().map(str::to_owned),
                    prompt: item["prompt"].as_str().unwrap_or_default().into(),
                    model: item["model"]
                        .as_str()
                        .filter(|model| !model.trim().is_empty())
                        .map(str::to_owned),
                    effort: item["reasoningEffort"].as_str().map(str::to_owned),
                    status: ItemStatus::Running,
                    progress: None,
                    result: None,
                    ordinal,
                    turn_ordinal: 0,
                    turn: None,
                    turn_token_usage: None,
                },
                active: None,
                usage: TurnUsage::default(),
                runtime_mode,
            };
            child.publish(out);
            self.children.insert(id.to_owned(), child);
            registered.push(id.to_owned());
        }
        registered
    }

    pub fn observe_status(&mut self, method: &str, params: &Value, out: &mut Events) {
        let parent = params["threadId"].as_str();
        let item = &params["item"];
        let states = match (method, item["type"].as_str()) {
            ("item/completed", Some("collabAgentToolCall")) => item["agentsStates"].as_object(),
            ("item/started" | "item/completed", Some("subAgentActivity")) => {
                if let (Some(id), Some(status @ ("completed" | "interrupted"))) =
                    (item["agentThreadId"].as_str(), item["kind"].as_str())
                {
                    self.update_status(parent, id, status, None, out);
                }
                return;
            }
            _ => None,
        };
        for (id, state) in states.into_iter().flatten() {
            if let Some(status) = state["status"].as_str() {
                self.update_status(parent, id, status, state["message"].as_str(), out);
            }
        }
    }

    fn update_status(
        &mut self,
        parent: Option<&str>,
        id: &str,
        status: &str,
        message: Option<&str>,
        out: &mut Events,
    ) {
        let Some(child) = self.children.get_mut(id) else {
            return;
        };
        if child
            .report
            .parent_native_thread_id
            .as_deref()
            .is_some_and(|owner| Some(owner) != parent)
        {
            return;
        }
        let status = match status {
            "pendingInit" => ItemStatus::Pending,
            "running" => ItemStatus::Running,
            "interrupted" => ItemStatus::Interrupted,
            "completed" => ItemStatus::Completed,
            "errored" | "notFound" => ItemStatus::Failed,
            "shutdown" => ItemStatus::Cancelled,
            _ => return,
        };
        let was = child.report.status;
        if is_open(was)
            && !(was == ItemStatus::Running
                && status == ItemStatus::Pending
                && child.active.is_some())
        {
            child.report.status = status;
        }
        let mut changed = was != child.report.status;
        if let Some(message) = message
            && child.report.result.as_deref() != Some(message)
        {
            child.report.result = Some(message.to_owned());
            changed = true;
        }
        if changed {
            child.publish(out);
        }
    }

    pub fn request_owner(&self, native: &str) -> Option<(String, String)> {
        let mut child = self.children.get(native)?;
        while let Some(parent) = &child.report.parent_native_thread_id {
            child = self.children.get(parent)?;
        }
        Some((
            child.report.native_item_id.clone(),
            child.report.parent_provider_turn_id.clone(),
        ))
    }

    pub fn background(&self) -> ProviderEvent {
        ProviderEvent::BackgroundTasksUpdated {
            tasks: self
                .children
                .values()
                .filter(|child| is_open(child.report.status) || child.active.is_some())
                .map(|child| BackgroundTask {
                    task_id: child.report.native_item_id.clone(),
                    kind: BackgroundKind::Subagent,
                    description: child
                        .report
                        .title
                        .clone()
                        .or_else(|| Some(child.report.prompt.clone())),
                    tool_use_id: Some(child.report.native_item_id.clone()),
                    awaited: false,
                })
                .collect(),
        }
    }
}

pub(super) fn is_request_item(kind: &TurnItemKind) -> bool {
    matches!(
        kind,
        TurnItemKind::ApprovalRequest { .. } | TurnItemKind::UserInputRequest { .. }
    )
}

pub(super) fn is_open(status: ItemStatus) -> bool {
    matches!(
        status,
        ItemStatus::Idle | ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
    )
}

pub(super) fn wake(child: &CodexSubagent) -> Option<ProviderEvent> {
    let (status, outcome) = match child.status {
        ItemStatus::Completed => ("completed", NoticeOutcome::Completed),
        ItemStatus::Failed => ("failed", NoticeOutcome::Failed),
        _ => return None,
    };
    let label = child
        .title
        .as_deref()
        .or_else(|| (!child.prompt.is_empty()).then_some(child.prompt.as_str()))
        .unwrap_or(&child.native_thread_id);
    let mut detail = format!("Subagent {status}: {label}");
    if let Some(result) = &child.result {
        detail.push_str("\n\nResult:\n");
        detail.push_str(result);
    }
    Some(ProviderEvent::WakeRequested {
        notice: WakeNotice::from_reports(&[BackgroundReport {
            kind: BackgroundKind::Subagent,
            label: Some(label.to_owned()),
            outcome,
            exit_code: None,
        }]),
        detail: Some(detail),
    })
}
