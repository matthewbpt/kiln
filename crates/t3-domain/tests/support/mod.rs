//! Given-when-then harness: state is built by applying events, a command is decided, and the
//! emitted events, effects and rejection are asserted.

#![allow(dead_code)]

use serde_json::{Value, json};
use t3_domain::{
    Caps, Effect, PendingEffect, Plan, ProviderInput, Rejection, SequentialIds, TurnCaps, apply,
    decide, empty_projection, ingest, thread_shell,
};
use t3_protocol::ids::{ProviderDriverKind, ProviderSessionId};
use t3_protocol::orchestration::{
    Command, DomainEvent, EventBody, KnownTurnItem, Run, RunStatus, ThreadProjection, ThreadShell,
    TurnItemBody,
};
use t3_protocol::time::Timestamp;

pub const THREAD: &str = "thread-1";

pub fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../t3-protocol/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")))
        .expect("fixture is json")
}

/// The first command of `kind` in `fixtures/commands.json`, with `patch` merged over it.
pub fn fixture_command(kind: &str, patch: Value) -> Value {
    let all = fixture("commands.json");
    let mut command = all
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command["type"] == kind)
        .unwrap_or_else(|| panic!("no {kind} fixture"))
        .clone();
    merge(&mut command, patch);
    command
}

fn merge(into: &mut Value, patch: Value) {
    match (into, patch) {
        (Value::Object(into), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    into.remove(&key);
                } else {
                    into.insert(key, value);
                }
            }
        }
        (into, patch) => *into = patch,
    }
}

pub fn caps(turns: TurnCaps) -> Caps {
    Caps {
        driver: ProviderDriverKind::from("codex"),
        provider_session_id: ProviderSessionId::from("provider-session:codex:thread-1"),
        turns,
    }
}

/// A provider that steers, queues and interrupts natively.
pub fn steering_caps() -> TurnCaps {
    TurnCaps {
        supports_active_steering: true,
        supports_queued_messages: true,
        supports_steering_by_interrupt_restart: false,
        supports_interrupt: true,
    }
}

/// A provider that cannot steer: messages sent mid-turn wait for the next one.
pub fn queue_only_caps() -> TurnCaps {
    TurnCaps {
        supports_active_steering: false,
        supports_queued_messages: true,
        supports_steering_by_interrupt_restart: false,
        supports_interrupt: true,
    }
}

pub struct Harness {
    pub projection: Option<ThreadProjection>,
    pub caps: Caps,
    pub ids: SequentialIds,
    pub clock_ms: i64,
    pub effects: Vec<PendingEffect>,
    pub events: Vec<DomainEvent>,
}

impl Harness {
    pub fn new() -> Self {
        Self::with_caps(steering_caps())
    }

    pub fn with_caps(turns: TurnCaps) -> Self {
        Self {
            projection: None,
            caps: caps(turns),
            ids: SequentialIds::new(),
            // 2026-11-27T21:42:04.755Z, the instant of the real run in the stored events.
            clock_ms: 1_795_815_724_755,
            effects: vec![],
            events: vec![],
        }
    }

    /// A harness whose thread was created with the `thread.create` fixture command.
    pub fn with_thread() -> Self {
        Self::with_thread_and_caps(steering_caps())
    }

    pub fn with_thread_and_caps(turns: TurnCaps) -> Self {
        let mut harness = Self::with_caps(turns);
        harness
            .dispatch(fixture_command("thread.create", json!({})))
            .expect("thread.create");
        harness
    }

    pub fn now(&self) -> Timestamp {
        Timestamp::new(chrono::DateTime::from_timestamp_millis(self.clock_ms).unwrap())
    }

    /// Moves the clock forward and returns the new time.
    pub fn tick(&mut self, ms: i64) -> Timestamp {
        self.clock_ms += ms;
        self.now()
    }

    pub fn projection(&self) -> &ThreadProjection {
        self.projection.as_ref().expect("thread exists")
    }

    pub fn shell(&self) -> ThreadShell {
        thread_shell(self.projection())
    }

    fn commit(&mut self, plan: &Plan) {
        for event in &plan.events {
            if let EventBody::ThreadCreated(thread) = &event.body {
                self.projection = Some(empty_projection((**thread).clone(), event.occurred_at));
            }
            apply(self.projection.as_mut().expect("created first"), event);
        }
        self.events.extend(plan.events.iter().cloned());
        self.effects.extend(plan.effects.iter().cloned());
    }

    /// Decides a command (one second after the previous call) and commits what it emits.
    pub fn dispatch(&mut self, command: Value) -> Result<Plan, Rejection> {
        let command: Command = serde_json::from_value(command).expect("command decodes");
        self.tick(1000);
        let plan = decide(
            &command,
            self.projection.as_ref(),
            &self.caps,
            self.now(),
            &mut self.ids,
        )?;
        self.commit(&plan);
        Ok(plan)
    }

    pub fn ingest(&mut self, input: ProviderInput) -> Result<Plan, Rejection> {
        self.tick(1000);
        let plan = ingest(
            &input,
            self.projection.as_ref().expect("thread exists"),
            &self.caps,
            self.now(),
            &mut self.ids,
        )?;
        self.commit(&plan);
        Ok(plan)
    }

    pub fn run(&self, ordinal: u64) -> &Run {
        self.projection()
            .runs
            .iter()
            .find(|run| run.ordinal == ordinal)
            .unwrap_or_else(|| panic!("no run with ordinal {ordinal}"))
    }

    pub fn run_status(&self, ordinal: u64) -> RunStatus {
        self.run(ordinal).status
    }

    pub fn turn_items(&self) -> Vec<&KnownTurnItem> {
        self.projection()
            .turn_items
            .iter()
            .filter_map(|item| item.known())
            .collect()
    }

    pub fn item_of(&self, kind: fn(&TurnItemBody) -> bool) -> Vec<&KnownTurnItem> {
        self.turn_items()
            .into_iter()
            .filter(|item| kind(&item.body))
            .collect()
    }
}

pub fn event_types(plan: &Plan) -> Vec<&str> {
    plan.events.iter().map(|event| event.body.event_type()).collect()
}

pub fn effect_types(plan: &Plan) -> Vec<&'static str> {
    plan.effects
        .iter()
        .map(|effect| match effect.request {
            Effect::ProviderTurnStart { .. } => "provider-turn.start",
            Effect::ProviderTurnInterrupt { .. } => "provider-turn.interrupt",
            Effect::ProviderTurnSteer { .. } => "provider-turn.steer",
            Effect::RuntimeRequestRespond { .. } => "runtime-request.respond",
            Effect::CheckpointCapture { .. } => "checkpoint.capture",
            Effect::ThreadTitleGenerate { .. } => "thread-title.generate",
        })
        .collect()
}

pub fn dispatch_message(id: &str, text: &str, mode: Value) -> Value {
    json!({
        "type": "message.dispatch",
        "commandId": format!("cmd-{id}"),
        "createdBy": "user",
        "creationSource": "web",
        "threadId": THREAD,
        "messageId": id,
        "text": text,
        "attachments": [],
        "dispatchMode": mode,
    })
}
