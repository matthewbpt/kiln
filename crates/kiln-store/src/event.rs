//! What goes into and comes out of the event log.
//!
//! Threads and projects share one log and one global sequence. Thread events are the protocol's
//! [`DomainEvent`]. Project events have no wire type in `kiln-protocol` yet (upstream mutates
//! projects through a separate RPC), so the store defines them: each carries the whole
//! [`ProjectShell`], keeping a projection write an upsert by id.

use kiln_protocol::ids::{CommandId, EventId, ProjectId};
use kiln_protocol::orchestration::{DomainEvent, ProjectShell, StoredEvent};
use kiln_protocol::time::Timestamp;
use serde::{Deserialize, Serialize};

/// An event to append.
// Events are written and dropped one at a time; boxing would only add noise at call sites.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum NewEvent {
    Thread(DomainEvent),
    Project(ProjectEvent),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectEvent {
    pub id: EventId,
    pub project_id: ProjectId,
    pub occurred_at: Timestamp,
    pub body: ProjectEventBody,
}

/// `project.created`, `project.meta-updated` and `project.deleted`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all_fields = "camelCase")]
pub enum ProjectEventBody {
    #[serde(rename = "project.created")]
    Created(Box<ProjectShell>),
    /// The whole project after the change (the domain resolves upstream's sparse patch).
    #[serde(rename = "project.meta-updated")]
    MetaUpdated(Box<ProjectShell>),
    #[serde(rename = "project.deleted")]
    Deleted { deleted_at: String },
}

impl ProjectEventBody {
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::Created(_) => "project.created",
            Self::MetaUpdated(_) => "project.meta-updated",
            Self::Deleted { .. } => "project.deleted",
        }
    }
}

/// An event as read back: its global sequence and the command that caused it.
#[derive(Clone, Debug, PartialEq)]
pub struct LoggedEvent {
    pub sequence: u64,
    pub command_id: Option<CommandId>,
    pub event: NewEvent,
}

impl LoggedEvent {
    /// The wire form, for thread events.
    pub fn into_stored(self) -> Option<StoredEvent> {
        match self.event {
            NewEvent::Thread(event) => Some(StoredEvent {
                sequence: self.sequence,
                command_id: self.command_id,
                event,
            }),
            NewEvent::Project(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AggregateKind {
    Thread,
    Project,
}

impl AggregateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Project => "project",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "thread" => Some(Self::Thread),
            "project" => Some(Self::Project),
            _ => None,
        }
    }
}
