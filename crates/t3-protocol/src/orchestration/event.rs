//! `OrchestrationV2DomainEvent` and its stored envelope.
//!
//! Every event carries the whole entity it changed, so applying one is an upsert by id. An event
//! `type` this build does not know decodes to [`EventBody::Unknown`] with its payload kept, so a
//! client can skip it and still advance its cursor; a known `type` must decode in full.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::provider::{ProviderSession, ProviderSessionDetached, ProviderThread, ProviderTurn};
use super::records::{
    Checkpoint, CheckpointRollbackRequest, CheckpointScope, ContextHandoff, ContextTransfer,
    ConversationMessage, PlanArtifact, RuntimeRequest, Subagent,
};
use super::run::{ExecutionNode, Run, RunAttempt, RunBackgroundWorkCancelled, RunOutputSubmitted};
use super::thread::{AppThread, ThreadVisit};
use super::turn_item::TurnItem;
use crate::ids::{
    CommandId, EventId, NodeId, ProviderDriverKind, ProviderInstanceId, RawEventId, RunId, ThreadId,
};
use crate::time::Timestamp;

/// An event as the log stores and streams it: `{sequence, commandId, event}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredEvent {
    pub sequence: u64,
    pub command_id: Option<CommandId>,
    pub event: DomainEvent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainEvent {
    pub id: EventId,
    pub thread_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<ProviderDriverKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<ProviderInstanceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_event_id: Option<RawEventId>,
    pub occurred_at: Timestamp,
    /// The `type` and `payload` keys.
    #[serde(flatten)]
    pub body: EventBody,
}

/// The `thread.*` event types whose payload is the whole updated [`AppThread`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThreadChange {
    Archived,
    Unarchived,
    Deleted,
    Settled,
    Unsettled,
    Snoozed,
    Unsnoozed,
    Pinned,
    AutoSettleSet,
    Unpinned,
    PinReordered,
    ActiveReordered,
    TagsUpdated,
    Visited,
    MarkedUnread,
    MetadataUpdated,
    PullRequestSynced,
    IssueSynced,
    RuntimeModeUpdated,
    InteractionModeUpdated,
    ModelSelectionUpdated,
    ProviderSwitched,
    GuestShareUpdated,
}

const THREAD_CHANGES: &[(ThreadChange, &str)] = &[
    (ThreadChange::Archived, "thread.archived"),
    (ThreadChange::Unarchived, "thread.unarchived"),
    (ThreadChange::Deleted, "thread.deleted"),
    (ThreadChange::Settled, "thread.settled"),
    (ThreadChange::Unsettled, "thread.unsettled"),
    (ThreadChange::Snoozed, "thread.snoozed"),
    (ThreadChange::Unsnoozed, "thread.unsnoozed"),
    (ThreadChange::Pinned, "thread.pinned"),
    (ThreadChange::AutoSettleSet, "thread.auto-settle-set"),
    (ThreadChange::Unpinned, "thread.unpinned"),
    (ThreadChange::PinReordered, "thread.pin-reordered"),
    (ThreadChange::ActiveReordered, "thread.active-reordered"),
    (ThreadChange::TagsUpdated, "thread.tags-updated"),
    (ThreadChange::Visited, "thread.visited"),
    (ThreadChange::MarkedUnread, "thread.marked-unread"),
    (ThreadChange::MetadataUpdated, "thread.metadata-updated"),
    (
        ThreadChange::PullRequestSynced,
        "thread.pull-request-synced",
    ),
    (ThreadChange::IssueSynced, "thread.issue-synced"),
    (
        ThreadChange::RuntimeModeUpdated,
        "thread.runtime-mode-updated",
    ),
    (
        ThreadChange::InteractionModeUpdated,
        "thread.interaction-mode-updated",
    ),
    (
        ThreadChange::ModelSelectionUpdated,
        "thread.model-selection-updated",
    ),
    (ThreadChange::ProviderSwitched, "thread.provider-switched"),
    (
        ThreadChange::GuestShareUpdated,
        "thread.guest-share-updated",
    ),
];

impl ThreadChange {
    pub fn event_type(self) -> &'static str {
        THREAD_CHANGES
            .iter()
            .find(|(change, _)| *change == self)
            .map(|(_, name)| *name)
            .expect("every thread change has a name")
    }

    fn from_event_type(event_type: &str) -> Option<Self> {
        THREAD_CHANGES
            .iter()
            .find(|(_, name)| *name == event_type)
            .map(|(change, _)| *change)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum EventBody {
    ThreadCreated(Box<AppThread>),
    /// One of the `thread.*` mutations that carry the full updated thread.
    ThreadChanged(ThreadChange, Box<AppThread>),
    /// `ThreadPullRequestLink`, kept as sent.
    ThreadPullRequestLinkUpdated(Value),
    ThreadVisitRecorded(ThreadVisit),
    RunCreated(Box<Run>),
    RunUpdated(Box<Run>),
    RunBackgroundWorkCancelled(RunBackgroundWorkCancelled),
    RunOutputSubmitted(RunOutputSubmitted),
    RunAttemptCreated(RunAttempt),
    RunAttemptUpdated(RunAttempt),
    NodeUpdated(ExecutionNode),
    SubagentUpdated(Box<Subagent>),
    ProviderSessionAttached(Box<ProviderSession>),
    ProviderSessionUpdated(Box<ProviderSession>),
    ProviderSessionDetached(ProviderSessionDetached),
    ProviderThreadUpdated(Box<ProviderThread>),
    ProviderTurnUpdated(Box<ProviderTurn>),
    RuntimeRequestUpdated(RuntimeRequest),
    MessageUpdated(Box<ConversationMessage>),
    TurnItemUpdated(TurnItem),
    PlanUpdated(PlanArtifact),
    CheckpointScopeCreated(CheckpointScope),
    CheckpointCaptured(Checkpoint),
    CheckpointRollbackRequested(CheckpointRollbackRequest),
    ContextHandoffUpdated(Box<ContextHandoff>),
    ContextTransferCreated(Box<ContextTransfer>),
    ContextTransferUpdated(Box<ContextTransfer>),
    /// A `type` from a newer server. Never produce one.
    Unknown {
        event_type: String,
        payload: Option<Value>,
    },
}

impl EventBody {
    pub fn event_type(&self) -> &str {
        match self {
            Self::ThreadCreated(_) => "thread.created",
            Self::ThreadChanged(change, _) => change.event_type(),
            Self::ThreadPullRequestLinkUpdated(_) => "thread.pull-request-link-updated",
            Self::ThreadVisitRecorded(_) => "thread.visit-recorded",
            Self::RunCreated(_) => "run.created",
            Self::RunUpdated(_) => "run.updated",
            Self::RunBackgroundWorkCancelled(_) => "run.background-work-cancelled",
            Self::RunOutputSubmitted(_) => "run.output-submitted",
            Self::RunAttemptCreated(_) => "run-attempt.created",
            Self::RunAttemptUpdated(_) => "run-attempt.updated",
            Self::NodeUpdated(_) => "node.updated",
            Self::SubagentUpdated(_) => "subagent.updated",
            Self::ProviderSessionAttached(_) => "provider-session.attached",
            Self::ProviderSessionUpdated(_) => "provider-session.updated",
            Self::ProviderSessionDetached(_) => "provider-session.detached",
            Self::ProviderThreadUpdated(_) => "provider-thread.updated",
            Self::ProviderTurnUpdated(_) => "provider-turn.updated",
            Self::RuntimeRequestUpdated(_) => "runtime-request.updated",
            Self::MessageUpdated(_) => "message.updated",
            Self::TurnItemUpdated(_) => "turn-item.updated",
            Self::PlanUpdated(_) => "plan.updated",
            Self::CheckpointScopeCreated(_) => "checkpoint-scope.created",
            Self::CheckpointCaptured(_) => "checkpoint.captured",
            Self::CheckpointRollbackRequested(_) => "checkpoint.rollback-requested",
            Self::ContextHandoffUpdated(_) => "context-handoff.updated",
            Self::ContextTransferCreated(_) => "context-transfer.created",
            Self::ContextTransferUpdated(_) => "context-transfer.updated",
            Self::Unknown { event_type, .. } => event_type,
        }
    }

    fn from_parts(event_type: String, payload: Option<Value>) -> Result<Self, serde_json::Error> {
        fn decode<T: serde::de::DeserializeOwned>(
            payload: Option<Value>,
        ) -> Result<T, serde_json::Error> {
            serde_json::from_value(payload.unwrap_or(Value::Null))
        }
        if let Some(change) = ThreadChange::from_event_type(&event_type) {
            return Ok(Self::ThreadChanged(change, decode(payload)?));
        }
        Ok(match event_type.as_str() {
            "thread.created" => Self::ThreadCreated(decode(payload)?),
            "thread.pull-request-link-updated" => {
                Self::ThreadPullRequestLinkUpdated(decode(payload)?)
            }
            "thread.visit-recorded" => Self::ThreadVisitRecorded(decode(payload)?),
            "run.created" => Self::RunCreated(decode(payload)?),
            "run.updated" => Self::RunUpdated(decode(payload)?),
            "run.background-work-cancelled" => Self::RunBackgroundWorkCancelled(decode(payload)?),
            "run.output-submitted" => Self::RunOutputSubmitted(decode(payload)?),
            "run-attempt.created" => Self::RunAttemptCreated(decode(payload)?),
            "run-attempt.updated" => Self::RunAttemptUpdated(decode(payload)?),
            "node.updated" => Self::NodeUpdated(decode(payload)?),
            "subagent.updated" => Self::SubagentUpdated(decode(payload)?),
            "provider-session.attached" => Self::ProviderSessionAttached(decode(payload)?),
            "provider-session.updated" => Self::ProviderSessionUpdated(decode(payload)?),
            "provider-session.detached" => Self::ProviderSessionDetached(decode(payload)?),
            "provider-thread.updated" => Self::ProviderThreadUpdated(decode(payload)?),
            "provider-turn.updated" => Self::ProviderTurnUpdated(decode(payload)?),
            "runtime-request.updated" => Self::RuntimeRequestUpdated(decode(payload)?),
            "message.updated" => Self::MessageUpdated(decode(payload)?),
            "turn-item.updated" => Self::TurnItemUpdated(decode(payload)?),
            "plan.updated" => Self::PlanUpdated(decode(payload)?),
            "checkpoint-scope.created" => Self::CheckpointScopeCreated(decode(payload)?),
            "checkpoint.captured" => Self::CheckpointCaptured(decode(payload)?),
            "checkpoint.rollback-requested" => Self::CheckpointRollbackRequested(decode(payload)?),
            "context-handoff.updated" => Self::ContextHandoffUpdated(decode(payload)?),
            "context-transfer.created" => Self::ContextTransferCreated(decode(payload)?),
            "context-transfer.updated" => Self::ContextTransferUpdated(decode(payload)?),
            _ => Self::Unknown {
                event_type,
                payload,
            },
        })
    }

    fn payload(&self) -> Result<Option<Value>, serde_json::Error> {
        let value = match self {
            Self::ThreadCreated(thread) | Self::ThreadChanged(_, thread) => {
                serde_json::to_value(thread)?
            }
            Self::ThreadPullRequestLinkUpdated(link) => link.clone(),
            Self::ThreadVisitRecorded(visit) => serde_json::to_value(visit)?,
            Self::RunCreated(run) | Self::RunUpdated(run) => serde_json::to_value(run)?,
            Self::RunBackgroundWorkCancelled(payload) => serde_json::to_value(payload)?,
            Self::RunOutputSubmitted(payload) => serde_json::to_value(payload)?,
            Self::RunAttemptCreated(attempt) | Self::RunAttemptUpdated(attempt) => {
                serde_json::to_value(attempt)?
            }
            Self::NodeUpdated(node) => serde_json::to_value(node)?,
            Self::SubagentUpdated(subagent) => serde_json::to_value(subagent)?,
            Self::ProviderSessionAttached(session) | Self::ProviderSessionUpdated(session) => {
                serde_json::to_value(session)?
            }
            Self::ProviderSessionDetached(detached) => serde_json::to_value(detached)?,
            Self::ProviderThreadUpdated(thread) => serde_json::to_value(thread)?,
            Self::ProviderTurnUpdated(turn) => serde_json::to_value(turn)?,
            Self::RuntimeRequestUpdated(request) => serde_json::to_value(request)?,
            Self::MessageUpdated(message) => serde_json::to_value(message)?,
            Self::TurnItemUpdated(item) => serde_json::to_value(item)?,
            Self::PlanUpdated(plan) => serde_json::to_value(plan)?,
            Self::CheckpointScopeCreated(scope) => serde_json::to_value(scope)?,
            Self::CheckpointCaptured(checkpoint) => serde_json::to_value(checkpoint)?,
            Self::CheckpointRollbackRequested(request) => serde_json::to_value(request)?,
            Self::ContextHandoffUpdated(handoff) => serde_json::to_value(handoff)?,
            Self::ContextTransferCreated(transfer) | Self::ContextTransferUpdated(transfer) => {
                serde_json::to_value(transfer)?
            }
            Self::Unknown { payload, .. } => return Ok(payload.clone()),
        };
        Ok(Some(value))
    }
}

#[derive(Serialize, Deserialize)]
struct RawBody {
    #[serde(rename = "type")]
    event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payload: Option<Value>,
}

impl Serialize for EventBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RawBody {
            event_type: self.event_type().to_owned(),
            payload: self.payload().map_err(serde::ser::Error::custom)?,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EventBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawBody::deserialize(deserializer)?;
        Self::from_parts(raw.event_type, raw.payload).map_err(serde::de::Error::custom)
    }
}
