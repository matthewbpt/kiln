//! Typed ids (`baseSchemas.ts`) and the deterministic derivations of
//! `packages/provider-core/src/server/IdAllocator.ts`.
//!
//! Ids are opaque strings on the wire. Derived ids join their parts with `:` after running each
//! part through `encodeURIComponent`, so an id nested inside another one gains a round of
//! percent-encoding per level.

use std::fmt;

macro_rules! id_types {
    ($($(#[$meta:meta])* $name:ident),* $(,)?) => {$(
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    )*};
}

id_types!(
    ThreadId,
    ProjectId,
    EnvironmentId,
    CommandId,
    EventId,
    MessageId,
    RunId,
    RunAttemptId,
    NodeId,
    TurnItemId,
    PlanId,
    GuestShareId,
    GuestMessageId,
    ProviderSessionId,
    ProviderThreadId,
    ProviderTurnId,
    RuntimeRequestId,
    ScheduledTaskId,
    CheckpointRef,
    CheckpointId,
    CheckpointScopeId,
    ContextHandoffId,
    ContextTransferId,
    RawEventId,
    ChatAttachmentId,
    /// A configured provider instance, such as `claudeAgent` or `codex` (`providerInstance.ts`).
    ProviderInstanceId,
    /// A provider driver, such as `claudeAgent`, `codex` or `acpRegistry` (`providerInstance.ts`).
    ProviderDriverKind,
);

/// `encodeURIComponent`: everything except `A-Z a-z 0-9 - _ . ! ~ * ' ( )` is percent-encoded
/// as UTF-8.
pub fn encode_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn join(prefix: &str, parts: &[&str]) -> String {
    let mut id = prefix.to_owned();
    for part in parts {
        id.push(':');
        id.push_str(&encode_part(part));
    }
    id
}

/// `run:thread:<threadId>:ordinal:<n>`; `ordinal` is 1-based per thread.
pub fn run(thread_id: &ThreadId, ordinal: u64) -> RunId {
    RunId(join(
        "run",
        &[
            "thread",
            thread_id.as_str(),
            "ordinal",
            &ordinal.to_string(),
        ],
    ))
}

pub fn run_attempt(run_id: &RunId, attempt_ordinal: u64) -> RunAttemptId {
    RunAttemptId(join(
        "run-attempt",
        &[
            "run",
            run_id.as_str(),
            "attempt",
            &attempt_ordinal.to_string(),
        ],
    ))
}

pub fn root_node(run_id: &RunId) -> NodeId {
    NodeId(join("node", &["run", run_id.as_str(), "root"]))
}

/// A turn item that marks a signal on a run, such as `interrupt-request` or `interrupt-result`
/// (`runSignalTurnItem`).
pub fn run_signal_turn_item(run_id: &RunId, signal: &str) -> TurnItemId {
    TurnItemId(join(
        "turn-item",
        &["run", run_id.as_str(), "signal", signal],
    ))
}

/// The `user_message` turn item of a client-generated message id.
pub fn user_turn_item(message_id: &MessageId) -> TurnItemId {
    TurnItemId(join("turn-item", &["message", message_id.as_str()]))
}

fn native_thread_parts<'a>(
    driver: &'a ProviderDriverKind,
    instance: Option<&'a ProviderInstanceId>,
    native_thread_id: &'a str,
) -> Vec<&'a str> {
    let mut parts = vec!["provider", driver.as_str()];
    if let Some(instance) = instance {
        parts.extend(["provider-instance", instance.as_str()]);
    }
    parts.extend(["native-thread", native_thread_id]);
    parts
}

pub fn provider_thread(
    driver: &ProviderDriverKind,
    instance: Option<&ProviderInstanceId>,
    native_thread_id: &str,
) -> ProviderThreadId {
    ProviderThreadId(join(
        "provider-thread",
        &native_thread_parts(driver, instance, native_thread_id),
    ))
}

/// The app thread a provider-native conversation maps to (`deriveThreadFromProviderThread`).
pub fn thread_from_provider_thread(
    driver: &ProviderDriverKind,
    instance: Option<&ProviderInstanceId>,
    native_thread_id: &str,
) -> ThreadId {
    ThreadId(join(
        "thread",
        &native_thread_parts(driver, instance, native_thread_id),
    ))
}

const SUBAGENT_THREAD: &str = "thread:subagent:";

/// Whether the id is one of [`subagent_thread`]'s.
pub fn is_subagent_thread(thread_id: &ThreadId) -> bool {
    thread_id.as_str().starts_with(SUBAGENT_THREAD)
}

/// The child thread of a provider-native subagent (`deriveSubagentThread`): the legacy
/// [`thread_from_provider_thread`] id, hashed, since agents quote these ids back to thread tools.
/// Claude's `native_thread_id` is `<parent provider thread id>:<task id>`.
pub fn subagent_thread(driver: &ProviderDriverKind, native_thread_id: &str) -> ThreadId {
    use sha2::{Digest, Sha256};
    let legacy = thread_from_provider_thread(driver, None, native_thread_id);
    let digest = Sha256::digest(legacy.as_str().as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    ThreadId(format!("{SUBAGENT_THREAD}{hex}"))
}

/// The session a provider instance shares across threads.
pub fn shared_provider_session(instance: &ProviderInstanceId) -> ProviderSessionId {
    ProviderSessionId(join(
        "provider-session",
        &["provider-instance", instance.as_str(), "shared"],
    ))
}

pub fn provider_turn(driver: &ProviderDriverKind, native_turn_id: &str) -> ProviderTurnId {
    ProviderTurnId(join(
        "provider-turn",
        &["provider", driver.as_str(), "native-turn", native_turn_id],
    ))
}

pub fn node_from_provider_item(driver: &ProviderDriverKind, native_item_id: &str) -> NodeId {
    NodeId(join(
        "node",
        &["provider", driver.as_str(), "native-item", native_item_id],
    ))
}

pub fn message_from_provider_item(driver: &ProviderDriverKind, native_item_id: &str) -> MessageId {
    MessageId(join(
        "message",
        &["provider", driver.as_str(), "native-item", native_item_id],
    ))
}

pub fn turn_item_from_provider_item(
    driver: &ProviderDriverKind,
    native_item_id: &str,
) -> TurnItemId {
    TurnItemId(join(
        "turn-item",
        &["provider", driver.as_str(), "native-item", native_item_id],
    ))
}

pub fn approval_node(request_id: &RuntimeRequestId) -> NodeId {
    NodeId(join("node", &["runtime-request", request_id.as_str()]))
}

pub fn approval_turn_item(request_id: &RuntimeRequestId) -> TurnItemId {
    TurnItemId(join("turn-item", &["runtime-request", request_id.as_str()]))
}

/// The child thread of a T3 `delegate_task` call.
pub fn delegated_task_thread(command_id: &CommandId) -> ThreadId {
    ThreadId(join("thread", &["delegated-task", command_id.as_str()]))
}

pub fn delegated_task_node(command_id: &CommandId) -> NodeId {
    NodeId(join("node", &["delegated-task", command_id.as_str()]))
}

pub fn delegated_task_message(command_id: &CommandId) -> MessageId {
    MessageId(join("message", &["delegated-task", command_id.as_str()]))
}

pub fn delegated_task_turn_item(command_id: &CommandId) -> TurnItemId {
    TurnItemId(join("turn-item", &["delegated-task", command_id.as_str()]))
}

/// A context transfer's id: what it is for, the threads it joins and a fresh `uuid`.
pub fn context_handoff(
    thread: &ThreadId,
    from: Option<&ProviderInstanceId>,
    to: &ProviderInstanceId,
    uuid: &str,
) -> ContextHandoffId {
    ContextHandoffId::new(format!(
        "context-handoff:thread:{}:from-provider-instance:{}:to-provider-instance:{}:{}",
        encode_part(thread.as_str()),
        encode_part(from.map_or("none", |id| id.as_str())),
        encode_part(to.as_str()),
        uuid
    ))
}

pub fn context_transfer(
    kind: &str,
    source: &ThreadId,
    target: &ThreadId,
    uuid: &str,
) -> ContextTransferId {
    ContextTransferId(format!(
        "context-transfer:type:{kind}:source-thread:{}:target-thread:{}:{uuid}",
        encode_part(source.as_str()),
        encode_part(target.as_str()),
    ))
}

pub fn checkpoint_scope(thread_id: &ThreadId, name: &str) -> CheckpointScopeId {
    CheckpointScopeId(join(
        "checkpoint-scope",
        &["thread", thread_id.as_str(), "name", name],
    ))
}

pub fn checkpoint(scope_id: &CheckpointScopeId, name: &str) -> CheckpointId {
    CheckpointId(join(
        "checkpoint",
        &["scope", scope_id.as_str(), "name", name],
    ))
}
