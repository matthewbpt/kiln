//! What an alert says, read from the threads as they are when it is sent. An alert that no
//! longer applies says nothing.

use chrono::{DateTime, Utc};
use kiln_domain::{alerts::ThreadState, final_answer};
use kiln_protocol::telegram::Mode;
use kiln_protocol::{
    ids::{RunId, RuntimeRequestId, ThreadId, TurnItemId},
    orchestration::{
        ItemStatus, LinkRequestStatus, ProviderRequestKind, RunStatus, RuntimeRequestKind,
        RuntimeRequestStatus, SecretRequestStatus, ThreadProjection, TurnItem, TurnItemBody,
        UserInputQuestion,
    },
};

use super::content::{Block, blocks};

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

/// A reason line and, for full content, what is behind it.
pub(super) struct Alert {
    pub reason: &'static str,
    pub details: Vec<Block>,
}

const OPEN_KILN: &str = "Open Kiln to see and answer this.";

fn open_kiln(reason: &'static str) -> Alert {
    Alert {
        reason,
        details: vec![Block::Text(OPEN_KILN.into())],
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
            })
        }
        What::Guest(_) => {
            let message = pending_guest_message(thread)?;
            Some(Alert {
                reason: "Has a guest message",
                details: message["text"].as_str().map(blocks).unwrap_or_default(),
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
                };
            }
            TurnItemBody::ApprovalRequest(asked) if &asked.request_id == id => {
                let action = match asked.request_kind {
                    ProviderRequestKind::Command => "Run this command:",
                    ProviderRequestKind::FileRead => "Read this file:",
                    ProviderRequestKind::FileChange => "Change this file:",
                    // What these would allow is not in the prompt.
                    _ => return open_kiln("Needs approval"),
                };
                let Some(prompt) = asked.prompt.as_deref().filter(|p| !p.trim().is_empty()) else {
                    return open_kiln("Needs approval");
                };
                let mut details = vec![Block::Text(action.into()), Block::code(prompt)];
                details.extend(asked.reason.as_deref().into_iter().flat_map(blocks));
                return Alert {
                    reason: "Needs approval",
                    details,
                };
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
