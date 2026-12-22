//! `OrchestratorMcpFailure`: the declared failure of every T3 tool.
//!
//! Tools use `failureMode: "return"`, so a failure is a tool result with `isError: true` whose
//! text is this object as JSON: `{"_tag":"OrchestratorMcpFailure","code":…,"message":…}`
//! (verified against `t3 serve` 0.1.13). Peers decode `{code, message}` from it.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// `packages/contracts/src/orchestratorMcp.ts:989-1012`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    CapabilityDenied,
    ParentNotActive,
    ProviderUnavailable,
    ModelUnavailable,
    RuntimeModeEscalationDenied,
    InteractionModeEscalationDenied,
    TaskNotFound,
    TaskNotCancellable,
    ThreadNotFound,
    RunNotFound,
    ThreadNotSendable,
    ThreadNotInterruptible,
    InvalidRequest,
    OrchestrationError,
    ThreadCredentialRequired,
    TargetRequired,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct McpFailure {
    pub code: FailureCode,
    pub message: String,
}

impl McpFailure {
    pub fn new(code: FailureCode, message: impl Into<String>) -> Self {
        McpFailure {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(FailureCode::InvalidRequest, message)
    }

    pub fn thread_not_found(message: impl Into<String>) -> Self {
        Self::new(FailureCode::ThreadNotFound, message)
    }

    pub fn capability_denied(message: impl Into<String>) -> Self {
        Self::new(FailureCode::CapabilityDenied, message)
    }

    pub fn orchestration_error(message: impl Into<String>) -> Self {
        Self::new(FailureCode::OrchestrationError, message)
    }

    pub fn target_required(message: impl Into<String>) -> Self {
        Self::new(FailureCode::TargetRequired, message)
    }

    /// An action was called without an argument it requires.
    pub fn needs(argument: &str) -> Self {
        Self::invalid_request(format!("This action needs `{argument}`."))
    }

    /// The JSON the tool result's text carries.
    pub fn to_json(&self) -> Value {
        json!({
            "_tag": "OrchestratorMcpFailure",
            "code": self.code,
            "message": self.message,
        })
    }
}
