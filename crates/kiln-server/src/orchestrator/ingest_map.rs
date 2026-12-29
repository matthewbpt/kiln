//! Provider events → domain provider input.
//!
//! An adapter reports facts in its own vocabulary ([`ProviderEvent`]); the domain's `ingest`
//! takes [`ProviderInput`]. This maps one onto the other, adding the ids the orchestrator owns:
//! derived turn item, message and node ids, the run a provider turn belongs to, and the thread.
//! It keeps just enough state to pair a runtime request with its approval item.

use std::collections::{HashMap, HashSet};

use kiln_domain::{
    NativeSubagentThread, ProviderInput, SubagentInput, SubagentReport, TurnOutcome,
};
use kiln_protocol::ids::{
    self as ids, ProviderDriverKind, ProviderSessionId, RunId, ThreadId, approval_node,
    message_from_provider_item, root_node, turn_item_from_provider_item,
};
use kiln_protocol::orchestration::{
    ConversationMessage, ItemStatus, NativeRefStrength, ProviderFailure, ProviderFailureClass,
    ProviderRef, ProviderSession, ProviderSessionStatus, ProviderTurn, ProviderTurnStatus,
    ProviderTurnTokenUsage, ResponseCapability, RuntimeRequest, TurnItem, TurnItemBody,
};
use kiln_protocol::time::Timestamp;
use kiln_providers::events::{
    ProviderEvent, TurnItem as ProviderItem, TurnItemKind as ProviderItemKind, TurnStatus,
};
use serde_json::{Value, json};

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
    /// Every turn's run, ended or not: a background subagent outlives the turn that launched it.
    launched: HashMap<String, RunId>,
    /// Finished turns that failed on a usage limit with no known reset: their reset may still
    /// be reported (`UsageLimitResetKnown`).
    unreset_limits: HashMap<String, RunId>,
    first_seen: HashMap<String, Timestamp>,
    codex_children: HashMap<String, (ThreadId, String)>,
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
            launched: HashMap::new(),
            unreset_limits: HashMap::new(),
            first_seen: HashMap::new(),
            codex_children: HashMap::new(),
            requests: HashMap::new(),
            opened: HashSet::new(),
            session: None,
        }
    }

    /// The session's record at open; the provider's own updates are applied onto it.
    pub fn set_session(&mut self, session: ProviderSession) {
        self.session = Some(session);
    }

    /// The record as it stands now, with this status and error.
    pub fn session_is(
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
        state: kiln_providers::events::ProviderSessionState,
        now: Timestamp,
    ) -> Vec<ProviderInput> {
        use kiln_providers::events::SessionStatus;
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
        self.launched
            .insert(provider_turn_id.to_owned(), run_id.clone());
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

    pub fn map_routed(
        &mut self,
        event: ProviderEvent,
        now: Timestamp,
    ) -> (ThreadId, Vec<ProviderInput>) {
        let target = match &event {
            ProviderEvent::CodexSubagentUpdated { subagent } => subagent
                .parent_native_thread_id
                .as_ref()
                .map(|parent| ids::subagent_thread(&self.driver, parent)),
            ProviderEvent::CodexSubagentItem {
                native_thread_id, ..
            } => self
                .codex_children
                .get(native_thread_id)
                .map(|(parent, _)| parent.clone()),
            _ => None,
        }
        .unwrap_or_else(|| self.thread_id.clone());
        (target, self.map(event, now))
    }

    pub fn map(&mut self, event: ProviderEvent, now: Timestamp) -> Vec<ProviderInput> {
        match event {
            ProviderEvent::TurnItemUpdated { turn_item } => self.item(&turn_item, now, None),
            ProviderEvent::RuntimeRequestUpdated { runtime_request } => {
                self.request(&runtime_request, now, None)
            }
            ProviderEvent::TurnTokenUsageUpdated {
                provider_turn_id,
                usage,
            } => self
                .runs
                .get(&provider_turn_id)
                .map(|run_id| ProviderInput::TurnTokenUsage {
                    run_id: run_id.clone(),
                    usage,
                })
                .into_iter()
                .collect(),
            ProviderEvent::TurnTerminal(terminal) => {
                let Some(run_id) = self.runs.remove(&terminal.provider_turn_id) else {
                    return vec![];
                };
                if let Some(failure) = &terminal.failure
                    && failure.class == kiln_providers::events::FailureClass::UsageLimit
                    && failure.reset_at.is_none()
                {
                    // Only the latest limited turn can still be backfilled.
                    self.unreset_limits.clear();
                    self.unreset_limits
                        .insert(terminal.provider_turn_id.clone(), run_id.clone());
                }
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
                let mut inputs = Vec::new();
                // Where the conversation stands now: what a rollback to this turn resumes at.
                if let Some(native_id) = terminal.native_turn_id {
                    inputs.push(ProviderInput::TurnCursor {
                        run_id: run_id.clone(),
                        native_turn_ref: ProviderRef {
                            driver: self.driver.as_str().into(),
                            native_id: Some(native_id),
                            strength: NativeRefStrength::Weak,
                            fingerprint: None,
                            ordinal: None,
                        },
                    });
                }
                inputs.push(ProviderInput::TurnCompleted { run_id, outcome });
                inputs
            }
            ProviderEvent::UsageLimitResetKnown {
                provider_turn_id,
                reset_at,
            } => match self.unreset_limits.remove(&provider_turn_id) {
                Some(run_id) => vec![ProviderInput::FailureResetKnown { run_id, reset_at }],
                None => vec![],
            },
            // Already known when the turn was started, owned by the domain, or not stored.
            ProviderEvent::SessionUpdated { session } => self.session_update(session, now),
            ProviderEvent::TurnUpdated { turn } => {
                let Some(run_id) = self.runs.get(&turn.id).cloned() else {
                    return vec![];
                };
                let model = turn.model.map(|model| ProviderInput::TurnModel {
                    run_id: run_id.clone(),
                    model,
                });
                let usage = turn.token_usage.map(|usage| ProviderInput::TokenUsage {
                    run_id,
                    usage: wire_token_usage(&usage, now),
                });
                model.into_iter().chain(usage).collect()
            }
            ProviderEvent::BackgroundTasksUpdated { tasks } => {
                let tasks = tasks
                    .iter()
                    .filter_map(|task| {
                        let mut value = serde_json::to_value(task).ok()?;
                        let object = value.as_object_mut()?;
                        object.remove("toolUseId");
                        // `awaited` is written only when true.
                        if !task.awaited {
                            object.remove("awaited");
                        }
                        if let Some(id) = &task.tool_use_id {
                            object.insert("nativeItemId".into(), json!(id));
                            object.insert(
                                "itemId".into(),
                                json!(turn_item_from_provider_item(&self.driver, id)),
                            );
                        }
                        if self.driver.as_str() == "codex"
                            && let Some((_, child)) = task.task_id.rsplit_once(':')
                            && self.codex_children.contains_key(child)
                        {
                            value["childThreadId"] =
                                json!(ids::subagent_thread(&self.driver, child));
                        }
                        serde_json::from_value(value).ok()
                    })
                    .collect();
                vec![ProviderInput::BackgroundTasks { tasks }]
            }
            ProviderEvent::SubagentUpdated { subagent } => {
                let Some(run_id) = self.launched.get(&subagent.provider_turn_id).cloned() else {
                    tracing::debug!(
                        task_id = subagent.task_id,
                        "subagent of an unknown turn; dropped"
                    );
                    return vec![];
                };
                vec![ProviderInput::NativeSubagent(SubagentInput::Updated(
                    SubagentReport {
                        run_id: Some(run_id),
                        native_thread: None,
                        provider_turn_id: Some(subagent.provider_turn_id.as_str().into()),
                        task_id: subagent.task_id,
                        owner_task_id: subagent.owner_task_id,
                        title: subagent.title,
                        prompt: subagent.prompt,
                        model: subagent.model,
                        status: item_status(subagent.status),
                        progress: subagent.progress,
                        result: subagent.result,
                        ordinal: subagent.ordinal,
                    },
                ))]
            }
            ProviderEvent::SubagentItemUpdated { task_id, turn_item } => {
                self.subagent_item(task_id, &turn_item, now)
            }
            ProviderEvent::CodexSubagentUpdated { subagent } => {
                let parent = subagent
                    .parent_native_thread_id
                    .as_ref()
                    .map(|id| ids::subagent_thread(&self.driver, id));
                let (run_id, parent_turn_id) = if parent.is_some() {
                    (
                        None,
                        ids::provider_turn(&self.driver, &subagent.parent_provider_turn_id),
                    )
                } else {
                    let Some(run_id) = self.launched.get(&subagent.parent_provider_turn_id) else {
                        return vec![];
                    };
                    (
                        Some(run_id.clone()),
                        subagent.parent_provider_turn_id.as_str().into(),
                    )
                };
                self.codex_children.insert(
                    subagent.native_thread_id.clone(),
                    (
                        parent.unwrap_or_else(|| self.thread_id.clone()),
                        subagent.native_item_id.clone(),
                    ),
                );
                let turn = subagent.turn.as_ref().map(|turn| {
                    let native = turn.native_turn_id.as_deref().unwrap_or(&turn.id);
                    let status = match turn.status {
                        TurnStatus::Pending => ProviderTurnStatus::Pending,
                        TurnStatus::Running => ProviderTurnStatus::Running,
                        TurnStatus::Completed => ProviderTurnStatus::Completed,
                        TurnStatus::Interrupted => ProviderTurnStatus::Interrupted,
                        TurnStatus::Failed => ProviderTurnStatus::Failed,
                        TurnStatus::Cancelled => ProviderTurnStatus::Cancelled,
                    };
                    ProviderTurn {
                        id: ids::provider_turn(&self.driver, native),
                        provider_thread_id: ids::provider_thread(
                            &self.driver,
                            None,
                            &subagent.native_thread_id,
                        ),
                        node_id: ids::node_from_provider_item(
                            &self.driver,
                            &format!("{native}:thread-root"),
                        ),
                        run_attempt_id: None,
                        native_turn_ref: Some(strong_ref(&self.driver, native)),
                        native_thread_ref: Some(strong_ref(
                            &self.driver,
                            &subagent.native_thread_id,
                        )),
                        ordinal: subagent.turn_ordinal,
                        status,
                        started_at: None,
                        completed_at: None,
                        token_usage: turn
                            .token_usage
                            .as_ref()
                            .map(|usage| wire_token_usage(usage, now)),
                        turn_token_usage: subagent.turn_token_usage.clone(),
                        model: turn.model.clone(),
                        prompt_dropped: None,
                    }
                });
                vec![ProviderInput::NativeSubagent(SubagentInput::Updated(
                    SubagentReport {
                        run_id,
                        native_thread: Some(NativeSubagentThread {
                            id: subagent.native_thread_id,
                            spawn_item_id: subagent.spawn_item_id,
                            effort: subagent.effort,
                            turn,
                            recovering: false,
                        }),
                        provider_turn_id: Some(parent_turn_id),
                        task_id: subagent.native_item_id,
                        owner_task_id: None,
                        title: subagent.title,
                        prompt: subagent.prompt,
                        model: subagent.model,
                        status: item_status(subagent.status),
                        progress: subagent.progress,
                        result: subagent.result,
                        ordinal: subagent.ordinal,
                    },
                ))]
            }
            ProviderEvent::CodexSubagentItem {
                native_thread_id,
                turn_item,
            } => self.codex_subagent_item(&native_thread_id, &turn_item, now),
            ProviderEvent::SubagentRequest {
                parent_item_id,
                provider_turn_id,
                event,
            } => {
                let Some(run_id) = self.launched.get(&provider_turn_id).cloned() else {
                    return vec![];
                };
                let mut inputs = match *event {
                    kiln_providers::events::ChildRequestEvent::Request(mut runtime_request) => {
                        if runtime_request.status
                            == kiln_providers::events::RuntimeRequestStatus::Cancelled
                        {
                            return vec![ProviderInput::RuntimeRequestCancelled {
                                request_id: runtime_request.id.into(),
                            }];
                        }
                        runtime_request.provider_turn_id = provider_turn_id;
                        self.request(&runtime_request, now, Some(run_id))
                    }
                    kiln_providers::events::ChildRequestEvent::Item(mut turn_item) => {
                        turn_item.provider_turn_id = provider_turn_id;
                        self.item(&turn_item, now, Some(run_id))
                    }
                };
                for input in &mut inputs {
                    if let ProviderInput::RuntimeRequestOpened { parent_node_id, .. } = input {
                        *parent_node_id =
                            Some(ids::node_from_provider_item(&self.driver, &parent_item_id));
                    }
                }
                inputs
            }
            // The session pump starts the wake's run itself.
            ProviderEvent::WakeRequested { .. }
            | ProviderEvent::CodexSubagentWake { .. }
            | ProviderEvent::SteerUpdated { .. }
            | ProviderEvent::UsageLimitsUpdated { .. } => vec![],
        }
    }

    /// The run of a turn that has not reported its end.
    pub fn run_of(&self, provider_turn_id: &str) -> Option<RunId> {
        let run = self.runs.get(provider_turn_id).cloned();
        if run.is_none() {
            tracing::debug!(
                provider_turn_id,
                "event for a turn that is not running; dropped"
            );
        }
        run
    }

    fn item(
        &mut self,
        item: &ProviderItem,
        now: Timestamp,
        owner_run: Option<RunId>,
    ) -> Vec<ProviderInput> {
        // The domain owns the user's message (it wrote it when the prompt was dispatched); the
        // adapter's echo carries no author or attachments, so it would not decode anyway.
        if matches!(item.kind, ProviderItemKind::UserMessage { .. }) {
            return vec![];
        }
        let Some(run_id) = owner_run.or_else(|| self.run_of(&item.provider_turn_id)) else {
            return vec![];
        };
        let Some(wire) = self.wire_item(item, Some(&run_id), now) else {
            return vec![];
        };
        let known = match &wire {
            TurnItem::Known(known) => known,
            TurnItem::Unknown(_) => return vec![],
        };
        match &known.body {
            // Skipped above, before decoding.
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

    /// An item of a native subagent's conversation; the core moves it into the child thread.
    fn subagent_item(
        &mut self,
        task_id: String,
        item: &ProviderItem,
        now: Timestamp,
    ) -> Vec<ProviderInput> {
        let Some(run_id) = self.launched.get(&item.provider_turn_id).cloned() else {
            return vec![];
        };
        let Some(TurnItem::Known(known)) = self.wire_item(item, Some(&run_id), now) else {
            return vec![];
        };
        let message = match &known.body {
            TurnItemBody::AssistantMessage(m) => {
                self.assistant_message(&known, m.message_id.as_str(), &m.text, m.streaming, now)
            }
            _ => None,
        };
        vec![ProviderInput::NativeSubagent(SubagentInput::Item {
            task_id,
            item: TurnItem::Known(known),
            message,
        })]
    }

    fn codex_subagent_item(
        &mut self,
        native_thread_id: &str,
        item: &ProviderItem,
        now: Timestamp,
    ) -> Vec<ProviderInput> {
        let Some((_, task_id)) = self.codex_children.get(native_thread_id).cloned() else {
            return vec![];
        };
        let thread_id = ids::subagent_thread(&self.driver, native_thread_id);
        let mut item = item.clone();
        item.provider_turn_id =
            ids::provider_turn(&self.driver, &item.provider_turn_id).to_string();
        let Some(TurnItem::Known(known)) = self.wire_item(&item, None, now) else {
            return vec![];
        };
        let message = match &known.body {
            TurnItemBody::AssistantMessage(body) => self.assistant_message(
                &known,
                body.message_id.as_str(),
                &body.text,
                body.streaming,
                now,
            ),
            TurnItemBody::UserMessage(body) => serde_json::from_value(json!({
                "createdBy": "agent",
                "creationSource": "provider",
                "id": body.message_id,
                "threadId": thread_id,
                "role": "user",
                "text": body.text,
                "attachments": [],
                "streaming": false,
                "createdAt": known.started_at.unwrap_or(now),
                "updatedAt": now,
            }))
            .ok(),
            _ => None,
        };
        vec![ProviderInput::NativeSubagent(SubagentInput::Item {
            task_id,
            item: TurnItem::Known(known),
            message,
        })]
    }

    fn assistant_message(
        &self,
        item: &kiln_protocol::orchestration::KnownTurnItem,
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
        request: &kiln_providers::events::RuntimeRequest,
        now: Timestamp,
        owner_run: Option<RunId>,
    ) -> Vec<ProviderInput> {
        use kiln_providers::events::RuntimeRequestStatus;
        if request.status != RuntimeRequestStatus::Pending {
            // Resolution and cancellation are the domain's: a response command or the turn's end.
            return vec![];
        }
        let Some(run_id) = owner_run.or_else(|| self.run_of(&request.provider_turn_id)) else {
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
            let mut entry = self.requests.remove(request_id).expect("just inserted");
            self.opened.insert(request_id.to_owned());
            let mut request = entry.request.take().expect("checked");
            // Nothing waits for this answer: it travels as a message, not to the session.
            if let Some(TurnItemBody::UserInputRequest(asked)) = &entry.body
                && asked.response_mode.as_deref() == Some("message")
            {
                request.response_capability = ResponseCapability::Message;
            }
            return vec![ProviderInput::RuntimeRequestOpened {
                run_id: run_id.clone(),
                parent_node_id: None,
                request,
                body: entry.body.expect("checked"),
            }];
        }
        vec![]
    }

    /// The protocol turn item for a provider item, or `None` if it does not decode.
    fn wire_item(
        &mut self,
        item: &ProviderItem,
        run_id: Option<&RunId>,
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
        object.insert("nodeId".into(), json!(run_id.map(root_node)));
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
            kiln_providers::events::ItemStatus::Idle
                | kiln_providers::events::ItemStatus::Pending
                | kiln_providers::events::ItemStatus::Running
                | kiln_providers::events::ItemStatus::Waiting
        );
        object.insert("startedAt".into(), json!(first));
        object.insert(
            "completedAt".into(),
            if open { Value::Null } else { json!(now) },
        );
        object.insert("updatedAt".into(), json!(now));
        match object.get("type").and_then(Value::as_str) {
            Some("user_message") if run_id.is_none() => {
                object.insert(
                    "messageId".into(),
                    json!(message_from_provider_item(&self.driver, &item.id)),
                );
                object.insert("createdBy".into(), json!("agent"));
                object.insert("creationSource".into(), json!("provider"));
                object.insert("attachments".into(), json!([]));
            }
            Some("assistant_message") => {
                object.insert(
                    "messageId".into(),
                    json!(message_from_provider_item(&self.driver, &item.id)),
                );
            }
            Some("todo_list" | "proposed_plan") => {
                object.insert("planId".into(), json!(format!("plan:{}", item.id)));
            }
            Some("compaction") => {
                object.insert("driver".into(), json!(self.driver));
            }
            _ => {}
        }
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned();
        match serde_json::from_value::<TurnItem>(value) {
            Ok(wire) => Some(wire),
            Err(error) => {
                tracing::warn!(
                    %error,
                    kind,
                    item_id = %item.id,
                    driver = %self.driver,
                    "provider item does not decode; dropped"
                );
                None
            }
        }
    }
}

fn strong_ref(driver: &ProviderDriverKind, native: &str) -> ProviderRef {
    ProviderRef {
        driver: driver.clone(),
        native_id: Some(native.to_owned()),
        strength: NativeRefStrength::Strong,
        fingerprint: None,
        ordinal: None,
    }
}

fn wire_token_usage(
    usage: &kiln_providers::events::TokenUsage,
    now: Timestamp,
) -> ProviderTurnTokenUsage {
    ProviderTurnTokenUsage {
        used_tokens: usage.used_tokens,
        max_tokens: Some(usage.max_tokens),
        input_tokens: Some(usage.input_tokens),
        cached_input_tokens: Some(usage.cached_input_tokens),
        prompt_cache_ttl_ms: usage.prompt_cache_ttl_ms,
        output_tokens: Some(usage.output_tokens),
        reasoning_output_tokens: Some(usage.reasoning_output_tokens),
        auto_compact_threshold: None,
        prompt_cache_expires_at: None,
        updated_at: now.to_string(),
    }
}

fn item_status(status: kiln_providers::events::ItemStatus) -> ItemStatus {
    use kiln_providers::events::ItemStatus as Provider;
    match status {
        Provider::Idle => ItemStatus::Idle,
        Provider::Pending => ItemStatus::Pending,
        Provider::Running => ItemStatus::Running,
        Provider::Waiting => ItemStatus::Waiting,
        Provider::Completed => ItemStatus::Completed,
        Provider::Failed => ItemStatus::Failed,
        Provider::Cancelled => ItemStatus::Cancelled,
        Provider::Interrupted => ItemStatus::Interrupted,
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
    use kiln_providers::events::{
        InputIntent, ItemStatus, RequestKind, RuntimeRequestStatus, ThreadDisposition,
        TurnItemKind, TurnStatus, TurnTerminal,
    };
    use kiln_providers::events::{RuntimeRequest as ProviderRequest, TurnItem as ProviderTurnItem};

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
                    delivery: None,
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
    fn a_compaction_item_is_t3s_compaction_with_its_driver_and_token_counts() {
        let mut mapper = mapper();
        let mut compaction = item(
            TurnItemKind::Compaction {
                before_token_count: Some(39_299),
                after_token_count: Some(10_686),
            },
            ItemStatus::Completed,
        );
        if let ProviderEvent::TurnItemUpdated { turn_item } = &mut compaction {
            turn_item.title = Some("Context compacted".into());
        }
        let inputs = mapper.map(compaction, now());
        let [ProviderInput::ItemUpdated { item, .. }] = &inputs[..] else {
            panic!("{inputs:?}")
        };
        let wire = serde_json::to_value(item).unwrap();
        assert_eq!(wire["type"], "compaction");
        assert_eq!(wire["driver"], "claudeAgent");
        assert_eq!(wire["title"], "Context compacted");
        assert_eq!(wire["beforeTokenCount"], 39_299);
        assert_eq!(wire["afterTokenCount"], 10_686);
        assert_eq!(wire["status"], "completed");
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
                private: None,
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
                    app_name: None,
                    options: None,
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
                            app_name: None,
                            options: None,
                        },
                        ItemStatus::Completed,
                    ),
                    now()
                )
                .is_empty()
        );
    }

    #[test]
    fn a_turn_update_with_a_context_measurement_becomes_token_usage_stamped_now() {
        use kiln_providers::events::{ProviderTurn, TokenUsage};
        let update = |turn: &str, token_usage| ProviderEvent::TurnUpdated {
            turn: ProviderTurn {
                id: turn.into(),
                native_thread_id: "n".into(),
                native_turn_id: None,
                status: TurnStatus::Running,
                model: None,
                token_usage,
            },
        };
        let usage = TokenUsage {
            used_tokens: 12_000,
            max_tokens: Some(200_000),
            input_tokens: 11_900,
            cached_input_tokens: 9000,
            output_tokens: 100,
            reasoning_output_tokens: 0,
            prompt_cache_ttl_ms: Some(3_600_000),
        };
        let mut mapper = mapper();
        // A plain status update and an unknown turn's measurement change nothing.
        assert!(mapper.map(update("turn-1", None), now()).is_empty());
        assert!(
            mapper
                .map(update("other", Some(usage.clone())), now())
                .is_empty()
        );
        let inputs = mapper.map(update("turn-1", Some(usage)), now());
        let [ProviderInput::TokenUsage { run_id, usage }] = &inputs[..] else {
            panic!("{inputs:?}")
        };
        assert_eq!(run_id.as_str(), "run-1");
        assert_eq!(
            serde_json::to_value(usage).unwrap(),
            serde_json::json!({
                "usedTokens": 12_000, "maxTokens": 200_000, "inputTokens": 11_900,
                "cachedInputTokens": 9000, "outputTokens": 100, "reasoningOutputTokens": 0,
                "promptCacheTtlMs": 3_600_000, "updatedAt": "2026-11-29T12:00:00.000Z"
            })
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
                native_turn_id: None,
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
    fn a_reset_reported_after_a_limited_terminal_reaches_its_run_once() {
        use kiln_providers::events::{FailureClass, ProviderFailure};
        let mut mapper = mapper();
        let terminal = |reset_at: Option<&str>| {
            ProviderEvent::TurnTerminal(TurnTerminal {
                provider_turn_id: "turn-1".into(),
                native_thread_id: "n".into(),
                status: TurnStatus::Failed,
                failure: Some(ProviderFailure {
                    class: FailureClass::UsageLimit,
                    message: "You've hit your usage limit.".into(),
                    code: Some("usageLimitExceeded".into()),
                    retryable: None,
                    reset_at: reset_at.map(String::from),
                }),
                thread_disposition: ThreadDisposition::Reusable,
                usage: None,
                native_turn_id: None,
            })
        };
        let reset = || ProviderEvent::UsageLimitResetKnown {
            provider_turn_id: "turn-1".into(),
            reset_at: "2033-05-18T03:33:20.000Z".into(),
        };
        mapper.map(terminal(None), now());
        let inputs = mapper.map(reset(), now());
        let [ProviderInput::FailureResetKnown { run_id, reset_at }] = &inputs[..] else {
            panic!("{inputs:?}");
        };
        assert_eq!(run_id.as_str(), "run-1");
        assert_eq!(reset_at, "2033-05-18T03:33:20.000Z");
        assert!(mapper.map(reset(), now()).is_empty());

        // A limit that already carries its reset has nothing to backfill.
        let mut mapper = self::mapper();
        mapper.map(terminal(Some("2033-05-18T03:33:20.000Z")), now());
        assert!(mapper.map(reset(), now()).is_empty());
    }

    /// Every kind an adapter can emit, in its usual statuses. Each must decode into a wire item
    /// (the user's message aside: the domain owns it, and the mapper skips it undecoded).
    fn every_kind() -> Vec<TurnItemKind> {
        use kiln_providers::events::{
            FailureClass, FileChangeEntry, PlanStep, PlanStepStatus, ProviderFailure,
            UserInputOption, UserInputQuestion,
        };
        vec![
            TurnItemKind::AssistantMessage {
                text: "hi".into(),
                streaming: false,
                delivery: None,
            },
            TurnItemKind::SystemNotice {
                message: "plain".into(),
                mcp_sign_in: None,
            },
            TurnItemKind::SystemNotice {
                message: "sign in".into(),
                mcp_sign_in: Some(kiln_providers::events::McpSignInNotice {
                    server: "linear".into(),
                }),
            },
            TurnItemKind::Reasoning {
                text: "hmm".into(),
                streaming: false,
            },
            TurnItemKind::ProposedPlan {
                markdown: "# plan".into(),
                streaming: false,
            },
            TurnItemKind::TodoList {
                steps: vec![PlanStep {
                    id: "1".into(),
                    text: "do".into(),
                    status: PlanStepStatus::Running,
                }],
            },
            TurnItemKind::CommandExecution {
                input: "ls".into(),
                output: Some("a".into()),
                exit_code: Some(0),
            },
            TurnItemKind::CommandExecution {
                input: "ls".into(),
                output: None,
                exit_code: None,
            },
            TurnItemKind::FileChange {
                file_name: "a.rs".into(),
                old_str: Some("a".into()),
                new_str: Some("b".into()),
                diff_str: Some("@@".into()),
                changes: vec![FileChangeEntry {
                    operation: "update".into(),
                    path: "a.rs".into(),
                    old_path: None,
                }],
            },
            TurnItemKind::FileChange {
                file_name: "a.rs".into(),
                old_str: None,
                new_str: None,
                diff_str: None,
                changes: vec![],
            },
            TurnItemKind::WebSearch { patterns: None },
            TurnItemKind::WebSearch {
                patterns: Some(vec!["rust".into()]),
            },
            TurnItemKind::DynamicTool {
                tool_name: "Read".into(),
                input: json!({"file_path": "a"}),
                output: Some(json!("text")),
            },
            TurnItemKind::DynamicTool {
                tool_name: "Read".into(),
                input: json!({}),
                output: None,
            },
            TurnItemKind::ApprovalRequest {
                request_id: "req".into(),
                request_kind: RequestKind::Command,
                prompt: None,
                reason: Some("why".into()),
                app_name: None,
                options: None,
            },
            TurnItemKind::ApprovalRequest {
                request_id: "req".into(),
                request_kind: RequestKind::FileRead,
                prompt: None,
                reason: None,
                app_name: None,
                options: None,
            },
            TurnItemKind::ApprovalRequest {
                request_id: "req".into(),
                request_kind: RequestKind::FileChange,
                prompt: None,
                reason: None,
                app_name: None,
                options: None,
            },
            TurnItemKind::ApprovalRequest {
                request_id: "req".into(),
                request_kind: RequestKind::McpElicitation,
                prompt: None,
                reason: None,
                app_name: None,
                options: None,
            },
            TurnItemKind::ApprovalRequest {
                request_id: "req".into(),
                request_kind: RequestKind::Permission,
                prompt: None,
                reason: None,
                app_name: None,
                options: None,
            },
            TurnItemKind::UserInputRequest {
                request_id: "req".into(),
                questions: vec![UserInputQuestion {
                    id: "q".into(),
                    header: "h".into(),
                    question: "?".into(),
                    options: vec![UserInputOption {
                        label: "a".into(),
                        description: "d".into(),
                        value: None,
                        preview: None,
                    }],
                    multi_select: false,
                    allow_custom_answer: Some(true),
                    required: None,
                }],
                response_mode: None,
            },
            TurnItemKind::Error {
                failure: ProviderFailure {
                    class: FailureClass::ProviderError,
                    message: "boom".into(),
                    code: None,
                    retryable: None,
                    reset_at: None,
                },
            },
        ]
    }

    #[test]
    fn every_item_kind_an_adapter_emits_decodes() {
        for kind in every_kind() {
            for status in [
                ItemStatus::Idle,
                ItemStatus::Pending,
                ItemStatus::Running,
                ItemStatus::Waiting,
                ItemStatus::Completed,
                ItemStatus::Failed,
                ItemStatus::Cancelled,
                ItemStatus::Interrupted,
            ] {
                let mut mapper = mapper();
                let wire = mapper.wire_item(
                    &match item(kind.clone(), status) {
                        ProviderEvent::TurnItemUpdated { turn_item } => turn_item,
                        _ => unreachable!(),
                    },
                    Some(&"run-1".into()),
                    now(),
                );
                assert!(wire.is_some(), "{kind:?} / {status:?} did not decode");
            }
        }
    }

    #[test]
    fn a_question_asked_by_message_opens_without_a_live_session() {
        let mut mapper = mapper();
        let request = ProviderEvent::RuntimeRequestUpdated {
            runtime_request: ProviderRequest {
                id: "async:q".into(),
                provider_turn_id: "turn-1".into(),
                native_request_ref: Some("async:q".into()),
                kind: RequestKind::UserInput,
                status: RuntimeRequestStatus::Pending,
                decision: None,
                answers: None,
                private: None,
            },
        };
        assert!(mapper.map(request, now()).is_empty());
        let asked = item(
            TurnItemKind::UserInputRequest {
                request_id: "async:q".into(),
                questions: vec![],
                response_mode: Some("message".into()),
            },
            ItemStatus::Waiting,
        );
        let inputs = mapper.map(asked, now());
        let [ProviderInput::RuntimeRequestOpened { request, .. }] = &inputs[..] else {
            panic!("{inputs:?}");
        };
        assert!(matches!(
            request.response_capability,
            kiln_protocol::orchestration::ResponseCapability::Message
        ));
    }

    #[test]
    fn every_request_kind_an_adapter_emits_opens() {
        use kiln_providers::events::{UserInputOption, UserInputQuestion};
        for kind in [
            RequestKind::Command,
            RequestKind::FileRead,
            RequestKind::FileChange,
            RequestKind::McpElicitation,
            RequestKind::Permission,
            RequestKind::UserInput,
        ] {
            let mut mapper = mapper();
            let request = ProviderEvent::RuntimeRequestUpdated {
                runtime_request: ProviderRequest {
                    id: "req-1".into(),
                    provider_turn_id: "turn-1".into(),
                    native_request_ref: Some("cli-1".into()),
                    kind,
                    status: RuntimeRequestStatus::Pending,
                    decision: None,
                    answers: None,
                    private: None,
                },
            };
            assert!(mapper.map(request, now()).is_empty());
            let body = if kind == RequestKind::UserInput {
                TurnItemKind::UserInputRequest {
                    request_id: "req-1".into(),
                    questions: vec![UserInputQuestion {
                        id: "q".into(),
                        header: "h".into(),
                        question: "?".into(),
                        options: vec![UserInputOption {
                            label: "a".into(),
                            description: "d".into(),
                            value: None,
                            preview: None,
                        }],
                        multi_select: false,
                        allow_custom_answer: None,
                        required: None,
                    }],
                    response_mode: None,
                }
            } else {
                TurnItemKind::ApprovalRequest {
                    request_id: "req-1".into(),
                    request_kind: kind,
                    prompt: None,
                    reason: None,
                    app_name: None,
                    options: None,
                }
            };
            let inputs = mapper.map(item(body, ItemStatus::Waiting), now());
            assert!(
                matches!(&inputs[..], [ProviderInput::RuntimeRequestOpened { .. }]),
                "{kind:?}: {inputs:?}"
            );
        }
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

    /// Opt-in: a real Claude session (haiku) that reads, writes, runs a command and keeps a todo
    /// list, every item of it mapped. A drop here is a decode bug between adapter and protocol.
    ///
    /// `cargo test -p kiln-server --lib live_claude -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "spawns the real claude CLI and makes a model call"]
    async fn live_claude_items_all_decode() {
        use kiln_providers::claude::ClaudeDriver;
        use kiln_providers::models::ModelSelection;
        use kiln_providers::provider::{
            InstanceConfig, InteractionMode, NativeThread, OpenSessionInput, ProviderDriver,
            RuntimeMode, RuntimePolicy, TurnInput, TurnMessage,
        };

        let cwd = std::env::temp_dir().join(format!("kiln-ingest-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let instance = ClaudeDriver
            .create(InstanceConfig {
                instance_id: "claude-live".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let (session, mut events) = instance
            .adapter()
            .open_session(OpenSessionInput {
                thread_id: "thread-1".into(),
                cwd: cwd.clone(),
                model_selection: ModelSelection::new("haiku"),
                runtime_policy: RuntimePolicy {
                    runtime_mode: RuntimeMode::FullAccess,
                    interaction_mode: InteractionMode::Default,
                },
                native_thread: NativeThread::start_new(),
                mcp: None,
                additional_directories: vec![],
                append_system_prompt: None,
                title: None,
                resume_session_at: None,
            })
            .await
            .unwrap();
        let mut mapper = mapper();
        let prompt = "Do these in order, tersely: 1) use TodoWrite to plan two steps; \
            2) use Write to create hello.txt containing 'hi'; 3) use Read to read it; \
            4) use Edit to change 'hi' to 'bye'; 5) use Bash to run `cat hello.txt`; \
            6) use WebSearch for 'rust language'. Then answer in one word.";
        session
            .start_turn(TurnInput {
                provider_turn_id: "turn-1".into(),
                message: TurnMessage {
                    message_id: "msg-1".into(),
                    text: prompt.into(),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let mut dropped = vec![];
        let mut kinds = std::collections::BTreeSet::new();
        let finished = tokio::time::timeout(std::time::Duration::from_secs(240), async {
            while let Some(event) = events.recv().await {
                if let ProviderEvent::TurnItemUpdated { turn_item } = &event {
                    let kind = serde_json::to_value(&turn_item.kind).unwrap()["type"].clone();
                    kinds.insert(kind.to_string());
                    if !matches!(turn_item.kind, TurnItemKind::UserMessage { .. })
                        && mapper
                            .wire_item(turn_item, Some(&"run-1".into()), now())
                            .is_none()
                    {
                        dropped.push(format!("{turn_item:?}"));
                    }
                }
                let done = matches!(event, ProviderEvent::TurnTerminal(_));
                mapper.map(event, now());
                if done {
                    break;
                }
            }
        })
        .await;
        session.close().await;
        let _ = std::fs::remove_dir_all(&cwd);
        println!("item kinds seen: {kinds:?}");
        assert!(finished.is_ok(), "turn did not finish");
        assert!(dropped.is_empty(), "items that do not decode: {dropped:#?}");
    }
}
