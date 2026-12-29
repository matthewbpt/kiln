//! `orchestration.subscribeThread`: the thread projection and the items of its stream.

use std::sync::Arc;

use serde::de::value::{MapAccessDeserializer, MapDeserializer};
use serde::de::{Error as _, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::event::DomainEvent;
use super::provider::{ProviderSession, ProviderThread, ProviderTurn};
use super::records::{
    Checkpoint, CheckpointScope, ContextHandoff, ContextTransfer, ConversationMessage,
    PlanArtifact, RuntimeRequest, Subagent,
};
use super::run::{ExecutionNode, Run, RunAttempt};
use super::thread::AppThread;
use super::turn_item::TurnItem;
use crate::ids::{ThreadId, TurnItemId};
use crate::serde_util::double_option;
use crate::time::Timestamp;

/// Everything about one thread. Clients keep it current by applying stream events as upserts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadProjection {
    pub thread: AppThread,
    pub runs: Vec<Run>,
    pub attempts: Vec<RunAttempt>,
    pub nodes: Vec<ExecutionNode>,
    pub subagents: Vec<Subagent>,
    pub provider_sessions: Vec<ProviderSession>,
    pub provider_threads: Vec<ProviderThread>,
    pub provider_turns: Vec<ProviderTurn>,
    pub runtime_requests: Vec<RuntimeRequest>,
    pub messages: Arc<Vec<ConversationMessage>>,
    pub plans: Vec<PlanArtifact>,
    // Share timeline storage across decision and client snapshots.
    pub turn_items: Arc<Vec<TurnItem>>,
    pub checkpoint_scopes: Vec<CheckpointScope>,
    pub checkpoints: Vec<Checkpoint>,
    pub context_handoffs: Vec<ContextHandoff>,
    pub context_transfers: Vec<ContextTransfer>,
    /// The timeline, including rows a fork inherited from its source thread.
    pub visible_turn_items: Arc<Vec<ProjectedTurnItem>>,
    pub updated_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedTurnItem {
    pub position: u64,
    pub visibility: TurnItemVisibility,
    pub source_thread_id: ThreadId,
    pub source_item_id: TurnItemId,
    pub item: TurnItem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnItemVisibility {
    Local,
    Inherited,
    Synthetic,
}

// Stream items are encoded or decoded one at a time and dropped; their size does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadStreamItem {
    /// Sent once after the snapshot or replay, when `requestCompletionMarker` was set.
    Synchronized,
    Snapshot(Box<ThreadSnapshot>),
    /// A committed event; its `type` may be one this build does not know
    /// ([`super::EventBody::Unknown`]). Clients drop duplicate sequences.
    Event {
        sequence: u64,
        event: DomainEvent,
    },
}

/// As derived, except that an item starting with its `kind`, as servers write it, is not held in
/// memory to look for the kind. A snapshot can be tens of megabytes.
impl<'de> Deserialize<'de> for ThreadStreamItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Event {
            sequence: u64,
            event: DomainEvent,
        }
        struct ItemVisitor;
        impl<'de> Visitor<'de> for ItemVisitor {
            type Value = ThreadStreamItem;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a thread stream item")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let first: Option<String> = map.next_key()?;
                if first.as_deref() != Some("kind") {
                    let mut rest = Vec::new();
                    if let Some(key) = first {
                        rest.push((key, map.next_value::<Value>()?));
                    }
                    while let Some(entry) = map.next_entry()? {
                        rest.push(entry);
                    }
                    let kind = rest.iter().position(|(key, _)| key == "kind");
                    rest.swap(0, kind.ok_or_else(|| A::Error::missing_field("kind"))?);
                    return ThreadStreamItem::deserialize(
                        MapDeserializer::<_, serde_json::Error>::new(rest.into_iter()),
                    )
                    .map_err(A::Error::custom);
                }
                let kind: String = map.next_value()?;
                let fields = MapAccessDeserializer::new(map);
                match kind.as_str() {
                    "synchronized" => {
                        IgnoredAny::deserialize(fields).map(|_| ThreadStreamItem::Synchronized)
                    }
                    "snapshot" => Box::deserialize(fields).map(ThreadStreamItem::Snapshot),
                    "event" => Event::deserialize(fields).map(|Event { sequence, event }| {
                        ThreadStreamItem::Event { sequence, event }
                    }),
                    other => Err(A::Error::unknown_variant(
                        other,
                        &["synchronized", "snapshot", "event"],
                    )),
                }
            }
        }
        deserializer.deserialize_map(ItemVisitor)
    }
}

/// A full projection, or with the bounded-snapshot opt-in a window of recent turns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSnapshot {
    pub snapshot_sequence: u64,
    pub projection: ThreadProjection,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub history_cursor: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_more_history: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub latest_local_turn_ordinal: Option<Option<u64>>,
    /// Always `true` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_items_omit_local_visible: Option<bool>,
    /// Always `true` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_table: Option<bool>,
}

/// Input of `orchestration.subscribeThread`. The `accept*` flags opt into wire compressions;
/// a server that ignores them stays compatible.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeThreadInput {
    pub thread_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_completion_marker: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_bounded_snapshot: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_deferred_work: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_compact_turn_items: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_deduped_bodies: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_compact_ids: Option<bool>,
}

/// Output of `orchestration.dispatchCommand`: the sequence of the command's last event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DispatchCommandResult {
    pub sequence: u64,
}
