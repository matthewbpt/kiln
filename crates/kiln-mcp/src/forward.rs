//! Forwarding a tool call to a linked environment (`PeerForwarding.ts`).
//!
//! A tool whose `environmentId` names another environment is checked here (the caller's own
//! access, fencing, modes), then sent to the peer's `/mcp` with the link's token. The peer holds
//! the call to the link's access, narrowed to the calling agent's modes, which every forwarded
//! call carries. The peer's result is passed through unchanged.
//!
//! The transport is a [`PeerForwarder`] supplied by the server; this module owns the rules.

use async_trait::async_trait;
use kiln_protocol::orchestration::RuntimeMode;
use kiln_protocol::peer::{LinkedSender, McpClientAccess};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::api::{T3Api, ToolResult};
use crate::caller::{CallerContext, Modes};
use crate::error::{FailureCode, McpFailure};
use crate::fence;

/// What an agent hears when it names another machine while Linked environments is off here.
pub const LINKED_ENVIRONMENTS_OFF: &str = "Linked environments is off on this machine, so no tool can act on another machine. Leave out environmentId to work here; the user can turn it on in Settings → Labs.";

/// A wait longer than this would be cut off by MCP client timeouts and by T3 Connect's idle drop.
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 45_000;

/// A link as the forwarding rules need it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    pub environment_id: String,
    pub label: String,
    pub access: McpClientAccess,
    pub expired: bool,
}

/// One call on its way to a linked environment.
#[derive(Clone, Debug, PartialEq)]
pub struct ForwardedCall {
    pub environment_id: String,
    pub tool: String,
    /// The tool's arguments without `environmentId`.
    pub arguments: Map<String, Value>,
    /// Sent as `T3-Mode-Limit`: the calling agent's modes.
    pub limits: Modes,
    /// Sent as `T3-Sender-Thread`: the thread here the call is made for.
    pub sender: Option<LinkedSender>,
}

/// The transport to linked environments, and the link store behind it.
#[async_trait]
pub trait PeerForwarder: Send + Sync + 'static {
    /// Whether Linked environments is on here.
    fn enabled(&self) -> bool;

    /// Calls the tool on the peer. The peer's own failures keep their code and message; a link
    /// that is unknown, expired or unreachable fails as `PeerMcpClient` maps it.
    async fn call(&self, call: ForwardedCall) -> ToolResult;

    /// `t3_environment_links`: the links with their status, in the tool's output shape.
    async fn links(&self, caller: &CallerContext) -> ToolResult;

    /// `t3_environment_unlink`: `{environmentId, removed, endedThere}`.
    async fn unlink(&self, environment_id: &str) -> ToolResult;

    /// The stored link, without asking the peer.
    async fn link_info(&self, environment_id: &str) -> Option<LinkInfo>;

    /// Whether the peer's environment descriptor advertises `flag` (`capabilities.<flag>: true`).
    /// Asks the peer. A forwarder that cannot tell says no.
    async fn peer_capability(&self, environment_id: &str, flag: &str) -> Result<bool, McpFailure> {
        let _ = (environment_id, flag);
        Ok(false)
    }
}

/// Kiln-only descriptor capability (LINK2): the environment runs a task delegated from a link in
/// a worktree of its own when the forwarded `t3_thread_launch` carries [`KILN_ISOLATION_FIELD`].
pub const KILN_REMOTE_WORKTREE_TASKS: &str = "kilnRemoteWorktreeTasks";

/// Kiln-only `t3_thread_launch` field (LINK2): `"worktree"` starts the thread in a new worktree
/// from the project's default branch on its primary remote, when `workspaceStrategy` is absent.
/// A real T3 refuses it as an unknown argument, so it is only sent to a peer advertising
/// [`KILN_REMOTE_WORKTREE_TASKS`].
pub const KILN_ISOLATION_FIELD: &str = "kilnIsolation";

/// The sha256 key a forwarded `clientRequestId` travels under, so two agents here that share the
/// one link session never collide there.
pub fn scoped_request_id(namespace: &str, client_request_id: &str) -> String {
    let digest = Sha256::digest(format!("{namespace}\n{client_request_id}").as_bytes());
    format!("fwd:{}", hex(&digest))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn runtime_rank(mode: RuntimeMode) -> u8 {
    match mode {
        RuntimeMode::ApprovalRequired => 0,
        RuntimeMode::AutoAcceptEdits => 1,
        RuntimeMode::Auto => 2,
        RuntimeMode::FullAccess => 3,
    }
}

/// The peer refuses a mode above the link's access too, but as "broader than parent mode", which
/// misleads when the parent here is broader.
async fn assert_within_link_access(
    forwarder: &dyn PeerForwarder,
    environment_id: &str,
    requested: Option<&Value>,
) -> Result<(), McpFailure> {
    let Some(requested) = requested
        .and_then(Value::as_str)
        .and_then(|m| serde_json::from_value::<RuntimeMode>(Value::String(m.into())).ok())
    else {
        return Ok(());
    };
    let Some(link) = forwarder.link_info(environment_id).await else {
        return Ok(());
    };
    if link.expired
        || link.access == McpClientAccess::ReadOnly
        || runtime_rank(requested) <= runtime_rank(link.access.runtime_mode())
    {
        return Ok(());
    }
    let requested = requested_name(requested);
    Err(McpFailure::new(
        FailureCode::RuntimeModeEscalationDenied,
        format!(
            "Linked environment \"{}\" was linked with {} access, so work there cannot run in {requested}. Omit runtimeMode to run it at a mode up to {}, or link it again with broader access.",
            link.label,
            link.access.as_str(),
            link.access.as_str(),
        ),
    ))
}

fn requested_name(mode: RuntimeMode) -> String {
    serde_json::to_value(mode)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Older peers reject `beforePosition` during parameter validation.
fn refuses_before_position(failure: &McpFailure) -> bool {
    failure.code == FailureCode::InvalidRequest
        && failure
            .message
            .starts_with("Invalid parameters for tool 't3_thread_read': Unknown argument")
        && failure.message.contains("\"beforePosition\"")
}

/// Runs `tool` on the linked environment `environment_id` for `caller`.
///
/// The caller's own access has been checked; this applies the rules of forwarding: links on,
/// no chaining from fenced work, modes within the link, no attachments, scoped retry keys,
/// bounded waits.
pub async fn forward(
    api: &dyn T3Api,
    forwarder: Option<&dyn PeerForwarder>,
    caller: &CallerContext,
    tool: &str,
    environment_id: &str,
    mut arguments: Map<String, Value>,
) -> ToolResult {
    let Some(forwarder) = forwarder.filter(|f| f.enabled()) else {
        return Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF));
    };
    // Work a link started never uses this environment's links: the peer would see this
    // environment's session instead of that link, and its fence could not hold.
    fence::assert_not_linked(caller, "use this environment's links")?;
    assert_within_link_access(forwarder, environment_id, arguments.get("runtimeMode")).await?;
    if arguments
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Err(McpFailure::invalid_request(
            "A launch in a linked environment cannot carry attachments yet.",
        ));
    }
    if let Some(Value::String(id)) = arguments.get("clientRequestId") {
        let scoped = scoped_request_id(&caller.request_namespace, id);
        arguments.insert("clientRequestId".into(), Value::String(scoped));
    }
    if tool == "t3_thread_wait" {
        let timeout = arguments
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS)
            .clamp(1, MAX_WAIT_TIMEOUT_MS);
        arguments.insert("timeoutMs".into(), Value::from(timeout));
    }
    // So a message sent there names the thread that sent it.
    let sender = match &caller.thread {
        Some(thread) => Some(LinkedSender {
            environment_id: caller.environment_id.to_string(),
            thread_id: thread.thread_id.to_string(),
            title: api.thread_title(caller).await.unwrap_or_default(),
        }),
        None => None,
    };
    let call = |arguments: Map<String, Value>| ForwardedCall {
        environment_id: environment_id.to_owned(),
        tool: tool.to_owned(),
        arguments,
        limits: caller.limits,
        sender: sender.clone(),
    };
    // Older peers page some cursorless reads forward; ask for the newest page, as a read here
    // gets, and fall back to the plain read when the peer refuses the cursor.
    if tool == "t3_thread_read"
        && !arguments.contains_key("afterPosition")
        && !arguments.contains_key("beforePosition")
    {
        let mut newest = arguments.clone();
        newest.insert(
            "beforePosition".into(),
            Value::from(9_007_199_254_740_991u64),
        );
        return match forwarder.call(call(newest)).await {
            Err(refused) if refuses_before_position(&refused) => {
                forwarder.call(call(arguments)).await
            }
            other => other,
        };
    }
    forwarder.call(call(arguments)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_keys_are_scoped_to_the_caller_and_stable() {
        let a = scoped_request_id("session-a", "launch-1");
        assert_eq!(a, scoped_request_id("session-a", "launch-1"));
        assert_ne!(a, scoped_request_id("session-b", "launch-1"));
        assert_ne!(a, scoped_request_id("session-a", "launch-2"));
        assert!(a.starts_with("fwd:") && a.len() == 4 + 64);
        // sha256("n\nid"), checked independently.
        assert_eq!(
            scoped_request_id("n", "id"),
            "fwd:ca1834399f4d606c15bcd908efaf716709af70de712e92001d45092de85035d2"
        );
    }

    #[test]
    fn the_before_position_refusal_of_an_older_peer_is_recognised() {
        let old = McpFailure::invalid_request(
            "Invalid parameters for tool 't3_thread_read': Unknown argument \"beforePosition\". Accepted arguments: environmentId, threadId.",
        );
        assert!(refuses_before_position(&old));
        assert!(!refuses_before_position(&McpFailure::invalid_request(
            "other"
        )));
    }
}
