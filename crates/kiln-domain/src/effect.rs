//! The transactional outbox's effect requests (`EffectOutbox.ts`, `OrchestrationEffectRequestV2`).
//! A command never calls a provider; it returns one of these and the worker runs it.

use kiln_protocol::ids::{
    CheckpointId, CheckpointScopeId, CommandId, MessageId, ProviderSessionId, ProviderThreadId,
    ProviderTurnId, RunId, RuntimeRequestId, ThreadId,
};
use kiln_protocol::orchestration::{ApprovalDecision, ModelSelection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum Effect {
    #[serde(rename = "provider-turn.start")]
    ProviderTurnStart { run_id: RunId },
    #[serde(rename = "provider-turn.interrupt")]
    ProviderTurnInterrupt {
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
    },
    #[serde(rename = "provider-turn.steer")]
    ProviderTurnSteer {
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        message_id: MessageId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_selection: Option<ModelSelection>,
    },
    #[serde(rename = "runtime-request.respond")]
    RuntimeRequestRespond {
        provider_session_id: ProviderSessionId,
        request_id: RuntimeRequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<ApprovalDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Map<String, Value>>,
    },
    #[serde(rename = "checkpoint.capture")]
    CheckpointCapture {
        run_id: RunId,
        scope_id: CheckpointScopeId,
    },
    /// Rewinds the provider's conversation (and the files) to a checkpoint (`checkpoint.rollback`).
    #[serde(rename = "provider-thread.rollback")]
    ProviderThreadRollback {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore_files: Option<bool>,
        provider_thread_id: ProviderThreadId,
        checkpoint_id: CheckpointId,
        scope_id: CheckpointScopeId,
    },
    /// Ends the session of a provider the thread has left.
    #[serde(rename = "provider-session.detach")]
    ProviderSessionDetach {
        provider_session_id: ProviderSessionId,
        /// Why, in words for the log.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// A stub: the worker decides how (or whether) to generate a title.
    #[serde(rename = "thread-title.generate")]
    ThreadTitleGenerate { kind: TitleKind },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all_fields = "camelCase",
    rename_all = "snake_case"
)]
pub enum TitleKind {
    Initial { message_id: MessageId },
    Regenerate,
}

/// An effect with the outbox row's identity. `id` is deterministic, so a replayed command
/// cannot enqueue the same effect twice.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingEffect {
    pub id: String,
    pub command_id: Option<CommandId>,
    pub thread_id: ThreadId,
    pub request: Effect,
}
