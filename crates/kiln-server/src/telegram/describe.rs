//! What an alert says, read from the threads as they are when it is sent. An alert that no
//! longer applies says nothing.

use chrono::{DateTime, Utc};
use kiln_domain::{
    alerts::{ThreadState, pending_guest_messages},
    final_answer,
};
use kiln_protocol::telegram::Mode;
use kiln_protocol::time::Timestamp;
use kiln_protocol::{
    ids::{RunId, RuntimeRequestId, ThreadId, TurnItemId},
    orchestration::{
        ApprovalDecision, ApprovalRequestItem, ItemStatus, LinkRequestStatus,
        PendingRuntimeRequestSummary, ProviderRequestKind, ResponseCapability, RunStatus,
        RuntimeRequestKind, RuntimeRequestStatus, SecretRequestStatus, ThreadProjection, TurnItem,
        TurnItemBody, UserInputQuestion,
    },
};
use kiln_providers::events::PrivateDetails;
use kiln_store::{TelegramChoice, TelegramQuestionChoice as Choice};

use super::content::{Block, blocks};
use super::native::shown_whole;
use super::questions::{pending_questions, questions_of};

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
    /// The provider goes on with the run, which was stopped. `at`: when Kiln gave up on it, as
    /// each stop is told of.
    NotStopped {
        run: RunId,
        at: Timestamp,
    },
}

impl What {
    pub(super) fn is_ask(&self) -> bool {
        matches!(self, Self::Ask { .. })
    }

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
            Self::NotStopped { run, at } => format!("not-stopped:{thread}:{run}:{at}"),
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

/// The run that goes on although it was stopped, if any.
pub(super) fn not_stopped(projection: &ThreadProjection) -> Option<What> {
    let items = projection.turn_items.iter().filter_map(TurnItem::known);
    items.rev().find_map(|item| {
        let TurnItemBody::RunInterruptRequest(request) = &item.body else {
            return None;
        };
        let run = item.run_id.as_ref()?;
        let open = projection
            .runs
            .iter()
            .any(|other| &other.id == run && crate::effects::run_is_open(other));
        let at = request.unresponsive_at.filter(|_| open)?;
        Some(What::NotStopped {
            run: run.clone(),
            at,
        })
    })
}

/// The newest guest message still waiting, if any.
pub(super) fn pending_guest_message(projection: &ThreadProjection) -> Option<&serde_json::Value> {
    pending_guest_messages(projection).next_back()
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
/// An approval this message cannot show whole is offered for decline only.
const NO_APPROVE: &str = "Approve is offered only when this message can show everything it \
                          would allow. Open Kiln to approve it.";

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
    private: Option<&PrivateDetails>,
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
            if held_by_snooze(thread, source, ask, now) {
                return None;
            }
            match ask {
                Ask::Request(id) => Some(approval_request(source, id, private)),
                Ask::Question(id) if asks_for_a_secret(source, id, private) => {
                    Some(open_kiln("Has a question"))
                }
                Ask::Question(id) => question_request(source, id, *step),
                Ask::Card(id) => Some(card(source, id)),
            }
        }
        What::Completion(run) => {
            let snoozed = kiln_domain::is_snoozed(&kiln_domain::thread_shell(thread), now);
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
            if kiln_domain::is_snoozed(&shell, now) {
                return None;
            }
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
        What::NotStopped { .. } => {
            let now = not_stopped(thread)?;
            (now.key(&thread.thread.id) == what.key(&thread.thread.id)).then(|| Alert {
                reason: "Did not stop",
                details: vec![Block::Text(
                    "The turn goes on. Open the thread's terminal to stop it there.".into(),
                )],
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

/// Whether the thread's snooze covers this ask. As on the desktop, an approval always wakes a
/// thread, and a question or card does when it is raised after the snooze began.
fn held_by_snooze(
    thread: &ThreadProjection,
    source: &ThreadProjection,
    ask: &Ask,
    now: DateTime<Utc>,
) -> bool {
    let mut shell = kiln_domain::thread_shell(thread);
    // The one asking, which may be a child of this thread.
    shell.pending_runtime_request = match ask {
        Ask::Request(id) | Ask::Question(id) => source
            .runtime_requests
            .iter()
            .find(|request| &request.id == id)
            .map(|request| PendingRuntimeRequestSummary {
                id: request.id.clone(),
                kind: request.kind,
                created_at: request.created_at,
                blocking: None,
                user_only: None,
            }),
        Ask::Card(_) => None,
    };
    let raised_since = match (ask, shell.snoozed_at.flatten()) {
        (Ask::Card(id), Some(snoozed_at)) => source
            .turn_items
            .iter()
            .filter_map(TurnItem::known)
            .any(|item| &item.id == id && item.started_at.is_some_and(|at| at > snoozed_at)),
        _ => false,
    };
    !raised_since && kiln_domain::is_snoozed(&shell, now)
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

pub(super) fn is_secret_card(source: &ThreadProjection, id: &TurnItemId) -> bool {
    source
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .any(|item| &item.id == id && matches!(item.body, TurnItemBody::SecretRequest(_)))
}

/// A secret or link card. Nothing of it is sent: Telegram is no place to answer one.
fn card(source: &ThreadProjection, id: &TurnItemId) -> Alert {
    open_kiln(if is_secret_card(source, id) {
        "Needs a secret"
    } else {
        "Needs a link approved"
    })
}

/// Why nobody can answer a request from here, for one that is answered elsewhere alone.
fn only_elsewhere<'a>(source: &'a ThreadProjection, id: &RuntimeRequestId) -> Option<&'a str> {
    let mut requests = source.runtime_requests.iter();
    match &requests
        .find(|request| &request.id == id)?
        .response_capability
    {
        ResponseCapability::NotResumable { reason } => Some(reason),
        _ => None,
    }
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
    if let Some(why) = only_elsewhere(source, id) {
        let questions = questions_of(source, id)?;
        let mut details: Vec<_> = questions.iter().flat_map(question).collect();
        details.push(Block::Text(why.into()));
        return Some(Alert {
            reason: "Has a question",
            details,
            offer: None,
        });
    }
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

/// Whether a question asks for a secret. Codex can mark one as secret; without its word on a
/// request of its own, it is taken to be.
pub(super) fn asks_for_a_secret(
    source: &ThreadProjection,
    id: &RuntimeRequestId,
    private: Option<&PrivateDetails>,
) -> bool {
    match private {
        Some(PrivateDetails::CodexQuestions { secret }) => *secret,
        _ => source
            .runtime_requests
            .iter()
            .find(|request| &request.id == id)
            .and_then(|request| request.native_request_ref.as_ref())
            .is_some_and(|native| native.driver.as_str() == "codex"),
    }
}

fn approval_request(
    source: &ThreadProjection,
    id: &RuntimeRequestId,
    private: Option<&PrivateDetails>,
) -> Alert {
    for item in source.turn_items.iter().filter_map(TurnItem::known) {
        if let TurnItemBody::ApprovalRequest(asked) = &item.body
            && &asked.request_id == id
        {
            return approval(source, asked, private);
        }
    }
    open_kiln("Needs approval")
}

fn approval(
    source: &ThreadProjection,
    asked: &ApprovalRequestItem,
    private: Option<&PrivateDetails>,
) -> Alert {
    let prompt = asked.prompt.as_deref().filter(|p| !p.trim().is_empty());
    let action = match asked.request_kind {
        ProviderRequestKind::Command => Some("Run this command:"),
        ProviderRequestKind::FileRead => Some("Read this file:"),
        ProviderRequestKind::FileChange => Some("Change this file:"),
        // What these would allow is not in the prompt.
        _ => None,
    };
    if let Some(why) = only_elsewhere(source, &asked.request_id) {
        let mut details: Vec<_> = action
            .map(|text| Block::Text(text.into()))
            .into_iter()
            .collect();
        details.extend(prompt.map(Block::code));
        details.push(Block::Text(why.into()));
        return Alert {
            reason: "Needs approval",
            details,
            offer: None,
        };
    }
    let whole = private.and_then(|details| shown_whole(details, asked.request_kind));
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
    let declinable_only = offer.is_some() && whole.is_none();
    let mut details = match whole {
        Some(mut shown) => {
            shown.extend(reason);
            shown
        }
        None => match action.zip(prompt) {
            Some((action, prompt)) => {
                let mut details = vec![Block::Text(action.into()), Block::code(prompt)];
                details.extend(reason);
                details.push(Block::Text(
                    "Open Kiln to see exactly what this does.".into(),
                ));
                details
            }
            None => vec![Block::Text(OPEN_KILN.into())],
        },
    };
    if declinable_only {
        // Say why there is no Approve, in place of the general pointer to Kiln.
        details.pop();
        details.push(Block::Text(NO_APPROVE.into()));
    }
    Alert {
        reason: "Needs approval",
        details,
        offer,
    }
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
