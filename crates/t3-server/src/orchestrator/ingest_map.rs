//! Provider events → domain provider input.
//!
//! An adapter reports facts in its own vocabulary ([`ProviderEvent`]); the domain's `ingest`
//! takes [`ProviderInput`]. This maps one onto the other, adding the ids the orchestrator owns:
//! derived turn item, message and node ids, the run a provider turn belongs to, and the thread.
//! It keeps just enough state to pair a runtime request with its approval item.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use t3_domain::{ProviderInput, TurnOutcome};
use t3_protocol::ids::{
    ProviderDriverKind, ProviderSessionId, RunId, ThreadId, approval_node,
    message_from_provider_item, root_node, turn_item_from_provider_item,
};
use t3_protocol::orchestration::{
    ConversationMessage, ProviderFailure, ProviderFailureClass, ProviderSession,
    ProviderSessionStatus, RuntimeRequest, TurnItem, TurnItemBody,
};
use t3_protocol::time::Timestamp;
use t3_providers::events::{ProviderEvent, TurnItem as ProviderItem, TurnStatus};

#[derive(Default)]
struct PendingRequest {
    request: Option<RuntimeRequest>,
    body: Option<TurnItemBody>,
}

pub(crate) struct EventMapper {
    thread_id: ThreadId,
    driver: ProviderDriverKind,
    provider_session_id: ProviderSessionId,
    /// Provider turn id → the run it executes.
    runs: HashMap<String, RunId>,
    first_seen: HashMap<String, Timestamp>,
    requests: HashMap<String, PendingRequest>,
    opened: HashSet<String>,
    /// The session's record as last reported; updates are applied onto it.
    session: Option<ProviderSession>,
}

impl EventMapper {
    pub fn new(
        thread_id: ThreadId,
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
    ) -> Self {
        EventMapper {
            thread_id,
            driver,
            provider_session_id,
            runs: HashMap::new(),
            first_seen: HashMap::new(),
            requests: HashMap::new(),
            opened: HashSet::new(),
            session: None,
        }
    }

    /// The session's record at open; the provider's own updates are applied onto it.
    pub fn set_session(&mut self, session: ProviderSession) {
        self.session = Some(session);
    }

    /// The record as it stands now, with the status and error a session end carries.
    pub fn ended_session(
        &mut self,
        status: ProviderSessionStatus,
        last_error: Option<String>,
        now: Timestamp,
    ) -> Option<ProviderInput> {
        let session = self.session.as_mut()?;
        session.status = status;
        session.last_error = last_error;
        session.startup_phase = None;
        session.startup_phase_thread_id = None;
        session.updated_at = now;
        Some(ProviderInput::SessionUpdated(Box::new(session.clone())))
    }

    fn session_update(
        &mut self,
        state: t3_providers::events::ProviderSessionState,
        now: Timestamp,
    ) -> Vec<ProviderInput> {
        use t3_providers::events::SessionStatus;
        let Some(session) = self.session.as_mut() else {
            return vec![];
        };
        session.status = match state.status {
            SessionStatus::Starting => ProviderSessionStatus::Starting,
            SessionStatus::Ready => ProviderSessionStatus::Ready,
            SessionStatus::Running => ProviderSessionStatus::Running,
            SessionStatus::Waiting => ProviderSessionStatus::Waiting,
            SessionStatus::Stopped => ProviderSessionStatus::Stopped,
            SessionStatus::Error => ProviderSessionStatus::Error,
        };
        session.cwd = state.cwd;
        if state.model.is_some() {
            session.model = state.model;
        }
        session.startup_phase_thread_id = state
            .startup_phase
            .is_some()
            .then(|| self.thread_id.clone());
        session.startup_phase = state.startup_phase;
        session.last_error = state.last_error;
        session.updated_at = now;
        vec![ProviderInput::SessionUpdated(Box::new(session.clone()))]
    }

    /// Tells the mapper which run a provider turn executes. Must precede the turn's events.
    pub fn register_turn(&mut self, provider_turn_id: &str, run_id: RunId) {
        self.runs.insert(provider_turn_id.to_owned(), run_id);
    }

    /// Whether `provider_turn_id` is a turn of this session that has not reported its end.
    pub fn has_turn(&self, provider_turn_id: &str) -> bool {
        self.runs.contains_key(provider_turn_id)
    }

    /// The runs whose turns have not reported their end.
    pub fn open_runs(&self) -> Vec<RunId> {
        self.runs.values().cloned().collect()
    }

    pub fn map(&mut self, event: ProviderEvent, now: Timestamp) -> Vec<ProviderInput> {
        match event {
            ProviderEvent::TurnItemUpdated { turn_item } => self.item(&turn_item, now),
            ProviderEvent::RuntimeRequestUpdated { runtime_request } => {
                self.request(&runtime_request, now)
            }
            ProviderEvent::TurnTerminal(terminal) => {
                let Some(run_id) = self.runs.remove(&terminal.provider_turn_id) else {
                    return vec![];
                };
                let outcome = match terminal.status {
                    TurnStatus::Completed => TurnOutcome::Completed,
                    TurnStatus::Interrupted => TurnOutcome::Interrupted,
                    TurnStatus::Cancelled => TurnOutcome::Cancelled,
                    TurnStatus::Failed | TurnStatus::Pending | TurnStatus::Running => {
                        TurnOutcome::Failed(
                            terminal
                                .failure
                                .and_then(|f| serde_json::to_value(f).ok())
                                .and_then(|f| serde_json::from_value(f).ok())
                                .unwrap_or_else(|| {
                                    failure("The provider ended the turn without a result.")
                                }),
                        )
                    }
                };
                vec![ProviderInput::TurnCompleted { run_id, outcome }]
            }
            // Already known when the turn was started, owned by the domain, or not stored.
            ProviderEvent::SessionUpdated { session } => self.session_update(session, now),
            ProviderEvent::TurnUpdated { .. }
            | ProviderEvent::SteerUpdated { .. }
            | ProviderEvent::UsageLimitsUpdated { .. } => vec![],
        }
    }

    fn run_of(&self, provider_turn_id: &str) -> Option<RunId> {
        let run = self.runs.get(provider_turn_id).cloned();
        if run.is_none() {
            tracing::debug!(
                provider_turn_id,
                "event for a turn that is not running; dropped"
            );
        }
        run
    }

    fn item(&mut self, item: &ProviderItem, now: Timestamp) -> Vec<ProviderInput> {
        let Some(run_id) = self.run_of(&item.provider_turn_id) else {
            return vec![];
        };
        let Some(wire) = self.wire_item(item, &run_id, now) else {
            return vec![];
        };
        let known = match &wire {
            TurnItem::Known(known) => known,
            TurnItem::Unknown(_) => return vec![],
        };
        match &known.body {
            // The domain owns the user's message and every request's lifecycle.
            TurnItemBody::UserMessage(_) => vec![],
            TurnItemBody::ApprovalRequest(body) => {
                let id = body.request_id.to_string();
                self.pair(&id, None, Some(known.body.clone()), &run_id)
            }
            TurnItemBody::UserInputRequest(body) => {
                let id = body.request_id.to_string();
                self.pair(&id, None, Some(known.body.clone()), &run_id)
            }
            body => {
                let message = match body {
                    TurnItemBody::AssistantMessage(m) => self.assistant_message(
                        known,
                        m.message_id.as_str(),
                        &m.text,
                        m.streaming,
                        now,
                    ),
                    _ => None,
                };
                vec![ProviderInput::ItemUpdated {
                    run_id,
                    item: wire,
                    message,
                }]
            }
        }
    }

    fn assistant_message(
        &self,
        item: &t3_protocol::orchestration::KnownTurnItem,
        message_id: &str,
        text: &str,
        streaming: bool,
        now: Timestamp,
    ) -> Option<ConversationMessage> {
        let created = item.started_at.unwrap_or(now);
        serde_json::from_value(json!({
            "createdBy": "agent",
            "creationSource": "provider",
            "id": message_id,
            "threadId": self.thread_id,
            "runId": item.run_id,
            "nodeId": item.node_id,
            "role": "assistant",
            "text": text,
            "attachments": [],
            "streaming": streaming,
            "createdAt": created,
            "updatedAt": now,
        }))
        .map_err(|error| tracing::warn!(%error, "an assistant message did not decode"))
        .ok()
    }

    fn request(
        &mut self,
        request: &t3_providers::events::RuntimeRequest,
        now: Timestamp,
    ) -> Vec<ProviderInput> {
        use t3_providers::events::RuntimeRequestStatus;
        if request.status != RuntimeRequestStatus::Pending {
            // Resolution and cancellation are the domain's: a response command or the turn's end.
            return vec![];
        }
        let Some(run_id) = self.run_of(&request.provider_turn_id) else {
            return vec![];
        };
        let native = request
            .native_request_ref
            .as_ref()
            .map(|native| json!({"driver": self.driver, "nativeId": native, "strength": "strong"}));
        let wire: Result<RuntimeRequest, _> = serde_json::from_value(json!({
            "id": request.id,
            "nodeId": approval_node(&request.id.as_str().into()),
            "providerTurnId": request.provider_turn_id,
            "nativeRequestRef": native,
            "kind": request.kind,
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": self.provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        }));
        match wire {
            Ok(wire) => self.pair(&request.id, Some(wire), None, &run_id),
            Err(error) => {
                tracing::warn!(%error, "runtime request does not decode; dropped");
                vec![]
            }
        }
    }

    /// A request opens once both its record and its approval item have arrived.
    fn pair(
        &mut self,
        request_id: &str,
        request: Option<RuntimeRequest>,
        body: Option<TurnItemBody>,
        run_id: &RunId,
    ) -> Vec<ProviderInput> {
        if self.opened.contains(request_id) {
            return vec![];
        }
        let entry = self.requests.entry(request_id.to_owned()).or_default();
        if request.is_some() {
            entry.request = request;
        }
        if body.is_some() {
            entry.body = body;
        }
        if entry.request.is_some() && entry.body.is_some() {
            let entry = self.requests.remove(request_id).expect("just inserted");
            self.opened.insert(request_id.to_owned());
            return vec![ProviderInput::RuntimeRequestOpened {
                run_id: run_id.clone(),
                request: entry.request.expect("checked"),
                body: entry.body.expect("checked"),
            }];
        }
        vec![]
    }

    /// The protocol turn item for a provider item, or `None` if it does not decode.
    fn wire_item(
        &mut self,
        item: &ProviderItem,
        run_id: &RunId,
        now: Timestamp,
    ) -> Option<TurnItem> {
        let mut value = serde_json::to_value(item).ok()?;
        let object = value.as_object_mut()?;
        let first = *self.first_seen.entry(item.id.clone()).or_insert(now);
        let derived = |id: &str| turn_item_from_provider_item(&self.driver, id);
        let native = object.remove("nativeItemRef").filter(|n| !n.is_null());
        object.insert("id".into(), json!(derived(&item.id)));
        object.insert("threadId".into(), json!(self.thread_id));
        object.insert("runId".into(), json!(run_id));
        object.insert("nodeId".into(), json!(root_node(run_id)));
        object.insert("providerThreadId".into(), Value::Null);
        object.insert(
            "nativeItemRef".into(),
            native
                .map(|n| json!({"driver": self.driver, "nativeId": n, "strength": "strong"}))
                .unwrap_or(Value::Null),
        );
        let parent = item.parent_item_id.as_deref().map(derived);
        object.insert("parentItemId".into(), json!(parent));
        object.insert("ordinal".into(), json!(0));
        let open = matches!(
            item.status,
            t3_providers::events::ItemStatus::Idle
                | t3_providers::events::ItemStatus::Pending
                | t3_providers::events::ItemStatus::Running
                | t3_providers::events::ItemStatus::Waiting
        );
        object.insert("startedAt".into(), json!(first));
        object.insert(
            "completedAt".into(),
            if open { Value::Null } else { json!(now) },
        );
        object.insert("updatedAt".into(), json!(now));
        match object.get("type").and_then(Value::as_str) {
            Some("assistant_message") => {
                object.insert(
                    "messageId".into(),
                    json!(message_from_provider_item(&self.driver, &item.id)),
                );
            }
            Some("todo_list" | "proposed_plan") => {
                object.insert("planId".into(), json!(format!("plan:{}", item.id)));
            }
            _ => {}
        }
        match serde_json::from_value::<TurnItem>(value) {
            Ok(item) => Some(item),
            Err(error) => {
                tracing::warn!(%error, "provider item does not decode; dropped");
                None
            }
        }
    }
}

pub(crate) fn failure(message: &str) -> ProviderFailure {
    ProviderFailure {
        class: ProviderFailureClass::ProviderError,
        message: message.to_owned(),
        code: None,
        retryable: None,
        reset_at: None,
        verification_url: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3_providers::events::{
        InputIntent, ItemStatus, RequestKind, RuntimeRequestStatus, ThreadDisposition,
        TurnItemKind, TurnStatus, TurnTerminal,
    };
    use t3_providers::events::{RuntimeRequest as ProviderRequest, TurnItem as ProviderTurnItem};

    fn mapper() -> EventMapper {
        let mut mapper = EventMapper::new(
            "thread-1".into(),
            "claudeAgent".into(),
            "provider-session:1".into(),
        );
        mapper.register_turn("turn-1", "run-1".into());
        mapper
    }

    fn now() -> Timestamp {
        "2026-11-29T12:00:00.000Z".parse().unwrap()
    }

    fn item(kind: TurnItemKind, status: ItemStatus) -> ProviderEvent {
        ProviderEvent::TurnItemUpdated {
            turn_item: ProviderTurnItem {
                id: "item-1".into(),
                provider_turn_id: "turn-1".into(),
                native_item_ref: Some("native-1".into()),
                parent_item_id: None,
                status,
                title: None,
                kind,
            },
        }
    }

    #[test]
    fn an_assistant_item_becomes_an_item_and_a_message() {
        let mut mapper = mapper();
        let inputs = mapper.map(
            item(
                TurnItemKind::AssistantMessage {
                    text: "hi".into(),
                    streaming: true,
                },
                ItemStatus::Running,
            ),
            now(),
        );
        let [
            ProviderInput::ItemUpdated {
                run_id,
                item,
                message: Some(message),
            },
        ] = &inputs[..]
        else {
            panic!("{inputs:?}")
        };
        assert_eq!(run_id.as_str(), "run-1");
        let known = item.known().unwrap();
        assert_eq!(
            known.id.as_str(),
            "turn-item:provider:claudeAgent:native-item:item-1"
        );
        assert_eq!(
            known.node_id.as_ref().unwrap().as_str(),
            "node:run:run-1:root"
        );
        assert_eq!(message.text, "hi");
        assert!(message.streaming);
        assert_eq!(
            message.id.as_str(),
            "message:provider:claudeAgent:native-item:item-1"
        );
    }

    #[test]
    fn a_request_opens_once_its_record_and_approval_item_have_both_arrived() {
        let mut mapper = mapper();
        let request = ProviderEvent::RuntimeRequestUpdated {
            runtime_request: ProviderRequest {
                id: "req-1".into(),
                provider_turn_id: "turn-1".into(),
                native_request_ref: Some("cli-1".into()),
                kind: RequestKind::Command,
                status: RuntimeRequestStatus::Pending,
                decision: None,
                answers: None,
            },
        };
        assert!(mapper.map(request, now()).is_empty());
        let inputs = mapper.map(
            item(
                TurnItemKind::ApprovalRequest {
                    request_id: "req-1".into(),
                    request_kind: RequestKind::Command,
                    prompt: Some("ls".into()),
                    reason: None,
                },
                ItemStatus::Waiting,
            ),
            now(),
        );
        assert!(matches!(
            &inputs[..],
            [ProviderInput::RuntimeRequestOpened { request, .. }] if request.id.as_str() == "req-1"
        ));
        // Later updates of the same approval item do not reopen it.
        assert!(
            mapper
                .map(
                    item(
                        TurnItemKind::ApprovalRequest {
                            request_id: "req-1".into(),
                            request_kind: RequestKind::Command,
                            prompt: None,
                            reason: None,
                        },
                        ItemStatus::Completed,
                    ),
                    now()
                )
                .is_empty()
        );
    }

    #[test]
    fn a_terminal_ends_the_run_and_events_of_unknown_turns_are_dropped() {
        let mut mapper = mapper();
        let terminal = |turn: &str, status| {
            ProviderEvent::TurnTerminal(TurnTerminal {
                provider_turn_id: turn.into(),
                native_thread_id: "n".into(),
                status,
                failure: None,
                thread_disposition: ThreadDisposition::Reusable,
                usage: None,
            })
        };
        assert!(
            mapper
                .map(terminal("other", TurnStatus::Completed), now())
                .is_empty()
        );
        let inputs = mapper.map(terminal("turn-1", TurnStatus::Interrupted), now());
        assert!(matches!(
            &inputs[..],
            [ProviderInput::TurnCompleted {
                outcome: TurnOutcome::Interrupted,
                ..
            }]
        ));
        assert!(
            mapper
                .map(terminal("turn-1", TurnStatus::Completed), now())
                .is_empty()
        );
    }

    #[test]
    fn the_providers_user_message_is_not_written_twice() {
        let mut mapper = mapper();
        assert!(
            mapper
                .map(
                    item(
                        TurnItemKind::UserMessage {
                            message_id: "m".into(),
                            input_intent: InputIntent::TurnStart,
                            text: "hello".into(),
                        },
                        ItemStatus::Completed,
                    ),
                    now()
                )
                .is_empty()
        );
    }
}
