//! What an alert says, read from the threads as they are when it is sent. An alert that no
//! longer applies says nothing.

use chrono::{DateTime, Utc};
use kiln_domain::{alerts::ThreadState, final_answer};
use kiln_protocol::telegram::Mode;
use kiln_protocol::{
    ids::{RunId, RuntimeRequestId, ThreadId, TurnItemId},
    orchestration::{
        ApprovalDecision, ApprovalRequestItem, ItemStatus, KnownTurnItem, LinkRequestStatus,
        ProviderRequestKind, ResponseCapability, RunStatus, RuntimeRequestKind,
        RuntimeRequestStatus, SecretRequestStatus, ThreadProjection, TurnItem, TurnItemBody,
        UserInputQuestion,
    },
};
use kiln_store::{TelegramChoice, TelegramQuestionChoice as Choice};

use super::content::{Block, blocks};
use super::questions::pending_questions;

/// What is being approved is shown whole or not offered for approval; more than this, a few
/// messages' worth, is not something to read on a phone.
const SHOWN_LIMIT: usize = 16_000;

/// What a thread can be waiting for the user to do. Each is announced once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    /// An approval.
    Request(RuntimeRequestId),
    Question(RuntimeRequestId),
    /// A secret or link card.
    Card(TurnItemId),
}

#[derive(Clone, Debug)]
pub(super) enum What {
    /// Asked by `source`: the alerting thread itself or an unlisted child of it.
    Ask {
        source: ThreadId,
        ask: Ask,
        step: usize,
    },
    Completion(RunId),
    /// The final answer owed to a run started from Telegram.
    Answer(RunId),
    Failure(RunId),
    Guest(String),
}

impl What {
    /// Names the alert for as long as its record is kept.
    pub(super) fn key(&self, thread: &ThreadId) -> String {
        match self {
            Self::Ask {
                source,
                ask: Ask::Question(id),
                step,
            } if *step > 0 => format!("question:{source}:{id}:{step}"),
            Self::Ask {
                source,
                ask: Ask::Request(id) | Ask::Question(id),
                ..
            } => format!("request:{source}:{id}"),
            Self::Ask {
                source,
                ask: Ask::Card(id),
                ..
            } => format!("card:{source}:{id}"),
            // One key: an answer is its run's completion alert.
            Self::Completion(run) | Self::Answer(run) => format!("completion:{thread}:{run}"),
            Self::Failure(run) => format!("failure:{thread}:{run}"),
            Self::Guest(message) => format!("guest:{thread}:{message}"),
        }
    }
}

/// Everything waiting on the user in one thread.
pub(super) fn asks(projection: &ThreadProjection) -> Vec<Ask> {
    let requests = projection
        .runtime_requests
        .iter()
        .filter(|request| request.status == RuntimeRequestStatus::Pending)
        .map(|request| match request.kind {
            RuntimeRequestKind::UserInput => Ask::Question(request.id.clone()),
            _ => Ask::Request(request.id.clone()),
        });
    let cards = projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .filter(|item| {
            matches!(
                item.status,
                ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
            )
        })
        .filter(|item| match &item.body {
            TurnItemBody::SecretRequest(card) => card.secret_status == SecretRequestStatus::Pending,
            TurnItemBody::LinkRequest(card) => card.link_status == LinkRequestStatus::Pending,
            _ => false,
        })
        .map(|item| Ask::Card(item.id.clone()));
    requests.chain(cards).collect()
}

/// The newest guest message still waiting, if any.
pub(super) fn pending_guest_message(projection: &ThreadProjection) -> Option<&serde_json::Value> {
    projection
        .thread
        .guest_share
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|share| share["messages"].as_array())?
        .iter()
        .rfind(|message| message["status"] == "pending")
}

/// The buttons an alert can carry: ways to answer one request of the thread it is in.
pub(super) struct Offer {
    pub thread: ThreadId,
    pub request: RuntimeRequestId,
    pub question_step: Option<usize>,
    /// One row of buttons, as `(label, what tapping it does)`.
    pub choices: Vec<(String, TelegramChoice)>,
}

impl Offer {
    pub fn needs_approvals(&self) -> bool {
        self.question_step.is_none()
    }
}

/// A reason line and, for full content, what is behind it.
pub(super) struct Alert {
    pub reason: &'static str,
    pub details: Vec<Block>,
    pub offer: Option<Offer>,
}

const OPEN_KILN: &str = "Open Kiln to see and answer this.";

fn open_kiln(reason: &'static str) -> Alert {
    Alert {
        reason,
        details: vec![Block::Text(OPEN_KILN.into())],
        offer: None,
    }
}

/// The alert for `what`, or `None` once it no longer applies. `thread` is the listed thread
/// that reports it, and `source` the one an ask is in.
pub(super) fn describe(
    what: &What,
    thread: &ThreadProjection,
    source: Option<&ThreadProjection>,
    now: DateTime<Utc>,
) -> Option<Alert> {
    let state = ThreadState::from(thread);
    if state.archived || thread.thread.deleted_at.is_some() {
        return None;
    }
    let latest =
        |run: &RunId| state.latest_run_id.as_deref() == Some(run.as_str()) && !state.working;
    match what {
        What::Ask { ask, step, .. } => {
            let source = source?;
            if source.thread.archived_at.is_some() || !asks(source).contains(ask) {
                return None;
            }
            match ask {
                Ask::Request(id) => Some(approval_request(source, id)),
                Ask::Question(id) => question_request(source, id, *step),
                Ask::Card(id) => Some(card(source, id)),
            }
        }
        What::Completion(run) => {
            let snoozed = state.snoozed_until.is_some_and(|until| now < until);
            (latest(run) && state.latest_run_ok && !snoozed).then(|| completed(thread, run))
        }
        // Asked for from Telegram, so later runs and a snooze do not hold it back.
        What::Answer(run) => thread
            .runs
            .iter()
            .any(|other| &other.id == run && other.status == RunStatus::Completed)
            .then(|| completed(thread, run)),
        What::Failure(run) => {
            if !(latest(run) && state.failed) {
                return None;
            }
            let shell = kiln_domain::thread_shell(thread);
            let mut details: Vec<Block> = shell
                .last_error
                .flatten()
                .iter()
                .flat_map(|error| blocks(error))
                .collect();
            if let Some(reset) = shell.usage_limit_reset_at.flatten() {
                details.push(Block::Text(format!("Resets at {reset}")));
            }
            Some(Alert {
                reason: if state.usage_limited {
                    "Hit a usage limit"
                } else {
                    "Failed"
                },
                details,
                offer: None,
            })
        }
        What::Guest(_) => {
            let message = pending_guest_message(thread)?;
            Some(Alert {
                reason: "Has a guest message",
                details: message["text"].as_str().map(blocks).unwrap_or_default(),
                offer: None,
            })
        }
    }
}

fn completed(thread: &ThreadProjection, run: &RunId) -> Alert {
    Alert {
        reason: "Completed",
        details: final_answer(thread, run)
            .iter()
            .flat_map(|answer| blocks(answer))
            .collect(),
        offer: None,
    }
}

/// A secret or link card. Nothing of it is sent: Telegram is no place to answer one.
fn card(source: &ThreadProjection, id: &TurnItemId) -> Alert {
    let secret = source
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .any(|item| &item.id == id && matches!(item.body, TurnItemBody::SecretRequest(_)));
    open_kiln(if secret {
        "Needs a secret"
    } else {
        "Needs a link approved"
    })
}

fn question_request(
    source: &ThreadProjection,
    id: &RuntimeRequestId,
    step: usize,
) -> Option<Alert> {
    let runtime = source
        .runtime_requests
        .iter()
        .find(|request| &request.id == id)?;
    if !matches!(runtime.response_capability, ResponseCapability::Live { .. }) {
        return Some(open_kiln("Has a question"));
    }
    // Providers can publish the pending request before the card with its details.
    let questions = pending_questions(source, id)?;
    let Some(asked) = questions.get(step) else {
        return questions.is_empty().then(|| open_kiln("Has a question"));
    };
    let choice = |action| TelegramChoice::Question { step, action };
    let mut choices: Vec<_> = asked
        .options
        .iter()
        .enumerate()
        .map(|(index, option)| (option.label.clone(), choice(Choice::Option(index))))
        .collect();
    let mut details = question(asked);
    if questions.len() > 1 {
        details.insert(
            0,
            Block::Text(format!("Question {} of {}", step + 1, questions.len())),
        );
    }
    if asked.multi_select == Some(true) && !asked.options.is_empty() {
        choices.push(("Confirm".into(), choice(Choice::Confirm)));
        choices.push(("Clear selection".into(), choice(Choice::Clear)));
        details.push(Block::Text(
            "Tap each option you want, then tap Confirm.".into(),
        ));
    } else if asked.required == Some(false) {
        choices.push(("Skip".into(), choice(Choice::Skip)));
    }
    if asked.options.is_empty() && asked.allow_custom_answer != Some(false) {
        details.push(Block::Text("Type your answer in this topic.".into()));
    }
    let offer = if choices.is_empty() && asked.allow_custom_answer == Some(false) {
        details.push(Block::Text(OPEN_KILN.into()));
        None
    } else {
        Some(Offer {
            thread: source.thread.id.clone(),
            request: id.clone(),
            question_step: Some(step),
            choices,
        })
    };
    Some(Alert {
        reason: "Has a question",
        details,
        offer,
    })
}

fn approval_request(source: &ThreadProjection, id: &RuntimeRequestId) -> Alert {
    for item in source.turn_items.iter().filter_map(TurnItem::known) {
        if let TurnItemBody::ApprovalRequest(asked) = &item.body
            && &asked.request_id == id
        {
            return approval(source, item, asked);
        }
    }
    open_kiln("Needs approval")
}

fn approval(source: &ThreadProjection, item: &KnownTurnItem, asked: &ApprovalRequestItem) -> Alert {
    let whole = shown_whole(source, item, asked);
    // Only a request a live session is waiting on can be answered. Declining one that cannot
    // be shown is safe; approving it is not.
    let offer = source
        .runtime_requests
        .iter()
        .any(|request| {
            request.id == asked.request_id
                && matches!(request.response_capability, ResponseCapability::Live { .. })
        })
        .then(|| {
            let approve = whole.is_some().then_some((
                "Approve".into(),
                TelegramChoice::Decision(ApprovalDecision::Accept),
            ));
            let decline = (
                "Decline".into(),
                TelegramChoice::Decision(ApprovalDecision::Decline),
            );
            Offer {
                thread: source.thread.id.clone(),
                request: asked.request_id.clone(),
                question_step: None,
                choices: approve.into_iter().chain([decline]).collect(),
            }
        });
    let reason = asked.reason.as_deref().into_iter().flat_map(blocks);
    let details = match whole {
        Some(mut shown) => {
            shown.extend(reason);
            shown
        }
        None => {
            let action = match asked.request_kind {
                ProviderRequestKind::Command => Some("Run this command:"),
                ProviderRequestKind::FileRead => Some("Read this file:"),
                ProviderRequestKind::FileChange => Some("Change this file:"),
                // What these would allow is not in the prompt.
                _ => None,
            };
            let prompt = asked.prompt.as_deref().filter(|p| !p.trim().is_empty());
            match action.zip(prompt) {
                Some((action, prompt)) => {
                    let mut details = vec![Block::Text(action.into()), Block::code(prompt)];
                    details.extend(reason);
                    details.push(Block::Text(
                        "Open Kiln to see exactly what this does.".into(),
                    ));
                    details
                }
                None => vec![Block::Text(OPEN_KILN.into())],
            }
        }
    };
    Alert {
        reason: "Needs approval",
        details,
        offer,
    }
}

/// Everything an approval would allow, or `None` if that cannot be said for certain. The
/// prompt is the provider's summary, so it is checked against the tool call it is about.
fn shown_whole(
    source: &ThreadProjection,
    item: &KnownTurnItem,
    asked: &ApprovalRequestItem,
) -> Option<Vec<Block>> {
    // The card's own native ref is the request's, which for Claude is not the call's. Every
    // provider names a request after the call it is about; where one does not, nothing is
    // certain.
    let (call, driver) = source
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .filter(|call| {
            call.run_id == item.run_id && !matches!(call.body, TurnItemBody::ApprovalRequest(_))
        })
        .filter_map(|call| {
            let native = call.native_item_ref.as_ref()?;
            (native.native_id.as_deref() == Some(asked.request_id.as_str()))
                .then(|| (call, native.driver.as_str()))
        })
        .max_by_key(|(call, _)| call.ordinal)?;
    let text = |text: &str| Block::Text(text.into());
    let shown = match (&asked.request_kind, &call.body) {
        (ProviderRequestKind::Command, TurnItemBody::CommandExecution(command)) => {
            // Codex adds where it runs and what it may reach on the lines after.
            let prompt = asked.prompt.as_deref()?;
            let rest = prompt.strip_prefix(command.input.as_str())?;
            if command.input.trim().is_empty() || !(rest.is_empty() || rest.starts_with('\n')) {
                return None;
            }
            vec![text("Run this command:"), Block::code(prompt)]
        }
        // Codex's permission requests grant more than the call they are about says.
        (
            ProviderRequestKind::Command | ProviderRequestKind::FileRead,
            TurnItemBody::DynamicTool(tool),
        ) if driver != "codex" => {
            tool.input.as_object().filter(|input| !input.is_empty())?;
            vec![
                text("Use this tool:"),
                Block::code(tool.tool_name.clone()?),
                Block::code(serde_json::to_string_pretty(&tool.input).ok()?),
            ]
        }
        // Only Claude's two simple edits keep all of what they will write.
        (ProviderRequestKind::FileChange, TurnItemBody::FileChange(change))
            if driver == "claudeAgent" =>
        {
            let new = Block::code(change.new_str.clone()?);
            let file = Block::code(change.file_name.clone());
            match (call.title.as_deref()?, &change.old_str) {
                ("Edit", Some(old)) => vec![
                    text("Change this file:"),
                    file,
                    text("Replace:"),
                    Block::code(old.clone()),
                    text("With:"),
                    new,
                ],
                ("Write", None) => vec![text("Write this file:"), file, text("With:"), new],
                _ => return None,
            }
        }
        _ => return None,
    };
    let length: usize = shown
        .iter()
        .map(|block| match block {
            Block::Text(text) | Block::Code { text, .. } => text.encode_utf16().count(),
        })
        .sum();
    (length <= SHOWN_LIMIT).then_some(shown)
}

fn question(question: &UserInputQuestion) -> Vec<Block> {
    let mut found = blocks(&format!("{}: {}", question.header, question.question));
    for option in &question.options {
        let described = if option.description.trim().is_empty() {
            format!("• {}", option.label)
        } else {
            format!("• {}: {}", option.label, option.description)
        };
        found.extend(blocks(&described));
        if let Some(preview) = &option.preview {
            found.push(Block::code(preview.clone()));
        }
    }
    found
}

/// The message: the title and reason, then the details when the mode shares them.
pub(super) fn message(title: &str, alert: Alert, mode: Mode) -> Vec<Block> {
    let mut found = vec![Block::Text(format!("{title}\n{}", alert.reason))];
    if mode == Mode::FullContent {
        found.extend(alert.details);
    }
    found
}
