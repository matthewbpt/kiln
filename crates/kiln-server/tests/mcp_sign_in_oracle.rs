//! Captures MCP sign-in RPC frames of a REAL T3 server (ignored by default; needs `~/.t3/bin/t3`).
//!
//! `cargo test -p kiln-server --test mcp_sign_in_oracle -- --ignored --nocapture`

mod support;

use serde_json::json;
use support::oracle::{Oracle, t3_cli};

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_mcp_sign_in_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    for (label, tag, payload) in [
        (
            "start, no such thread",
            "provider.mcpSignIn.start",
            json!({"threadId": "thread-x", "providerThreadId": "pt-x", "server": "linear"}),
        ),
        (
            "complete, no such thread",
            "provider.mcpSignIn.complete",
            json!({"threadId": "thread-x", "providerThreadId": "pt-x", "server": "linear",
                   "callbackUrl": "http://localhost:1/cb?code=1"}),
        ),
        (
            "start, empty server",
            "provider.mcpSignIn.start",
            json!({"threadId": "thread-x", "providerThreadId": "pt-x", "server": ""}),
        ),
    ] {
        println!("{label}: {:?}", rpc.call(tag, payload).await);
    }
}
