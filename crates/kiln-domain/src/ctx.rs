//! The working state of one decision: a copy of the projection that every emitted event is
//! applied to, so later steps of the same command see the earlier ones
//! (`getProjectionWithPendingEvents` upstream).

use kiln_protocol::ids::{
    CommandId, EventId, NodeId, ProviderDriverKind, ProviderInstanceId, RunId, encode_part,
};
use kiln_protocol::orchestration::{
    AppThread, DomainEvent, EventBody, Run, ThreadChange, ThreadProjection,
};
use kiln_protocol::time::Timestamp;

use crate::effect::{Effect, PendingEffect};
use crate::ids::IdSource;
use crate::projection::apply;
use crate::{CancelUnsettled, Caps, Plan};

/// Who caused the events: a command, or a provider adapter (no command, no receipt).
#[derive(Clone, Debug)]
pub(crate) enum Origin {
    Command(CommandId),
    Provider,
}

/// The envelope fields an event carries beside its payload.
#[derive(Clone, Debug, Default)]
pub(crate) struct Meta {
    pub run_id: Option<RunId>,
    pub node_id: Option<NodeId>,
    pub driver: Option<ProviderDriverKind>,
    pub provider_instance_id: Option<ProviderInstanceId>,
}

impl Meta {
    pub fn thread(thread: &AppThread) -> Self {
        Self {
            provider_instance_id: Some(thread.provider_instance_id.clone()),
            ..Self::default()
        }
    }

    pub fn run(run: &Run) -> Self {
        Self {
            run_id: Some(run.id.clone()),
            node_id: run.root_node_id.clone(),
            provider_instance_id: Some(run.provider_instance_id.clone()),
            ..Self::default()
        }
    }

    pub fn node(mut self, node_id: NodeId) -> Self {
        self.node_id = Some(node_id);
        self
    }

    pub fn driver(mut self, driver: ProviderDriverKind) -> Self {
        self.driver = Some(driver);
        self
    }
}

pub(crate) struct Ctx<'a> {
    pub projection: ThreadProjection,
    pub caps: &'a Caps,
    pub now: Timestamp,
    origin: Origin,
    ids: &'a mut dyn IdSource,
    events: Vec<DomainEvent>,
    effects: Vec<PendingEffect>,
    cancel_unsettled: Option<CancelUnsettled>,
}

impl<'a> Ctx<'a> {
    pub fn new(
        projection: ThreadProjection,
        caps: &'a Caps,
        now: Timestamp,
        origin: Origin,
        ids: &'a mut dyn IdSource,
    ) -> Self {
        Self {
            projection,
            caps,
            now,
            origin,
            ids,
            events: vec![],
            effects: vec![],
            cancel_unsettled: None,
        }
    }

    pub fn ids_mut(&mut self) -> &mut dyn IdSource {
        &mut *self.ids
    }

    pub fn command_id(&self) -> Option<&CommandId> {
        match &self.origin {
            Origin::Command(id) => Some(id),
            Origin::Provider => None,
        }
    }

    fn event_id(&mut self) -> EventId {
        let thread = encode_part(self.projection.thread.id.as_str());
        let uuid = self.ids.uuid();
        EventId::new(match &self.origin {
            Origin::Command(command) => format!(
                "event:thread:{thread}:command:{}:{uuid}",
                encode_part(command.as_str())
            ),
            Origin::Provider => format!("event:thread:{thread}:provider:{uuid}"),
        })
    }

    pub fn emit(&mut self, meta: Meta, body: EventBody) {
        let event = DomainEvent {
            id: self.event_id(),
            thread_id: self.projection.thread.id.clone(),
            run_id: meta.run_id,
            node_id: meta.node_id,
            driver: meta.driver,
            provider_instance_id: meta.provider_instance_id,
            raw_event_id: None,
            occurred_at: self.now,
            body,
        };
        apply(&mut self.projection, &event);
        self.events.push(event);
    }

    /// Emits a `thread.*` mutation: the closure edits a copy of the thread and the whole
    /// updated thread is the payload.
    pub fn mutate_thread(&mut self, change: ThreadChange, edit: impl FnOnce(&mut AppThread)) {
        let mut thread = self.projection.thread.clone();
        edit(&mut thread);
        let meta = Meta::thread(&thread);
        self.emit(meta, EventBody::ThreadChanged(change, Box::new(thread)));
    }

    /// Re-emits a run with one change, as upstream does for every run transition.
    pub fn update_run(&mut self, run: Run) {
        let meta = Meta::run(&run);
        self.emit(meta, EventBody::RunUpdated(Box::new(run)));
    }

    pub fn enqueue(&mut self, id: String, request: Effect) {
        self.enqueue_as(self.command_id().cloned(), id, request);
    }

    pub fn enqueue_as(&mut self, command_id: Option<CommandId>, id: String, request: Effect) {
        self.effects.push(PendingEffect {
            id,
            command_id,
            thread_id: self.projection.thread.id.clone(),
            request,
        });
    }

    /// Drops effects asked for so far that turn out not to be needed.
    pub fn retain_effects(&mut self, keep: impl Fn(&Effect) -> bool) {
        self.effects.retain(|effect| keep(&effect.request));
    }

    pub fn cancel_unsettled(&mut self, effect_types: Vec<&'static str>, reason: String) {
        self.cancel_unsettled = Some(CancelUnsettled {
            effect_types,
            reason,
        });
    }

    /// Hands over the events emitted so far; the projection keeps them applied. For decisions
    /// that interleave the events of several threads in one plan.
    pub fn take_events(&mut self) -> Vec<DomainEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn finish(self) -> Plan {
        Plan {
            events: self.events,
            effects: self.effects,
            cancel_unsettled: self.cancel_unsettled,
        }
    }
}

pub(crate) fn minus_millis(at: Timestamp, millis: i64) -> Timestamp {
    Timestamp::new(at.as_datetime() - chrono::Duration::milliseconds(millis))
}
