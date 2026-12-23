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
use kiln_store::TelegramChoice;

use super::content::{Block, blocks};

/// What is being approved is shown whole or not offered for approval; more than this, a few
/// messages' worth, is not something to read on a phone.
const SHOWN_LIMIT: usize = 16_000;

/// What a thread can be waiting for the user to do. Each is announced once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    /// An approval or a question.
    Request(RuntimeRequestId),
    /// A secret or link card.
    Card(TurnItemId),
}

#[derive(Clone, Debug)]
pub(super) enum What {
    /// Asked by `source`: the alerting thread itself or an unlisted child of it.
    Ask {
        source: ThreadId,
        ask: Ask,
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
                ask: Ask::Request(id),
            } => format!("request:{source}:{id}"),
            Self::Ask {
                source,
                ask: Ask::Card(id),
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
        .map(|request| Ask::Request(request.id.clone()));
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
    /// One row of buttons, as `(label, what tapping it does)`.
    pub choices: Vec<(&'static str, TelegramChoice)>,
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
        What::Ask { ask, .. } => {
            let source = source?;
            if source.thread.archived_at.is_some() || !asks(source).contains(ask) {
                return None;
            }
            Some(match ask {
                Ask::Request(id) => request(source, id),
                Ask::Card(id) => card(source, id),
            })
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

fn request(source: &ThreadProjection, id: &RuntimeRequestId) -> Alert {
    let items = || source.turn_items.iter().filter_map(TurnItem::known);
    for item in items() {
        match &item.body {
            TurnItemBody::UserInputRequest(asked) if &asked.request_id == id => {
                return Alert {
                    reason: "Has a question",
                    details: asked.questions.iter().flat_map(question).collect(),
                    offer: None,
                };
            }
            TurnItemBody::ApprovalRequest(asked) if &asked.request_id == id => {
                return approval(source, item, asked);
            }
            _ => {}
        }
    }
    // No card says what it is: all that is known is its kind.
    let question = source
        .runtime_requests
        .iter()
        .any(|request| &request.id == id && request.kind == RuntimeRequestKind::UserInput);
    open_kiln(if question {
        "Has a question"
    } else {
        "Needs approval"
    })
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
                "Approve",
                TelegramChoice::Decision(ApprovalDecision::Accept),
            ));
            let decline = (
                "Decline",
                TelegramChoice::Decision(ApprovalDecision::Decline),
            );
            Offer {
                thread: source.thread.id.clone(),
                request: asked.request_id.clone(),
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
