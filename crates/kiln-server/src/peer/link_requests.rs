//! Links an agent asks the user to make (`t3_environment_link`, `PeerLinkRequests.ts`).
//!
//! The user picks the machine and access in a card, and their client answers with its addresses
//! and a pairing code that goes straight to [`PeerLinks::link`], never into the transcript or the
//! agent's context. Asking does not wait (provider CLIs abandon a long tool call): the answer
//! reaches the agent as a notification message, recorded with the card in one command.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use kiln_mcp::input::EnvironmentLinkInput;
use kiln_mcp::{CallerContext, FailureCode, McpFailure, ToolResult};
use kiln_protocol::ids::{ThreadId, TurnItemId, encode_part};
use kiln_protocol::orchestration::{
    Command, KnownTurnItem, LinkRequestItem, LinkRequestStatus, LinkRequestWake, Notification,
    NotificationOutcome, ThreadProjection, TurnItem, TurnItemBody,
};
use kiln_protocol::peer::{McpClientAccess, PeerLink, PeerLinkCreateInput};
use serde::Deserialize;
use serde_json::{Value, json};

use super::links::{LINKED_ENVIRONMENTS_OFF, PeerLinks};
use crate::orchestrator::Orchestrator;
use crate::rpc::RpcError;

/// `PeerLinkRequestAnswerInput`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerInput {
    pub thread_id: ThreadId,
    pub turn_item_id: TurnItemId,
    pub answer: Answer,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum Answer {
    Link {
        environment_id: Option<String>,
        label: Option<String>,
        urls: Vec<String>,
        access: McpClientAccess,
        pairing_code: String,
    },
    UseExisting {
        environment_id: String,
    },
    Decline,
}

/// What a card update may change (`LinkRequestOutcome`).
#[derive(Clone, Debug, Default)]
struct Outcome {
    status: Option<LinkRequestStatus>,
    linked_environment_id: Option<String>,
    linked_label: Option<String>,
    linked_access: Option<String>,
    failure: Option<String>,
}

impl Outcome {
    fn status(&self) -> LinkRequestStatus {
        self.status.unwrap_or(LinkRequestStatus::Pending)
    }

    fn linked(link: &PeerLink) -> Self {
        Outcome {
            status: Some(LinkRequestStatus::Linked),
            linked_environment_id: Some(link.environment_id.clone()),
            linked_label: Some(link.label.clone()),
            linked_access: Some(link.access.as_str().to_owned()),
            failure: None,
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Outcome {
            status: Some(LinkRequestStatus::Failed),
            failure: Some(message.into()),
            ..Outcome::default()
        }
    }
}

/// `PeerLinkRequestError`, by `reason`.
fn error(reason: &str) -> RpcError {
    RpcError::Fail(json!({"_tag": "PeerLinkRequestError", "reason": reason}))
}

pub struct PeerLinkRequests {
    orchestrator: Orchestrator,
    links: Arc<PeerLinks>,
    /// Cards being answered now: two answers racing on one card must not both link, and a link
    /// made meanwhile leaves them open for their own answer to end.
    answering: Mutex<HashSet<String>>,
}

/// Turn item ids are global; scope the key to this thread and provider session.
fn card_id(thread: &ThreadId, namespace: &str, key: &str) -> TurnItemId {
    TurnItemId::from(format!(
        "turn-item:link-request:{}:{}:{}",
        encode_part(thread.as_str()),
        encode_part(namespace),
        encode_part(key)
    ))
}

fn read_card(projection: &ThreadProjection, id: &str) -> Option<(KnownTurnItem, LinkRequestItem)> {
    projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| item.id.as_str() == id)
        .and_then(|item| match &item.body {
            TurnItemBody::LinkRequest(card) => Some((item.clone(), card.clone())),
            _ => None,
        })
}

/// What the agent's words call the target: its address, its id, or the user's pick.
fn target(card: &LinkRequestItem) -> String {
    card.url
        .clone()
        .or_else(|| card.environment_id.as_ref().map(ToString::to_string))
        .unwrap_or_else(|| "a machine".into())
}

/// What a retry hears: the card's outcome, without anything the user typed.
fn result_of(item: &KnownTurnItem, card: &LinkRequestItem) -> Value {
    match card.link_status {
        LinkRequestStatus::Pending => json!({"status": "pending", "turnItemId": item.id}),
        LinkRequestStatus::Linked => json!({
            "status": "linked",
            "environmentId": card.linked_environment_id,
            "label": card.linked_label.clone().unwrap_or_else(|| target(card)),
            "access": card.linked_access,
        }),
        LinkRequestStatus::Failed => json!({
            "status": "failed",
            "message": card.failure.clone().unwrap_or_else(|| "The link could not be made.".into()),
        }),
        LinkRequestStatus::Declined => json!({"status": "declined"}),
        LinkRequestStatus::Cancelled => json!({"status": "cancelled"}),
    }
}

/// The notification an answer sends the agent (`outcomeNotice`). It carries the outcome only,
/// never the pairing code.
fn outcome_notice(card: &LinkRequestItem, outcome: &Outcome) -> (String, Notification) {
    let target = target(card);
    let notification = |outcome: NotificationOutcome, summary: String| Notification {
        source: json!({"kind": "background_task"}),
        outcome,
        summary,
        detail: None,
    };
    match outcome.status() {
        LinkRequestStatus::Linked => {
            let label = outcome.linked_label.clone().unwrap_or(target);
            (
                format!(
                    "The user linked {label} with {} access. Pass environmentId {} to act there.",
                    outcome.linked_access.as_deref().unwrap_or_default(),
                    outcome.linked_environment_id.as_deref().unwrap_or_default()
                ),
                notification(NotificationOutcome::Completed, format!("Linked {label}")),
            )
        }
        LinkRequestStatus::Failed => (
            format!(
                "Linking {target} failed: {}. Call t3_environment_link again if the user still wants it.",
                outcome
                    .failure
                    .as_deref()
                    .unwrap_or("the other environment refused")
            ),
            notification(
                NotificationOutcome::Failed,
                format!("Could not link {target}"),
            ),
        ),
        _ => (
            format!("The user declined to link {target}."),
            notification(
                NotificationOutcome::Cancelled,
                format!("Declined to link {target}"),
            ),
        ),
    }
}

fn record(
    command_id: String,
    thread: &ThreadId,
    item: &KnownTurnItem,
    card: &LinkRequestItem,
    outcome: &Outcome,
    wake: Option<LinkRequestWake>,
    answering: Vec<TurnItemId>,
) -> Command {
    Command::LinkRequestRecord {
        command_id: command_id.into(),
        thread_id: thread.clone(),
        run_id: item.run_id.clone().expect("cards belong to runs"),
        node_id: item.node_id.clone().expect("cards belong to runs"),
        turn_item_id: item.id.clone(),
        url: card.url.clone(),
        reason: card.reason.clone(),
        environment_id: card.environment_id.clone(),
        label: card.label.clone(),
        hint: card.hint.clone(),
        requested_access: card.requested_access.clone(),
        link_status: outcome.status(),
        linked_environment_id: outcome.linked_environment_id.clone().map(Into::into),
        linked_label: outcome.linked_label.clone(),
        linked_access: outcome.linked_access.clone(),
        failure: outcome.failure.clone(),
        answering_turn_item_ids: (!answering.is_empty()).then_some(answering),
        wake,
    }
}

fn orchestration_error(message: impl Into<String>) -> McpFailure {
    McpFailure::new(FailureCode::OrchestrationError, message)
}

impl PeerLinkRequests {
    pub fn new(orchestrator: Orchestrator, links: Arc<PeerLinks>) -> Self {
        PeerLinkRequests {
            orchestrator,
            links,
            answering: Mutex::default(),
        }
    }

    /// The stored link to `environment_id`, or nothing once it has expired: an expired link needs
    /// a new pairing code, which only the card asks for.
    fn usable_link(&self, environment_id: &str) -> Option<PeerLink> {
        self.links
            .get(environment_id)
            .ok()
            .flatten()
            .filter(|link| link.expires_at.as_datetime() > Utc::now())
    }

    fn answering_ids(&self) -> Vec<TurnItemId> {
        self.answering
            .lock()
            .unwrap()
            .iter()
            .map(|id| TurnItemId::from(id.clone()))
            .collect()
    }

    async fn projection(&self, thread: &ThreadId) -> Option<ThreadProjection> {
        self.orchestrator.projection(thread).await.ok().flatten()
    }

    /// Shows a link card in the calling thread and returns at once. A retry with the same
    /// clientRequestId returns the card's current outcome.
    pub async fn request(&self, caller: &CallerContext, input: EnvironmentLinkInput) -> ToolResult {
        let thread = caller
            .thread
            .as_ref()
            .ok_or_else(|| {
                McpFailure::target_required("t3_environment_link is asked from a thread.")
            })?
            .thread_id
            .clone();
        if !self.links.enabled() {
            return Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF));
        }
        if input.url.is_some() && input.environment_id.is_some() {
            return Err(McpFailure::invalid_request(
                "Pass either environmentId or url, not both. Pass neither to let the user pick the machine.",
            ));
        }
        let namespace = caller.request_namespace.as_str();
        // A machine already linked needs no card: the agent can use it now.
        if let Some(linked) = input
            .environment_id
            .as_deref()
            .and_then(|id| self.usable_link(id))
        {
            if let Some(key) = &input.client_request_id {
                self.close_as_linked(&thread, &card_id(&thread, namespace, key), &linked)
                    .await;
            }
            return Ok(json!({
                "status": "linked",
                "environmentId": linked.environment_id,
                "label": linked.label,
                "access": linked.access,
            }));
        }
        let key = input
            .client_request_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let turn_item_id = card_id(&thread, namespace, &key);
        let projection = self
            .projection(&thread)
            .await
            .ok_or_else(|| orchestration_error("Unable to read the link request: no thread."))?;
        if input.client_request_id.is_some()
            && let Some((item, card)) = read_card(&projection, turn_item_id.as_str())
        {
            return Ok(result_of(&item, &card));
        }
        let run = projection
            .runs
            .iter()
            .rev()
            .find(|run| crate::effects::run_is_open(run))
            .filter(|run| run.root_node_id.is_some())
            .cloned()
            .ok_or_else(|| {
                McpFailure::new(
                    FailureCode::ParentNotActive,
                    "Asking to link an environment requires an active run owned by this MCP provider session.",
                )
            })?;
        let command = Command::LinkRequestRecord {
            command_id: format!(
                "command:mcp:{}:link-pending:{}",
                encode_part(namespace),
                encode_part(&key)
            )
            .into(),
            thread_id: thread.clone(),
            run_id: run.id.clone(),
            node_id: run.root_node_id.clone().expect("checked"),
            turn_item_id: turn_item_id.clone(),
            url: input.url.clone(),
            reason: input.reason.clone().unwrap_or_default(),
            environment_id: input.environment_id.clone().map(Into::into),
            label: None,
            hint: input.hint.clone(),
            requested_access: input.requested_access.map(|a| a.as_str().to_owned()),
            link_status: LinkRequestStatus::Pending,
            linked_environment_id: None,
            linked_label: None,
            linked_access: None,
            failure: None,
            answering_turn_item_ids: None,
            wake: None,
        };
        self.orchestrator.dispatch(command).await.map_err(|error| {
            orchestration_error(format!("Could not record the link request: {error}"))
        })?;
        Ok(json!({"status": "pending", "turnItemId": turn_item_id}))
    }

    /// Closes a card still waiting when its agent retries naming a machine linked meanwhile.
    /// Nothing wakes the agent: the retry itself returns the link.
    async fn close_as_linked(&self, thread: &ThreadId, id: &TurnItemId, linked: &PeerLink) {
        if !self.answering.lock().unwrap().insert(id.to_string()) {
            return;
        }
        if let Some(projection) = self.projection(thread).await
            && let Some((item, card)) = read_card(&projection, id.as_str())
            && card.link_status == LinkRequestStatus::Pending
            && item.run_id.is_some()
            && item.node_id.is_some()
        {
            let command = record(
                format!("link-request:{id}:linked-on-retry"),
                thread,
                &item,
                &card,
                &Outcome::linked(linked),
                None,
                self.answering_ids(),
            );
            if let Err(error) = self.orchestrator.dispatch(command).await {
                tracing::warn!(%error, "could not close a link request card");
            }
        }
        self.answering.lock().unwrap().remove(id.as_str());
    }

    /// Links the machine the user picked, or finds the link they chose to keep.
    async fn outcome(&self, answer: &Answer) -> Outcome {
        match answer {
            Answer::Decline => Outcome {
                status: Some(LinkRequestStatus::Declined),
                ..Outcome::default()
            },
            Answer::UseExisting { environment_id } => match self.usable_link(environment_id) {
                Some(link) => Outcome::linked(&link),
                None => Outcome::failed(
                    "That environment is no longer linked here, or its link expired. Link it again.",
                ),
            },
            Answer::Link {
                environment_id,
                label,
                urls,
                access,
                pairing_code,
            } => {
                let Some((url, alternates)) = urls.split_first() else {
                    return Outcome::failed("No address was given for the machine.");
                };
                let input = PeerLinkCreateInput {
                    url: url.clone(),
                    alternate_urls: (!alternates.is_empty()).then(|| alternates.to_vec()),
                    pairing_code: pairing_code.clone(),
                    access: *access,
                    expected_environment_id: environment_id.clone(),
                    expected_label: label.clone(),
                };
                match self.links.link(&input).await {
                    Ok(link) => Outcome::linked(&link),
                    Err(error) => Outcome::failed(error.message),
                }
            }
        }
    }

    /// Answers a pending card and tells the agent. Linking uses the pairing code once; a link the
    /// other environment refuses closes the card as failed, with its reason.
    pub async fn answer(&self, input: AnswerInput) -> Result<Value, RpcError> {
        let id = input.turn_item_id.to_string();
        if !self.answering.lock().unwrap().insert(id.clone()) {
            return Err(error("already_answered"));
        }
        let result = self.answer_held(&input).await;
        self.answering.lock().unwrap().remove(&id);
        result
    }

    async fn answer_held(&self, input: &AnswerInput) -> Result<Value, RpcError> {
        let thread = &input.thread_id;
        let projection = self
            .orchestrator
            .projection(thread)
            .await
            .map_err(|_| error("load_failed"))?
            .filter(|p| p.thread.deleted_at.is_none())
            .ok_or_else(|| error("not_found"))?;
        let (item, card) = read_card(&projection, input.turn_item_id.as_str())
            .ok_or_else(|| error("not_found"))?;
        if item.run_id.is_none() || item.node_id.is_none() {
            return Err(error("not_found"));
        }
        if card.link_status != LinkRequestStatus::Pending {
            return Err(error("already_answered"));
        }
        // An id beside an address is what answered there, recorded by an older server. Linking
        // that machine could send its pairing code to the address.
        let outcome = match &input.answer {
            Answer::Link {
                environment_id: Some(_),
                ..
            } if card.url.is_some() && card.environment_id.is_some() => {
                Outcome::failed("This request is from before an update. Ask for the link again.")
            }
            answer => self.outcome(answer).await,
        };
        let (text, notification) = outcome_notice(&card, &outcome);
        let status = serde_json::to_value(outcome.status()).unwrap();
        let mut answering = self.answering_ids();
        answering.retain(|other| other != &item.id);
        let command = record(
            format!("link-request:{}:{}", item.id, status.as_str().unwrap_or("")),
            thread,
            &item,
            &card,
            &outcome,
            Some(LinkRequestWake {
                message_id: format!("message:link-request:{}", item.id).into(),
                text,
                notification,
            }),
            answering,
        );
        self.orchestrator
            .dispatch(command)
            .await
            .map_err(|_| error("record_failed"))?;
        Ok(Value::Null)
    }
}
