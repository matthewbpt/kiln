//! Claude's own subagents and other background work, as the hooks of the interactive CLI tell
//! of them ([`super::hooks::HookReader`]). They are reported as a session's are
//! ([`super::subagents`]): snapshots, items of the child thread, and the background roster.
//!
//! The CLI runs subagents in the background: they outlive the turn that launched them, and
//! `/clear`. One that waits for a subagent of its own stops, and starts again under the same id.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::hooks::{Step, tool_item};
use super::subagents::{AGENT_TOOL, canonical_model, child_item, subagent_result_text};
use super::text;
use crate::background::{BackgroundKind, BackgroundReport, BackgroundTask, NoticeOutcome};
use crate::events::{ItemStatus, NativeSubagent, ProviderEvent, TurnItem, TurnItemKind};

/// How long a thread that has nothing else to do is kept from looking finished for a turn that
/// Claude is about to begin. It takes some 50 ms.
const REPORTS_WITHIN: Duration = Duration::from_secs(2);

/// A call of the `Agent` tool whose subagent has not started yet.
struct Launch {
    tool_use_id: String,
    /// The subagent that made the call.
    owner: Option<String>,
    /// The turn it belongs to: the running one, or its owner's.
    turn_id: String,
    input: Value,
}

struct Subagent {
    snapshot: NativeSubagent,
    tool_use_id: Option<String>,
    /// How often it has stopped, each time with a reply.
    replies: usize,
    /// It stopped to wait for subagents of its own, which start it again.
    waiting: bool,
    /// The call that launched it has not returned: the turn waits for it.
    in_call: bool,
}

#[derive(Default)]
pub(super) struct Subagents {
    launches: Vec<Launch>,
    /// In the order they started.
    known: Vec<Subagent>,
    /// The other background work Claude last listed.
    others: Vec<BackgroundTask>,
    /// What was ever listed there, for the notification that comes after it has gone.
    seen: HashMap<String, BackgroundTask>,
    /// Ended subagents whose end Claude has not been told: it will begin a turn for each.
    unreported: Vec<String>,
    /// They stay on the roster until then.
    until: Option<Instant>,
    /// The roster as last reported.
    reported: Vec<BackgroundTask>,
}

impl Subagents {
    fn get(&mut self, id: &str) -> Option<&mut Subagent> {
        self.known.iter_mut().find(|s| s.snapshot.task_id == id)
    }

    fn known(&self, id: &str) -> Option<&Subagent> {
        self.known.iter().find(|s| s.snapshot.task_id == id)
    }

    /// The turn that launched the subagent.
    pub fn turn_of(&self, id: &str) -> Option<&str> {
        let subagent = self.known(id)?;
        Some(&subagent.snapshot.provider_turn_id)
    }

    /// Whether the subagent is known to have ended.
    pub fn ended(&self, id: &str) -> bool {
        self.known(id)
            .is_some_and(|s| s.snapshot.status != ItemStatus::Running)
    }

    /// Takes a hook about the `Agent` tool. `turn_id` is the turn a call outside any subagent
    /// belongs to.
    pub fn agent_tool(&mut self, payload: &Value, turn_id: Option<&str>, out: &mut Vec<Step>) {
        let Some(tool_use_id) = text(payload, "tool_use_id") else {
            return;
        };
        let owner = text(payload, "agent_id");
        let turn_id = match &owner {
            Some(owner) => self.get(owner).map(|s| s.snapshot.provider_turn_id.clone()),
            None => turn_id.map(str::to_owned),
        };
        let Some(turn_id) = turn_id else {
            return;
        };
        let event = payload["hook_event_name"].as_str().unwrap_or_default();
        self.launches.retain(|l| l.tool_use_id != tool_use_id);
        let launch = Launch {
            tool_use_id,
            owner,
            turn_id,
            input: payload["tool_input"].clone(),
        };
        if event == "PreToolUse" {
            self.launches.push(launch);
            return;
        }
        let response = &payload["tool_response"];
        let by_call = |s: &&Subagent| s.tool_use_id.as_ref() == Some(&launch.tool_use_id);
        let id = text(response, "agentId").or_else(|| {
            self.known
                .iter()
                .find(by_call)
                .map(|s| s.snapshot.task_id.clone())
        });
        let Some(id) = id else {
            return;
        };
        // The answer names the subagent, which its start only let us guess.
        self.launched(&id, launch, response["resolvedModel"].as_str(), out);
        if let Some(subagent) = self.get(&id) {
            subagent.in_call = false;
        }
        if event == "PostToolUseFailure" {
            self.settle(&id, ItemStatus::Failed, text(payload, "error"), out);
        } else if response["isAsync"] != true && response["status"] != "async_launched" {
            let result = subagent_result_text(&response["content"]);
            self.settle(&id, ItemStatus::Completed, Some(result), out);
        }
    }

    /// `SubagentStart`: a new one, or one that goes on.
    pub fn started(&mut self, payload: &Value, turn_id: Option<&str>, out: &mut Vec<Step>) {
        let Some(id) = text(payload, "agent_id") else {
            return;
        };
        if self.get(&id).is_some() {
            self.goes_on(&id, out);
            return;
        }
        let kind = payload["agent_type"].as_str().unwrap_or_default();
        // The start does not name its call. Claude starts a subagent before it makes the next.
        let of_kind = |l: &Launch| launch_kind(&l.input) == kind;
        if let Some(at) = self.launches.iter().position(of_kind) {
            let launch = self.launches.remove(at);
            self.launched(&id, launch, None, out);
            if let Some(subagent) = self.get(&id) {
                subagent.in_call = true;
            }
        } else if let Some(turn_id) = turn_id.filter(|_| !kind.is_empty()) {
            // Not started by the `Agent` tool, as a skill that runs in a subagent.
            let snapshot = self.snapshot(&id, turn_id);
            self.known.push(Subagent::new(snapshot, None));
            if let Some(subagent) = self.get(&id) {
                subagent.snapshot.title = Some(kind.to_owned());
            }
            self.publish(&id, out);
        }
    }

    fn snapshot(&self, id: &str, turn_id: &str) -> NativeSubagent {
        NativeSubagent {
            task_id: id.to_owned(),
            provider_turn_id: turn_id.to_owned(),
            owner_task_id: None,
            title: None,
            prompt: String::new(),
            model: None,
            status: ItemStatus::Running,
            progress: None,
            result: None,
            ordinal: self.known.len() + 1,
        }
    }

    /// Says what launched the subagent `id`, new or known.
    fn launched(&mut self, id: &str, launch: Launch, model: Option<&str>, out: &mut Vec<Step>) {
        let at = self.known.iter().position(|s| s.snapshot.task_id == id);
        let mut snapshot = match at {
            Some(at) => self.known[at].snapshot.clone(),
            None => self.snapshot(id, &launch.turn_id),
        };
        let input = &launch.input;
        let kind = launch_kind(input);
        snapshot.title = Some(match input["description"].as_str().map(str::trim) {
            Some(what) if !what.is_empty() => format!("{what} ({kind})"),
            _ => kind.to_owned(),
        });
        snapshot.prompt = text(input, "prompt").unwrap_or_default();
        snapshot.model = model
            .or_else(|| input["model"].as_str().filter(|model| *model != "inherit"))
            .map(canonical_model)
            .or(snapshot.model);
        snapshot.owner_task_id = launch.owner;
        let tool_use_id = Some(launch.tool_use_id);
        match at {
            Some(at) => {
                self.known[at].tool_use_id = tool_use_id;
                if self.known[at].snapshot == snapshot {
                    return;
                }
                self.known[at].snapshot = snapshot;
            }
            None => self.known.push(Subagent::new(snapshot, tool_use_id)),
        }
        self.publish(id, out);
    }

    /// A finished subagent works again: someone wrote to it, or what it waited for is there.
    fn goes_on(&mut self, id: &str, out: &mut Vec<Step>) {
        if let Some(subagent) = self.get(id) {
            subagent.waiting = false;
            if subagent.snapshot.status != ItemStatus::Running {
                subagent.snapshot.status = ItemStatus::Running;
                self.publish(id, out);
            }
        }
    }

    /// Takes a hook of a subagent's own tool call. One that never started is a helper of
    /// Claude's own, which it does not show either.
    pub fn tool(
        &mut self,
        payload: &Value,
        status: ItemStatus,
        output: Option<&Value>,
        out: &mut Vec<Step>,
    ) {
        let id = payload["agent_id"].as_str().unwrap_or_default();
        let Some(subagent) = self.get(id) else {
            return;
        };
        let turn_id = subagent.snapshot.provider_turn_id.clone();
        if status == ItemStatus::Running {
            // Another program's `SubagentStop` hook can have it carry on.
            self.goes_on(id, out);
        }
        if payload["tool_name"] == AGENT_TOOL {
            self.agent_tool(payload, None, out);
        } else if let Some(item) = tool_item(payload, &turn_id, status, output) {
            out.push(item_of(id, item));
        }
    }

    /// `SubagentStop`.
    pub fn stopped(&mut self, payload: &Value, out: &mut Vec<Step>) {
        let id = payload["agent_id"].as_str().unwrap_or_default();
        let waits = self.has_running(id);
        let reply = text(payload, "last_assistant_message").filter(|t| !t.trim().is_empty());
        let Some(subagent) = self.get(id) else {
            return;
        };
        if let Some(reply) = &reply {
            subagent.replies += 1;
            let kind = TurnItemKind::AssistantMessage {
                text: reply.clone(),
                streaming: false,
                delivery: None,
            };
            let item_id = format!("task:{id}:reply:{}", subagent.replies);
            let turn_id = &subagent.snapshot.provider_turn_id;
            let item = child_item(&item_id, turn_id, ItemStatus::Completed, kind);
            out.push(item_of(id, item));
        }
        subagent.waiting = waits;
        let answers_call = subagent.in_call;
        if waits {
            subagent.snapshot.result = reply;
        } else {
            // It may have been given up already, from a list that did not name it.
            subagent.snapshot.status = ItemStatus::Running;
            self.settle(id, ItemStatus::Completed, reply, out);
            if !answers_call {
                self.will_report(id);
            }
        }
    }

    /// Claude is told when a subagent of the thread's own ends; a nested one's owner is.
    fn will_report(&mut self, id: &str) {
        let own = |s: &mut Subagent| s.snapshot.owner_task_id.is_none();
        if self.get(id).is_some_and(own) && !self.unreported.iter().any(|known| known == id) {
            self.unreported.push(id.to_owned());
        }
    }

    /// The thread has no turn: Claude takes up the reports of ended subagents now.
    pub fn idle(&mut self, now: Instant) {
        if !self.unreported.is_empty() {
            self.until = Some(now + REPORTS_WITHIN);
        }
    }

    /// Whether a report that was waited for did not come.
    pub fn overdue(&mut self, now: Instant) -> bool {
        let overdue = self.until.is_some_and(|until| until <= now);
        if overdue {
            self.until = None;
            self.unreported.clear();
        }
        overdue
    }

    /// A turn runs, so the thread looks at work anyway.
    pub fn busy(&mut self) {
        self.until = None;
    }

    /// Whether a subagent that `id` launched is still running.
    fn has_running(&self, id: &str) -> bool {
        self.known.iter().any(|s| {
            s.snapshot.owner_task_id.as_deref() == Some(id)
                && s.snapshot.status == ItemStatus::Running
        })
    }

    /// Takes the background work a hook lists. A running subagent that is missing was stopped,
    /// which no hook reports; one that waits is not listed. A `SubagentStop` still lists its own.
    pub fn listed(&mut self, payload: &Value, out: &mut Vec<Step>) {
        let Some(tasks) = payload["background_tasks"].as_array() else {
            return;
        };
        self.others = tasks.iter().filter_map(other_work).collect();
        for task in &self.others {
            self.seen.insert(task.task_id.clone(), task.clone());
        }
        if payload["hook_event_name"] != "Stop" {
            return;
        }
        // Newest first: a subagent waits for ones that started after it.
        let running: Vec<String> = self
            .known
            .iter()
            .rev()
            .filter(|s| s.snapshot.status == ItemStatus::Running)
            .map(|s| s.snapshot.task_id.clone())
            .collect();
        for id in running {
            if tasks.iter().any(|task| task["id"] == id.as_str()) || self.has_running(&id) {
                continue;
            }
            let waited = self.get(&id).is_some_and(|s| s.waiting);
            let status = if waited {
                ItemStatus::Completed
            } else {
                ItemStatus::Cancelled
            };
            self.settle(&id, status, None, out);
            self.will_report(&id);
        }
    }

    /// Claude was told how background work ended.
    pub fn notified(&mut self, notice: &Notification, out: &mut Vec<Step>) -> BackgroundReport {
        let id = &notice.task_id;
        let status = match notice.outcome {
            NoticeOutcome::Completed => Some(ItemStatus::Completed),
            NoticeOutcome::Cancelled => Some(ItemStatus::Cancelled),
            NoticeOutcome::Failed => Some(ItemStatus::Failed),
            // Such as a monitor that saw something: it goes on.
            NoticeOutcome::Updated | NoticeOutcome::Unknown => None,
        };
        if let Some(status) = status {
            self.settle(id, status, notice.result.clone(), out);
            self.others.retain(|task| &task.task_id != id);
            self.unreported.retain(|known| known != id);
        }
        let (kind, label) = match (self.known(id), self.seen.get(id)) {
            (Some(subagent), _) => (BackgroundKind::Subagent, subagent.snapshot.title.clone()),
            (None, Some(task)) => (task.kind, task.description.clone()),
            (None, None) => (BackgroundKind::BackgroundTask, None),
        };
        BackgroundReport {
            kind,
            label,
            outcome: notice.outcome,
            exit_code: super::session::exit_code(&notice.summary),
        }
    }

    /// The user stopped the turn: the subagents it waited for end with it, the others go on.
    pub fn turn_stopped(&mut self, out: &mut Vec<Step>) {
        self.launches.clear();
        self.end(|s| s.in_call, ItemStatus::Interrupted, out);
    }

    /// Claude is gone.
    pub fn end_all(&mut self, status: ItemStatus, out: &mut Vec<Step>) {
        self.others.clear();
        self.unreported.clear();
        self.end(|_| true, status, out);
    }

    fn end(&mut self, which: impl Fn(&Subagent) -> bool, status: ItemStatus, out: &mut Vec<Step>) {
        let ending: Vec<String> = self
            .known
            .iter()
            .filter(|s| which(s))
            .map(|s| s.snapshot.task_id.clone())
            .collect();
        for id in ending {
            self.settle(&id, status, None, out);
        }
    }

    /// Ends a subagent that runs. Its thread's open tool calls end with it.
    fn settle(
        &mut self,
        id: &str,
        status: ItemStatus,
        result: Option<String>,
        out: &mut Vec<Step>,
    ) {
        let Some(subagent) = self.get(id) else {
            return;
        };
        if subagent.snapshot.status != ItemStatus::Running {
            return;
        }
        subagent.waiting = false;
        subagent.in_call = false;
        subagent.snapshot.status = status;
        if let Some(result) = result.filter(|result| !result.trim().is_empty()) {
            subagent.snapshot.result = Some(result);
        }
        self.publish(id, out);
    }

    fn publish(&mut self, id: &str, out: &mut Vec<Step>) {
        if let Some(subagent) = self.get(id) {
            let subagent = subagent.snapshot.clone();
            out.push(step(ProviderEvent::SubagentUpdated { subagent }));
        }
    }

    /// Reports the work that goes on in the background, if it changed.
    pub fn report_roster(&mut self, out: &mut Vec<Step>) {
        let running = self
            .known
            .iter()
            .filter(|s| {
                s.snapshot.status == ItemStatus::Running
                    || self.until.is_some() && self.unreported.contains(&s.snapshot.task_id)
            })
            .map(|s| BackgroundTask {
                task_id: s.snapshot.task_id.clone(),
                kind: BackgroundKind::Subagent,
                description: s.snapshot.title.clone(),
                tool_use_id: s.tool_use_id.clone(),
                awaited: false,
            });
        let tasks: Vec<_> = running.chain(self.others.iter().cloned()).collect();
        if tasks != self.reported {
            self.reported = tasks.clone();
            out.push(step(ProviderEvent::BackgroundTasksUpdated { tasks }));
        }
    }
}

impl Subagent {
    fn new(snapshot: NativeSubagent, tool_use_id: Option<String>) -> Self {
        Subagent {
            snapshot,
            tool_use_id,
            replies: 0,
            waiting: false,
            in_call: false,
        }
    }
}

fn launch_kind(input: &Value) -> &str {
    input["subagent_type"].as_str().unwrap_or("general-purpose")
}

fn step(event: ProviderEvent) -> Step {
    Step::Event(Box::new(event))
}

fn item_of(id: &str, turn_item: TurnItem) -> Step {
    step(ProviderEvent::SubagentItemUpdated {
        task_id: id.to_owned(),
        turn_item,
    })
}

/// Listed background work that is not a subagent.
fn other_work(task: &Value) -> Option<BackgroundTask> {
    let kind = match task["type"].as_str()? {
        "subagent" => return None,
        "shell" => BackgroundKind::Command,
        "monitor" => BackgroundKind::Monitor,
        _ => BackgroundKind::BackgroundTask,
    };
    Some(BackgroundTask {
        task_id: text(task, "id")?,
        kind,
        description: text(task, "description").or_else(|| text(task, "command")),
        tool_use_id: None,
        awaited: false,
    })
}

/// What Claude tells itself when background work reports back, instead of a prompt.
#[derive(Debug, PartialEq)]
pub(super) struct Notification {
    task_id: String,
    outcome: NoticeOutcome,
    pub summary: String,
    result: Option<String>,
}

const NOTIFICATION_OPEN: &str = "<task-notification>";

pub(super) fn notification_shaped(prompt: &str) -> bool {
    prompt.trim_start().starts_with(NOTIFICATION_OPEN)
}

/// Extracts candidate notifications from a prompt. Only the transcript can attribute them.
pub(super) fn notifications(prompt: &str) -> Option<Vec<Notification>> {
    const CLOSE: &str = "</task-notification>";
    let mut rest = prompt.trim();
    let mut found = Vec::new();
    while !rest.is_empty() {
        let inside = rest.strip_prefix(NOTIFICATION_OPEN)?;
        // A subagent's result may hold the closing tag: the last one before another begins.
        let end = match inside.find(&format!("{CLOSE}\n{NOTIFICATION_OPEN}")) {
            Some(end) => end,
            None => inside.rfind(CLOSE)?,
        };
        let (block, after) = (&inside[..end], &inside[end + CLOSE.len()..]);
        found.push(Notification {
            task_id: tag(block, "task-id")?,
            outcome: match tag(block, "status").as_deref() {
                Some("completed") => NoticeOutcome::Completed,
                Some("failed") => NoticeOutcome::Failed,
                Some("killed" | "stopped") => NoticeOutcome::Cancelled,
                Some(_) => NoticeOutcome::Unknown,
                None => NoticeOutcome::Updated,
            },
            summary: tag(block, "summary").unwrap_or_default(),
            result: tag(block, "result"),
        });
        rest = after.trim_start();
    }
    (!found.is_empty()).then_some(found)
}

fn tag(block: &str, name: &str) -> Option<String> {
    let start = block.find(&format!("<{name}>"))? + name.len() + 2;
    let end = start + block[start..].find(&format!("</{name}>"))?;
    Some(block[start..end].trim().to_owned())
}
