//! The T3 MCP server: orchestration tools exposed to agents at `/mcp`.
//!
//! Streamable HTTP (protocol `2025-06-18`, stateful sessions), per-thread bearer tokens, and the
//! tool catalogue of upstream T3 Code with its exact schemas and error shapes. The server
//! supplies a [`T3Api`]; [`McpServer::router`] mounts into its axum app.
//!
//! ```ignore
//! let tokens = McpTokens::new();
//! let mcp = McpServer::new(api, tokens.clone());
//! let app = app.merge(mcp.router());
//! // When starting a provider session for a thread:
//! let issued = tokens.issue(TokenGrant::new(environment_id, thread, modes));
//! // Pass `issued.authorization_header` to the agent CLI's MCP config for `mcp_endpoint(addr)`.
//! ```
//!
//! Transport decision: hand-rolled JSON-RPC rather than `rmcp`; see [`server`].
//! `definitions.json` is the `tools/list` content of a real server.

pub mod access;
pub mod api;
pub mod caller;
pub mod clock;
mod configure_args;
mod delegate;
pub mod error;
pub mod fake;
pub mod fence;
pub mod forward;
pub mod html_tools;
pub mod input;
mod project_args;
mod schema_errors;
pub mod server;
pub mod tokens;
pub mod tools;
mod transfer_args;

pub use access::{
    Access, Visibility, assert_target_within_limits, assert_turn_within_limits,
    resolve_interaction_mode, resolve_runtime_mode,
};
pub use api::{ForwardedSend, T3Api, ToolResult};
pub use caller::{CallerContext, Capability, ClientCaller, Modes, ThreadCaller};
pub use clock::{Clock, SystemClock};
pub use error::{FailureCode, McpFailure};
pub use forward::{ForwardedCall, LinkInfo, PeerForwarder};
pub use server::{ClientAuthenticator, MCP_PATH, McpServer, PROTOCOL_VERSION};
pub use tokens::{IssuedToken, McpTokens, TokenGrant, mcp_endpoint};
