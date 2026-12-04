//! Calls a linked environment's T3 MCP tools as this environment's outside agent
//! (`PeerMcpClient.ts`, `PeerForwarding.ts` `links`).
//!
//! Each call carries the calling agent's limits in `T3-Mode-Limit`, so the peer enforces the
//! narrower of those and the link's own access, and the calling thread in `T3-Sender-Thread`.
//! One MCP session per (peer, address) is kept and reused; the peer keeps sessions in memory, so
//! a restart there answers 404 and a new one is opened.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kiln_mcp::{
    CallerContext, FailureCode, ForwardedCall, LinkInfo, McpFailure, PeerForwarder, ToolResult,
};
use kiln_protocol::peer::{PeerLinkError, PeerLinkFailure, PeerLinkStatus};
use reqwest::StatusCode;
use serde_json::{Value, json};

use super::links::{PeerLinks, ResolvedPeerLink, probe_timeout};

/// The only MCP protocol version a T3 Code `/mcp` registers.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// A title can be any length; the header carrying it stays well under HTTP header limits.
const SENDER_TITLE_MAX_LENGTH: usize = 200;
const MODE_LIMIT_HEADER: &str = "t3-mode-limit";
const SENDER_THREAD_HEADER: &str = "t3-sender-thread";
const LINK_EXPIRES_AT_HEADER: &str = "t3-link-expires-at";

/// What an agent hears when it names a machine nothing links to.
const NOT_LISTED: &str =
    "Not listed: not linked yet. Call t3_environment_link with a hint from the user's words.";

/// `encodeURIComponent`: everything but `A-Za-z0-9 - _ . ! ~ * ' ( )` is percent-encoded.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `T3-Sender-Thread: <environmentId>/<threadId>/<title>`, each part URI-encoded.
fn sender_header(sender: &kiln_protocol::peer::LinkedSender) -> String {
    let title: String = sender.title.chars().take(SENDER_TITLE_MAX_LENGTH).collect();
    [
        sender.environment_id.as_str(),
        sender.thread_id.as_str(),
        title.as_str(),
    ]
    .map(encode_uri_component)
    .join("/")
}

/// A peer link problem, as the agent that asked hears it.
fn from_link_error(error: PeerLinkError) -> McpFailure {
    McpFailure::new(
        match error.reason {
            PeerLinkFailure::UnknownLink => FailureCode::InvalidRequest,
            PeerLinkFailure::Expired | PeerLinkFailure::Incompatible => {
                FailureCode::CapabilityDenied
            }
            _ => FailureCode::OrchestrationError,
        },
        error.message,
    )
}

fn linked_environments_off_there() -> McpFailure {
    McpFailure::orchestration_error(
        "The linked environment has Linked environments turned off. Turn it on in its Settings → Labs.",
    )
}

fn stopped_answering() -> McpFailure {
    McpFailure::orchestration_error("The linked environment stopped answering.")
}

fn no_longer_accepts() -> McpFailure {
    McpFailure::capability_denied(
        "The linked environment no longer accepts this link. It may have been revoked there; link it again.",
    )
}

/// The body of an MCP response: JSON, or server-sent events carrying JSON.
fn response_json(content_type: Option<&str>, text: &str) -> String {
    if content_type.is_some_and(|c| c.contains("text/event-stream")) {
        text.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect()
    } else {
        text.to_owned()
    }
}

pub struct PeerMcpClient {
    links: Arc<PeerLinks>,
    sessions: Mutex<HashMap<String, String>>,
}

impl PeerMcpClient {
    pub fn new(links: Arc<PeerLinks>) -> Self {
        PeerMcpClient {
            links,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn post(
        &self,
        url: &str,
        token: &str,
        body: &Value,
        headers: &[(&str, String)],
    ) -> reqwest::RequestBuilder {
        let mut request = self
            .links
            .http()
            .post(format!("{url}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .bearer_auth(token)
            .body(body.to_string());
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        request
    }

    /// A peer that renews a used link says when it now ends; one that does not sends nothing.
    fn record_link_expiry(&self, link: &ResolvedPeerLink, headers: &reqwest::header::HeaderMap) {
        if let Some(at) = headers
            .get(LINK_EXPIRES_AT_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
        {
            self.links
                .record_expiry(&link.link.environment_id, at.with_timezone(&Utc));
        }
    }

    async fn open_session(
        &self,
        resolved: &ResolvedPeerLink,
        limit_header: &[(&str, String)],
    ) -> Result<String, McpFailure> {
        let handshake = async {
            let initialized = self
                .post(
                    &resolved.url,
                    &resolved.token,
                    &json!({
                        "jsonrpc": "2.0", "id": 0, "method": "initialize",
                        "params": {
                            "protocolVersion": PROTOCOL_VERSION,
                            "capabilities": {},
                            "clientInfo": {"name": "t3code-peer", "version": "1"},
                        },
                    }),
                    limit_header,
                )
                .send()
                .await
                .map_err(|_| stopped_answering())?;
            let status = initialized.status();
            let session = initialized
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if status == StatusCode::FORBIDDEN {
                return Err(linked_environments_off_there());
            }
            let Some(session) = session.filter(|_| status == StatusCode::OK) else {
                return Err(McpFailure::new(
                    if status == StatusCode::UNAUTHORIZED {
                        FailureCode::CapabilityDenied
                    } else {
                        FailureCode::OrchestrationError
                    },
                    if status == StatusCode::UNAUTHORIZED {
                        "The linked environment no longer accepts this link. It may have been revoked there; link it again.".to_owned()
                    } else {
                        format!(
                            "The linked environment refused to start an MCP session (HTTP {}).",
                            status.as_u16()
                        )
                    },
                ));
            };
            self.record_link_expiry(resolved, initialized.headers());
            let mut headers = limit_header.to_vec();
            headers.push(("mcp-session-id", session.clone()));
            headers.push(("mcp-protocol-version", PROTOCOL_VERSION.to_owned()));
            let _ = self
                .post(
                    &resolved.url,
                    &resolved.token,
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                    &headers,
                )
                .send()
                .await;
            Ok(session)
        };
        // Only the handshake is bounded: a forwarded tool call may wait for minutes.
        match tokio::time::timeout(probe_timeout(&resolved.url), handshake).await {
            Ok(result) => result,
            Err(_) => Err(stopped_answering()),
        }
    }

    /// The outer error is the route to the peer failing; the inner result is the peer's answer.
    async fn call_once(&self, call: ForwardedCall) -> Result<ToolResult, McpFailure> {
        let resolved = self
            .links
            .resolve(&call.environment_id)
            .await
            .map_err(from_link_error)?;
        let limit_header = vec![(
            MODE_LIMIT_HEADER,
            format!(
                "{}/{}",
                enum_name(&call.limits.runtime_mode),
                enum_name(&call.limits.interaction_mode)
            ),
        )];
        let mut headers = limit_header.clone();
        if let Some(sender) = &call.sender {
            headers.push((SENDER_THREAD_HEADER, sender_header(sender)));
        }
        // A relinked peer has a new token (and maybe a new access level): never reuse its old session.
        let tail: String = resolved.token.chars().rev().take(16).collect();
        let key = format!("{} {} {tail}", call.environment_id, resolved.url);
        let existing = self.sessions.lock().unwrap().get(&key).cloned();
        let session = match existing {
            Some(session) => session,
            None => {
                let session = self.open_session(&resolved, &limit_header).await?;
                // The initialized session outlives a tool request, including a long wait.
                self.sessions
                    .lock()
                    .unwrap()
                    .insert(key.clone(), session.clone());
                session
            }
        };
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": call.tool, "arguments": call.arguments},
        });
        let send = |session: String| {
            let mut headers = headers.clone();
            headers.push(("mcp-session-id", session));
            headers.push(("mcp-protocol-version", PROTOCOL_VERSION.to_owned()));
            self.post(&resolved.url, &resolved.token, &body, &headers)
                .send()
        };
        let mut response = send(session).await.map_err(|_| stopped_answering())?;
        if response.status() == StatusCode::NOT_FOUND {
            // The peer restarted and forgot the session: start a new one.
            let renewed = self.open_session(&resolved, &limit_header).await?;
            self.sessions.lock().unwrap().insert(key, renewed.clone());
            response = send(renewed).await.map_err(|_| stopped_answering())?;
        }
        match response.status() {
            StatusCode::UNAUTHORIZED => return Err(no_longer_accepts()),
            StatusCode::FORBIDDEN => return Err(linked_environments_off_there()),
            StatusCode::OK => {}
            other => {
                return Err(McpFailure::orchestration_error(format!(
                    "The linked environment answered HTTP {}.",
                    other.as_u16()
                )));
            }
        }
        self.record_link_expiry(&resolved, response.headers());
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let text = response.text().await.map_err(|_| stopped_answering())?;
        let unexpected = || {
            McpFailure::orchestration_error(
                "The linked environment answered in an unexpected shape.",
            )
        };
        let reply: Value = serde_json::from_str(&response_json(content_type.as_deref(), &text))
            .map_err(|_| unexpected())?;
        if let Some(error) = reply.get("error") {
            return Ok(Err(McpFailure::invalid_request(
                error["message"].as_str().ok_or_else(unexpected)?,
            )));
        }
        let result = reply.get("result").ok_or_else(|| {
            McpFailure::invalid_request("The linked environment returned no result.")
        })?;
        let text: String = result["content"]
            .as_array()
            .ok_or_else(unexpected)?
            .iter()
            .map(|part| part["text"].as_str().unwrap_or(""))
            .collect();
        if result["isError"] == true {
            // A refusal keeps the peer's own code, so the agent sees why it was refused.
            return Ok(Err(match serde_json::from_str::<Value>(&text) {
                Ok(refused) => match (
                    refused["code"]
                        .as_str()
                        .and_then(|c| serde_json::from_value::<FailureCode>(json!(c)).ok()),
                    refused["message"].as_str(),
                ) {
                    (Some(code), Some(message)) => McpFailure::new(code, message),
                    _ => McpFailure::orchestration_error(text),
                },
                Err(_) => McpFailure::orchestration_error(if text.is_empty() {
                    "The linked environment refused the call.".to_owned()
                } else {
                    text
                }),
            }));
        }
        serde_json::from_str(&text).map(Ok).map_err(|_| {
            McpFailure::orchestration_error(
                "The linked environment's answer did not match this version. Update both environments.",
            )
        })
    }
}

fn enum_name<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[async_trait]
impl PeerForwarder for PeerMcpClient {
    fn enabled(&self) -> bool {
        self.links.enabled()
    }

    async fn call(&self, call: ForwardedCall) -> ToolResult {
        let environment_id = call.environment_id.clone();
        // A refusal is still an answer: the link works, so only this call fails. A link problem
        // or a peer that did not answer is recorded on the link.
        match self.call_once(call).await {
            Ok(answer) => {
                self.links.record_outcome(&environment_id, None);
                answer
            }
            Err(failure) => {
                self.links
                    .record_outcome(&environment_id, Some(&failure.message));
                Err(failure)
            }
        }
    }

    async fn links(&self, caller: &CallerContext) -> ToolResult {
        let listed = self
            .links
            .list()
            .await
            .map_err(|e| McpFailure::orchestration_error(e.message))?;
        Ok(json!({
            "environmentId": caller.environment_id,
            "links": listed.iter().map(|summary| json!({
                "environmentId": summary.link.environment_id,
                "label": summary.link.label,
                "status": match summary.status {
                    PeerLinkStatus::Reachable => "reachable",
                    PeerLinkStatus::Unreachable => "unreachable",
                    PeerLinkStatus::Expired => "expired",
                },
                "access": summary.link.access,
                "expiresAt": summary.link.expires_at.to_string(),
                "lastError": summary.link.last_error,
            })).collect::<Vec<_>>(),
            "notListed": NOT_LISTED,
        }))
    }

    async fn unlink(&self, environment_id: &str) -> ToolResult {
        let result = self
            .links
            .unlink(environment_id)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.message))?;
        Ok(json!({
            "environmentId": environment_id,
            "removed": result.removed,
            "endedThere": result.ended_there.unwrap_or(false),
        }))
    }

    async fn link_info(&self, environment_id: &str) -> Option<LinkInfo> {
        let link = self.links.get(environment_id).ok().flatten()?;
        Some(LinkInfo {
            environment_id: link.environment_id,
            label: link.label,
            access: link.access,
            expired: link.expires_at.as_datetime() <= Utc::now(),
        })
    }

    async fn peer_capability(&self, environment_id: &str, flag: &str) -> Result<bool, McpFailure> {
        let resolved = self
            .links
            .resolve(environment_id)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.message))?;
        Ok(match flag {
            kiln_mcp::forward::KILN_REMOTE_WORKTREE_TASKS => resolved.remote_worktree_tasks,
            _ => false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_protocol::peer::LinkedSender;

    #[test]
    fn the_sender_header_is_uri_encoded_per_part_and_the_title_is_capped() {
        let header = sender_header(&LinkedSender {
            environment_id: "env-1".into(),
            thread_id: "thr/9".into(),
            title: "Fix the ✓ bug (now)".into(),
        });
        assert_eq!(header, "env-1/thr%2F9/Fix%20the%20%E2%9C%93%20bug%20(now)");
        let long = sender_header(&LinkedSender {
            environment_id: "e".into(),
            thread_id: "t".into(),
            title: "é".repeat(500),
        });
        assert_eq!(
            long.matches("%C3%A9").count(),
            200,
            "whole code points, capped"
        );
    }

    #[test]
    fn responses_arrive_as_json_or_as_events() {
        assert_eq!(
            response_json(Some("application/json"), "{\"a\":1}"),
            "{\"a\":1}"
        );
        assert_eq!(
            response_json(
                Some("text/event-stream"),
                "event: message\ndata: {\"a\":\ndata: 1}\n\n"
            ),
            "{\"a\":1}"
        );
    }

    #[test]
    fn link_problems_are_heard_with_the_codes_an_agent_acts_on() {
        let code = |reason| from_link_error(PeerLinkError::new(reason, "m")).code;
        assert_eq!(
            code(PeerLinkFailure::UnknownLink),
            FailureCode::InvalidRequest
        );
        assert_eq!(
            code(PeerLinkFailure::Expired),
            FailureCode::CapabilityDenied
        );
        assert_eq!(
            code(PeerLinkFailure::Incompatible),
            FailureCode::CapabilityDenied
        );
        assert_eq!(
            code(PeerLinkFailure::Unreachable),
            FailureCode::OrchestrationError
        );
    }
}
