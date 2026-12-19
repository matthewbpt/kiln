//! HTTP bodies and constants shared by the environment routes (`packages/contracts/src/environmentHttp.ts`).
//! See `fa800c2:docs/reference/protocol.md` §1.2.

use serde::{Deserialize, Serialize};

use crate::auth::{AuthScope, scope_required};

/// `GET` route serving the `ExecutionEnvironmentDescriptor`.
pub const WELL_KNOWN_ENVIRONMENT_PATH: &str = "/.well-known/t3/environment";
/// Request header the orchestration snapshot routes require, with value `"2"`.
pub const ORCHESTRATION_PROTOCOL_HEADER: &str = "x-t3-orchestration-protocol";
/// `ORCHESTRATION_PROTOCOL_VERSION` (`packages/contracts/src/environment.ts`).
pub const ORCHESTRATION_PROTOCOL_VERSION: u32 = 2;
/// `/ws` query parameter that must equal [`ORCHESTRATION_PROTOCOL_VERSION`].
pub const ORCHESTRATION_PROTOCOL_QUERY_PARAM: &str = "orchestrationProtocol";

/// The tagged JSON error bodies of the environment HTTP API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum EnvironmentHttpError {
    /// 400, `code: "invalid_request"`.
    #[serde(rename = "EnvironmentRequestInvalidError", rename_all = "camelCase")]
    RequestInvalid {
        code: String,
        reason: String,
        trace_id: String,
    },
    /// 401, `code: "auth_invalid"`, `reason: missing_credential | invalid_credential`.
    #[serde(rename = "EnvironmentAuthInvalidError", rename_all = "camelCase")]
    AuthInvalid {
        code: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpop_failure_reason: Option<String>,
        trace_id: String,
    },
    /// 403, `code: "insufficient_scope"`.
    #[serde(rename = "EnvironmentScopeRequiredError", rename_all = "camelCase")]
    ScopeRequired {
        code: String,
        required_scope: AuthScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_permission: Option<AuthScope>,
        trace_id: String,
    },
    /// 403, `code: "operation_forbidden"`, `reason: current_session_revoke_not_allowed`.
    #[serde(
        rename = "EnvironmentOperationForbiddenError",
        rename_all = "camelCase"
    )]
    OperationForbidden {
        code: String,
        reason: String,
        trace_id: String,
    },
    /// 404, `code: "not_found"`.
    #[serde(rename = "EnvironmentResourceNotFoundError", rename_all = "camelCase")]
    ResourceNotFound {
        code: String,
        reason: String,
        trace_id: String,
    },
    /// 400 for a body or parameters that do not decode.
    #[serde(rename = "EnvironmentHttpBadRequestError")]
    BadRequest { message: String },
    /// 500, `code: "internal_error"`.
    #[serde(rename = "EnvironmentInternalError", rename_all = "camelCase")]
    Internal {
        code: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        trace_id: String,
    },
}

impl EnvironmentHttpError {
    pub fn request_invalid(reason: &str, trace_id: impl Into<String>) -> Self {
        EnvironmentHttpError::RequestInvalid {
            code: "invalid_request".into(),
            reason: reason.into(),
            trace_id: trace_id.into(),
        }
    }

    /// `missing_credential` or `invalid_credential`.
    pub fn auth_invalid(reason: &str, trace_id: impl Into<String>) -> Self {
        EnvironmentHttpError::AuthInvalid {
            code: "auth_invalid".into(),
            reason: reason.into(),
            dpop_failure_reason: None,
            trace_id: trace_id.into(),
        }
    }

    pub fn scope_required(permission: AuthScope, trace_id: impl Into<String>) -> Self {
        let required = scope_required(permission);
        EnvironmentHttpError::ScopeRequired {
            code: "insufficient_scope".into(),
            required_scope: required.required_scope,
            required_permission: Some(required.required_permission),
            trace_id: trace_id.into(),
        }
    }

    /// A refused operation (`current_session_revoke_not_allowed`).
    pub fn operation_forbidden(reason: &str, trace_id: impl Into<String>) -> Self {
        EnvironmentHttpError::OperationForbidden {
            code: "operation_forbidden".into(),
            reason: reason.into(),
            trace_id: trace_id.into(),
        }
    }

    pub fn internal(reason: &str, trace_id: impl Into<String>) -> Self {
        EnvironmentHttpError::Internal {
            code: "internal_error".into(),
            reason: reason.into(),
            detail: None,
            trace_id: trace_id.into(),
        }
    }

    /// The HTTP status the error class is sent with.
    pub fn status(&self) -> u16 {
        match self {
            EnvironmentHttpError::RequestInvalid { .. }
            | EnvironmentHttpError::BadRequest { .. } => 400,
            EnvironmentHttpError::AuthInvalid { .. } => 401,
            EnvironmentHttpError::ScopeRequired { .. }
            | EnvironmentHttpError::OperationForbidden { .. } => 403,
            EnvironmentHttpError::ResourceNotFound { .. } => 404,
            EnvironmentHttpError::Internal { .. } => 500,
        }
    }
}

/// HTTP 426 body for a `/ws` upgrade without `orchestrationProtocol=2`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationProtocolIncompatible {
    pub code: String,
    pub message: String,
    pub orchestration_protocol_version: u32,
}

impl Default for OrchestrationProtocolIncompatible {
    fn default() -> Self {
        OrchestrationProtocolIncompatible {
            code: "orchestration_protocol_incompatible".into(),
            message: format!(
                "Update this client to one that supports orchestration protocol {ORCHESTRATION_PROTOCOL_VERSION}."
            ),
            orchestration_protocol_version: ORCHESTRATION_PROTOCOL_VERSION,
        }
    }
}
