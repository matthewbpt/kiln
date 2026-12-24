//! `provider.mcpSignIn.start` / `.complete`: sign in to an MCP server the agent's live session
//! reports as needing it (`apps/server/src/mcpApps/McpSignIn.ts`, the agent-owned path).

use std::sync::Arc;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::{ProviderSessionId, ProviderThreadId, ThreadId};
use kiln_protocol::time::Timestamp;
use kiln_providers::error::ProviderError;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ServerState;
use crate::rpc::{Registry, RpcError, RpcResult};
use crate::server_settings::DISMISSED_MCP_SIGN_INS_KEY;
use crate::sessions::{self, SessionError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartInput {
    thread_id: ThreadId,
    provider_thread_id: ProviderThreadId,
    server: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompleteInput {
    thread_id: ThreadId,
    provider_thread_id: ProviderThreadId,
    server: String,
    callback_url: String,
}

/// `ProviderMcpSignInError`: safe to show, so it never carries URLs, codes or tokens.
fn fail(server: &str, detail: &str) -> RpcError {
    RpcError::Fail(json!({"_tag": "ProviderMcpSignInError", "server": server, "detail": detail}))
}

fn stopped(server: &str) -> RpcError {
    fail(
        server,
        "The agent session has ended. Send a message, then sign in again.",
    )
}

/// `TrimmedNonEmptyString` of at most `max` characters: anything else fails to decode.
fn check_text(name: &str, value: &str, max: usize) -> RpcResult<()> {
    // T3's schema message, as its oracle sends it.
    if value.trim().is_empty() {
        return Err(RpcError::Die(json!(format!(
            "Expected a non-blank string\n  at [\"{name}\"]"
        ))));
    }
    if value.trim() != value || value.chars().count() > max {
        return Err(RpcError::Die(json!(format!(
            "Expected a trimmed string of at most {max} characters\n  at [\"{name}\"]"
        ))));
    }
    Ok(())
}

fn now() -> String {
    Timestamp::from(chrono::Utc::now()).to_string()
}

/// The provider session behind `provider_thread_id`. A thread the server does not know fails
/// with `unknown` (T3 cannot look it up either); a known thread with no session there has ended.
async fn resolve(
    state: &ServerState,
    thread_id: &ThreadId,
    provider_thread_id: &ProviderThreadId,
    server: &str,
    unknown: &str,
) -> RpcResult<ProviderSessionId> {
    let projection = state
        .orchestrator
        .projection(thread_id)
        .await
        .map_err(|error| {
            tracing::warn!(%thread_id, %error, "MCP sign-in could not read the thread");
            fail(server, unknown)
        })?
        .ok_or_else(|| fail(server, unknown))?;
    projection
        .provider_threads
        .iter()
        .find(|provider_thread| &provider_thread.id == provider_thread_id)
        .and_then(|provider_thread| provider_thread.provider_session_id.clone())
        .ok_or_else(|| stopped(server))
}

/// A provider's failure as the user may see it. Provider and lookup failures can echo URLs or
/// tokens, so anything unexpected becomes `generic`.
fn sign_in_failure(error: SessionError, server: &str, generic: &str) -> RpcError {
    let error = match error {
        SessionError::Provider(error) => error,
        // No live session, or another has taken the expected one's place.
        _ => return stopped(server),
    };
    match error {
        ProviderError::McpSignIn(detail) => fail(server, &detail),
        ProviderError::SessionClosed => stopped(server),
        ProviderError::Unsupported { .. } => {
            fail(server, "This agent can't sign MCP servers in from T3 Code.")
        }
        other => {
            tracing::warn!(%other, server, "MCP sign-in failed");
            fail(server, generic)
        }
    }
}

/// A sign-in turns the server's notice back on, so a later lapse in it is announced again.
fn restore_notice(state: &ServerState, server: &str) {
    let dismissed = crate::server_settings::dismissed_mcp_sign_ins(&state.home);
    if !dismissed.iter().any(|name| name == server) {
        return;
    }
    let rest: Vec<_> = dismissed
        .into_iter()
        .filter(|name| name != server)
        .collect();
    if let Err(error) = state
        .settings
        .update(&json!({ DISMISSED_MCP_SIGN_INS_KEY: rest }))
    {
        tracing::warn!(?error, "could not turn an MCP sign-in notice back on");
    }
}

pub(crate) fn register(registry: &mut Registry, state: Arc<ServerState>) {
    let start_state = state.clone();
    registry.register_unary(
        "provider.mcpSignIn.start",
        AuthScope::ProvidersManage,
        move |_, input: StartInput| {
            let state = start_state.clone();
            async move {
                check_text("server", &input.server, 256)?;
                let session = resolve(
                    &state,
                    &input.thread_id,
                    &input.provider_thread_id,
                    &input.server,
                    &format!("Couldn't start the sign-in to {}.", input.server),
                )
                .await?;
                let url = sessions::mcp_sign_in_start(
                    &state.orchestrator,
                    &input.thread_id,
                    &session,
                    input.server.clone(),
                )
                .await
                .map_err(|error| {
                    sign_in_failure(
                        error,
                        &input.server,
                        &format!("Couldn't start the sign-in to {}.", input.server),
                    )
                })?;
                // No page: the server needs no sign-in any more.
                let signed_in_at = url.is_none().then(now);
                if signed_in_at.is_some() {
                    restore_notice(&state, &input.server);
                }
                Ok(json!({"authorizationUrl": url, "signedInAt": signed_in_at}))
            }
        },
    );

    registry.register_unary(
        "provider.mcpSignIn.complete",
        AuthScope::ProvidersManage,
        move |_, input: CompleteInput| {
            let state = state.clone();
            async move {
                check_text("server", &input.server, 256)?;
                check_text("callbackUrl", &input.callback_url, 16_384)?;
                let session = resolve(
                    &state,
                    &input.thread_id,
                    &input.provider_thread_id,
                    &input.server,
                    &format!("Couldn't finish the sign-in to {}.", input.server),
                )
                .await?;
                sessions::mcp_sign_in_complete(
                    &state.orchestrator,
                    &input.thread_id,
                    &session,
                    input.server.clone(),
                    input.callback_url.clone(),
                )
                .await
                .map_err(|error| {
                    sign_in_failure(
                        error,
                        &input.server,
                        &format!("Couldn't finish the sign-in to {}.", input.server),
                    )
                })?;
                restore_notice(&state, &input.server);
                Ok::<Value, RpcError>(json!({"signedInAt": now()}))
            }
        },
    );
}
