//! The permission requests and questions Claude Code's CLI waits on in its terminal, followed
//! through its hooks.
//!
//! `PermissionRequest` says that one is shown, but not which call it is for, and no hook says that
//! it was answered. [`Requests`] finds the call among those `PreToolUse` announced, and takes the
//! request for answered once the call has a result, the subagent that asked has stopped, or the
//! terminal's title shows that Claude waits for nobody. The end of the turn withdraws its own, and
//! the end of a subagent what it asked, which can wait after the turn.

use serde_json::{Value, json};

use super::turn::{
    ASK_USER_QUESTION, EXIT_PLAN_MODE, permission_decision, question_answer, request_kind,
    user_input_questions,
};
use crate::events::{ApprovalDecision, ApprovalOption, RequestKind, TurnItemKind};
use crate::provider::RuntimeRequestResponse;

/// The body that answers the held `PermissionRequest` hook with this payload. Claude then takes
/// its own prompt away. Without a body, only the prompt can answer.
pub fn answer(payload: &Value, response: &RuntimeRequestResponse) -> Value {
    let tool = payload["tool_name"].as_str().unwrap_or_default();
    let input = &payload["tool_input"];
    let answers = response.answers.as_ref();
    let decision = if let Some(answers) = answers.filter(|_| tool == ASK_USER_QUESTION) {
        question_answer(input, answers)
    } else {
        let decision = match response.decision.unwrap_or(ApprovalDecision::Decline) {
            // Not a rule for every plan to come.
            ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways
                if tool == EXIT_PLAN_MODE =>
            {
                ApprovalDecision::Accept
            }
            decision => decision,
        };
        let suggestions = payload.get("permission_suggestions");
        permission_decision(
            tool,
            input,
            suggestions,
            decision,
            response.feedback.as_deref(),
        )
    };
    json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}})
}

/// The answers offered for a plan: allowing plans for the whole session is not one.
fn plan_options() -> Vec<ApprovalOption> {
    [
        (ApprovalDecision::Cancel, "Cancel"),
        (ApprovalDecision::Decline, "Decline"),
        (ApprovalDecision::Accept, "Approve"),
    ]
    .map(|(decision, label)| ApprovalOption {
        decision,
        label: label.into(),
    })
    .into()
}

#[derive(Default)]
pub(super) struct Requests {
    /// The calls announced that have no result yet. Of one that was refused none comes.
    calls: Vec<Call>,
    waiting: Vec<Waiting>,
}

struct Call {
    id: String,
    /// The subagent that makes it.
    agent: Option<String>,
    tool: String,
    input: Value,
}

struct Waiting {
    id: String,
    agent: Option<String>,
    tool: String,
    /// The turn it is shown in: for a subagent's, the one that launched it.
    turn_id: String,
    /// Whether `id` is that of the call it is for.
    of_call: bool,
    prompt: Prompt,
}

/// The prompt of a request in the terminal. Claude shows a subagent's once the hooks are over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Prompt {
    /// The hook is still kept.
    Hidden,
    /// It may show now, but the title has not told of it.
    Due,
    Shown,
}

/// A request as it is raised.
pub(super) struct Asked {
    pub id: String,
    pub tool: String,
    pub kind: RequestKind,
    pub item: TurnItemKind,
}

fn text(payload: &Value, key: &str) -> Option<String> {
    payload[key].as_str().map(str::to_owned)
}

impl Requests {
    /// `PreToolUse`.
    pub fn called(&mut self, payload: &Value) {
        if let (Some(id), Some(tool)) = (text(payload, "tool_use_id"), text(payload, "tool_name")) {
            self.calls.push(Call {
                id,
                agent: text(payload, "agent_id"),
                tool,
                input: payload["tool_input"].clone(),
            });
        }
    }

    /// `PermissionRequest`.
    pub fn asked(&mut self, payload: &Value, turn_id: &str) -> Option<Asked> {
        let tool = text(payload, "tool_name")?;
        let agent = text(payload, "agent_id");
        let input = &payload["tool_input"];
        let mut calls: Vec<&Call> = self
            .calls
            .iter()
            .filter(|call| call.agent == agent && call.tool == tool)
            .filter(|call| !self.waiting.iter().any(|waiting| waiting.id == call.id))
            .collect();
        // Another program's hook may have changed the input since.
        if calls.iter().any(|call| call.input == *input) {
            calls.retain(|call| call.input == *input);
        }
        let call = calls.last().map(|call| call.id.clone());
        let of_call = call.is_some();
        let id = call.unwrap_or_else(|| format!("claude-request:{}", uuid::Uuid::new_v4()));
        let prompt = match agent {
            Some(_) => Prompt::Hidden,
            None => Prompt::Shown,
        };
        self.waiting.push(Waiting {
            prompt,
            id: id.clone(),
            agent,
            tool: tool.clone(),
            turn_id: turn_id.to_owned(),
            of_call,
        });
        let (kind, item) = if tool == ASK_USER_QUESTION {
            let item = TurnItemKind::UserInputRequest {
                request_id: id.clone(),
                questions: user_input_questions(input),
                response_mode: None,
            };
            (RequestKind::UserInput, item)
        } else {
            let (kind, prompt) = action(&tool, input);
            let item = TurnItemKind::ApprovalRequest {
                request_id: id.clone(),
                request_kind: kind,
                prompt: Some(prompt),
                reason: None,
                app_name: None,
                options: (tool == EXIT_PLAN_MODE).then(plan_options),
            };
            (kind, item)
        };
        Some(Asked {
            id,
            tool,
            kind,
            item,
        })
    }

    /// `PostToolUse` or `PostToolUseFailure`. Returns the requests this answers, as do the
    /// others below.
    pub fn ran(&mut self, payload: &Value) -> Vec<String> {
        let (id, agent) = (text(payload, "tool_use_id"), text(payload, "agent_id"));
        let tool = text(payload, "tool_name");
        self.calls.retain(|call| Some(&call.id) != id.as_ref());
        self.take(|waiting| {
            if waiting.of_call {
                Some(&waiting.id) == id.as_ref()
            } else {
                waiting.agent == agent && Some(&waiting.tool) == tool.as_ref()
            }
        })
    }

    /// `SubagentStop`.
    pub fn agent_stopped(&mut self, agent: &str) -> Vec<String> {
        self.calls
            .retain(|call| call.agent.as_deref() != Some(agent));
        self.take(|waiting| waiting.agent.as_deref() == Some(agent))
    }

    /// The request's hook is over, without an answer.
    pub fn let_go(&mut self, id: &str) {
        for waiting in self.waiting.iter_mut().filter(|waiting| waiting.id == id) {
            if waiting.prompt == Prompt::Hidden {
                waiting.prompt = Prompt::Due;
            }
        }
    }

    /// The title says that Claude waits for the user.
    pub fn idle(&mut self) {
        for waiting in &mut self.waiting {
            if waiting.prompt == Prompt::Due {
                waiting.prompt = Prompt::Shown;
            }
        }
    }

    /// Claude waits for nobody any more.
    pub fn none_wait(&mut self) -> Vec<String> {
        self.take(|waiting| waiting.prompt == Prompt::Shown)
    }

    /// Whether this request still waits, as far as Claude has shown.
    pub fn waits(&self, id: &str) -> bool {
        self.waiting.iter().any(|waiting| waiting.id == id)
    }

    /// Whether the terminal shows a prompt, or is about to.
    pub fn any_wait(&self) -> bool {
        self.waiting
            .iter()
            .any(|waiting| waiting.prompt != Prompt::Hidden)
    }

    /// A turn is over, and its requests with it. If it `completed`, its subagents may still wait.
    pub fn turn_ended(&mut self, turn_id: &str, completed: bool) {
        self.calls.retain(|call| call.agent.is_some());
        self.waiting
            .retain(|waiting| waiting.turn_id != turn_id || completed && waiting.agent.is_some());
    }

    /// Returns the requests of subagents that have `ended` without an answer.
    pub fn withdrawn(&mut self, ended: impl Fn(&str) -> bool) -> Vec<String> {
        self.take(|waiting| waiting.agent.as_deref().is_some_and(&ended))
    }

    fn take(&mut self, of: impl Fn(&Waiting) -> bool) -> Vec<String> {
        self.waiting
            .extract_if(.., |waiting| of(waiting))
            .map(|waiting| waiting.id)
            .collect()
    }
}

/// What the user is asked to allow. Claude's own wording isn't in the hook.
fn action(tool: &str, input: &Value) -> (RequestKind, String) {
    let first = |keys: &[&str]| {
        keys.iter()
            .filter_map(|key| input[key].as_str())
            .find(|text| !text.trim().is_empty())
    };
    if tool == EXIT_PLAN_MODE {
        return (RequestKind::Permission, "Start work on the plan".into());
    }
    let kind = request_kind(tool);
    let whole = match kind {
        RequestKind::FileRead | RequestKind::FileChange => {
            first(&["file_path", "notebook_path", "path", "pattern"])
        }
        _ => first(&["command"]),
    };
    let prompt = match (whole, first(&["url", "query"])) {
        (Some(whole), _) => whole.to_owned(),
        (None, Some(subject)) => format!("{tool} {subject}"),
        (None, None) if input.as_object().is_some_and(|input| !input.is_empty()) => {
            format!("{tool} {input}")
        }
        (None, None) => tool.to_owned(),
    };
    (kind, prompt)
}
