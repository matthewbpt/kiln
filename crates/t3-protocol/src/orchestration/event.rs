//! `OrchestrationV2DomainEvent` and its stored envelope.
//!
//! Every event carries the whole entity it changed, so applying one is an upsert by id. An event
//! `type` this build does not know decodes to [`EventBody::Unknown`] with its payload kept, so a
//! client can skip it and still advance its cursor; a known `type` must decode in full.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::provider::{ProviderSession, ProviderSessionDetached, ProviderThread, ProviderTurn};
use super::pull_request::PullRequestLink;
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

/// Declares [`EventBody`] from one table of `Variant(Payload) = "type"` rows, so a variant and
/// its wire `type` cannot drift apart.
macro_rules! event_bodies {
    ($( $(#[$meta:meta])* $variant:ident($payload:ty) = $tag:literal, )*) => {
        #[derive(Clone, Debug, PartialEq)]
        pub enum EventBody {
            $( $(#[$meta])* $variant($payload), )*
            /// One of the `thread.*` mutations that carry the full updated thread.
            ThreadChanged(ThreadChange, Box<AppThread>),
            /// A `type` from a newer server. Never produce one.
            Unknown {
                event_type: String,
                payload: Option<Value>,
            },
        }

        impl EventBody {
            pub fn event_type(&self) -> &str {
                match self {
                    $( Self::$variant(_) => $tag, )*
                    Self::ThreadChanged(change, _) => change.event_type(),
                    Self::Unknown { event_type, .. } => event_type,
                }
            }

            fn from_parts(
                event_type: String,
                payload: Option<Value>,
            ) -> Result<Self, serde_json::Error> {
                if let Some(change) = ThreadChange::from_event_type(&event_type) {
                    let payload = payload.unwrap_or(Value::Null);
                    return Ok(Self::ThreadChanged(change, serde_json::from_value(payload)?));
                }
                if !matches!(event_type.as_str(), $( $tag )|*) {
                    return Ok(Self::Unknown { event_type, payload });
                }
                let payload = payload.unwrap_or(Value::Null);
                Ok(match event_type.as_str() {
                    $( $tag => Self::$variant(serde_json::from_value(payload)?), )*
                    _ => unreachable!("checked above"),
                })
            }

            fn payload(&self) -> Result<Option<Value>, serde_json::Error> {
                Ok(Some(match self {
                    $( Self::$variant(payload) => serde_json::to_value(payload)?, )*
                    Self::ThreadChanged(_, thread) => serde_json::to_value(thread)?,
                    Self::Unknown { payload, .. } => return Ok(payload.clone()),
                }))
            }
        }
    };
}

event_bodies! {
    ThreadCreated(Box<AppThread>) = "thread.created",
    /// One link of the thread's `pullRequests`, replacing the one with its key.
    ThreadPullRequestLinkUpdated(Box<PullRequestLink>) = "thread.pull-request-link-updated",
    ThreadVisitRecorded(ThreadVisit) = "thread.visit-recorded",
    RunCreated(Box<Run>) = "run.created",
    RunUpdated(Box<Run>) = "run.updated",
    RunBackgroundWorkCancelled(RunBackgroundWorkCancelled) = "run.background-work-cancelled",
    RunOutputSubmitted(RunOutputSubmitted) = "run.output-submitted",
    RunAttemptCreated(RunAttempt) = "run-attempt.created",
    RunAttemptUpdated(RunAttempt) = "run-attempt.updated",
    NodeUpdated(ExecutionNode) = "node.updated",
    SubagentUpdated(Box<Subagent>) = "subagent.updated",
    ProviderSessionAttached(Box<ProviderSession>) = "provider-session.attached",
    ProviderSessionUpdated(Box<ProviderSession>) = "provider-session.updated",
    ProviderSessionDetached(ProviderSessionDetached) = "provider-session.detached",
    ProviderThreadUpdated(Box<ProviderThread>) = "provider-thread.updated",
    ProviderTurnUpdated(Box<ProviderTurn>) = "provider-turn.updated",
    RuntimeRequestUpdated(RuntimeRequest) = "runtime-request.updated",
    MessageUpdated(Box<ConversationMessage>) = "message.updated",
    TurnItemUpdated(TurnItem) = "turn-item.updated",
    PlanUpdated(PlanArtifact) = "plan.updated",
    CheckpointScopeCreated(CheckpointScope) = "checkpoint-scope.created",
    CheckpointCaptured(Checkpoint) = "checkpoint.captured",
    CheckpointRollbackRequested(CheckpointRollbackRequest) = "checkpoint.rollback-requested",
    ContextHandoffUpdated(Box<ContextHandoff>) = "context-handoff.updated",
    ContextTransferCreated(Box<ContextTransfer>) = "context-transfer.created",
    ContextTransferUpdated(Box<ContextTransfer>) = "context-transfer.updated",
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
