//! MCP sign-in against a scripted Claude CLI: server status in `system/init`, the
//! `mcp_authenticate` / `mcp_oauth_callback_url` / `mcp_reconnect` / `mcp_status` control requests.

mod support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kiln_providers::claude::{ClaudeAdapter, ClaudeAdapterConfig};
use kiln_providers::error::{ProviderError, Result};
use kiln_providers::events::{ProviderEvent, TurnItemKind};
use kiln_providers::provider::{
    EventStream, NativeThread, ProviderAdapter, ProviderSession, RuntimeMode,
};
use kiln_providers::transport::{LaunchSpec, Launcher, Transport};
use serde_json::{Value, json};
use support::*;
use tokio::sync::{Mutex, mpsc};

/// What the test sees of the CLI: frames the adapter wrote, and a way to send it frames.
struct Cli {
    written: Mutex<mpsc::Receiver<Value>>,
    to_adapter: mpsc::Sender<Value>,
}

struct FakeLauncher(std::sync::Mutex<Option<Transport>>);

#[async_trait]
impl Launcher for FakeLauncher {
    async fn launch(&self, _spec: LaunchSpec) -> Result<Transport> {
        Ok(self.0.lock().unwrap().take().expect("one launch"))
    }
}

impl Cli {
    /// The next frame the adapter wrote.
    async fn next(&self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.written.lock().await.recv())
            .await
            .expect("the adapter wrote a frame")
            .expect("transport open")
    }

    async fn send(&self, frame: Value) {
        self.to_adapter.send(frame).await.unwrap();
    }

    /// The next control request, which must be `subtype`; returns its id and body.
    async fn expect_request(&self, subtype: &str) -> (String, Value) {
        let frame = self.next().await;
        assert_eq!(frame["type"], "control_request", "{frame}");
        assert_eq!(frame["request"]["subtype"], subtype, "{frame}");
        (
            frame["request_id"].as_str().unwrap().to_owned(),
            frame["request"].clone(),
        )
    }

    async fn reply(&self, id: &str, response: Value) {
        self.send(json!({"type": "control_response",
            "response": {"subtype": "success", "request_id": id, "response": response}}))
            .await;
    }

    async fn reply_error(&self, id: &str, error: &str) {
        self.send(json!({"type": "control_response",
            "response": {"subtype": "error", "request_id": id, "error": error}}))
            .await;
    }
}

async fn open_fake() -> (Box<dyn ProviderSession>, EventStream, Arc<Cli>) {
    let (out_tx, out_rx) = mpsc::channel(64);
    let (in_tx, in_rx) = mpsc::channel(64);
    let transport = Transport::new(out_tx, in_rx, Box::new(()));
    let adapter = ClaudeAdapter::new(
        ClaudeAdapterConfig::default(),
        Arc::new(FakeLauncher(std::sync::Mutex::new(Some(transport)))),
    );
    let cli = Arc::new(Cli {
        written: Mutex::new(out_rx),
        to_adapter: in_tx,
    });
    let answer = cli.clone();
    tokio::spawn(async move {
        let (id, _) = answer.expect_request("initialize").await;
        answer
            .reply(
                &id,
                kiln_providers::claude::replay::canned_initialize_response(),
            )
            .await;
    });
    let input = session_input(
        NativeThread::Start("native-1".into()),
        policy(RuntimeMode::FullAccess),
    );
    let (session, events) = adapter.open_session(input).await.expect("opens");
    (session, events, cli)
}

fn init_frame(servers: Value) -> Value {
    json!({"type": "system", "subtype": "init", "mcp_servers": servers, "session_id": "native-1"})
}

fn result_frame() -> Value {
    json!({"type": "result", "subtype": "success", "num_turns": 1, "result": "ok", "is_error": false})
}

fn notices(events: &[ProviderEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::TurnItemUpdated { turn_item } => match &turn_item.kind {
                TurnItemKind::SystemNotice { mcp_sign_in, .. } => mcp_sign_in
                    .as_ref()
                    .map(|sign_in| (turn_item.id.clone(), sign_in.server.clone())),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Runs one turn whose CLI starts with `servers` in `system/init`.
async fn turn_with_servers(
    session: &dyn ProviderSession,
    events: &mut EventStream,
    cli: &Cli,
    turn_id: &str,
    servers: Value,
) -> Vec<ProviderEvent> {
    session.start_turn(turn(turn_id, "m", "hi")).await.unwrap();
    let _ = cli.next().await; // the user message
    cli.send(init_frame(servers)).await;
    cli.send(result_frame()).await;
    collect_turn(events).await
}

#[tokio::test]
async fn a_server_that_needs_a_sign_in_raises_one_notice_until_it_connects() {
    let (session, mut events, cli) = open_fake().await;
    let servers = json!([
        {"name": "linear", "status": "needs-auth"},
        {"name": "claude.ai Gmail", "status": "needs-auth"},
        {"name": "files", "status": "connected"},
    ]);

    let first = turn_with_servers(&*session, &mut events, &cli, "t1", servers.clone()).await;
    let seen = notices(&first);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].1, "linear");
    let item = first
        .iter()
        .find_map(|e| match e {
            ProviderEvent::TurnItemUpdated { turn_item }
                if matches!(turn_item.kind, TurnItemKind::SystemNotice { .. }) =>
            {
                Some(serde_json::to_value(turn_item).unwrap())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(item["type"], "system_notice");
    assert_eq!(item["mcpSignIn"], json!({"server": "linear"}));
    assert_eq!(item["title"], "MCP server linear needs a sign-in");
    assert_eq!(item["status"], "completed");

    // Still needing it next turn: not announced again.
    let second = turn_with_servers(&*session, &mut events, &cli, "t2", servers).await;
    assert!(notices(&second).is_empty());

    // Connected, then lapsing again: announced again.
    let connected = json!([{"name": "linear", "status": "connected"}]);
    turn_with_servers(&*session, &mut events, &cli, "t3", connected).await;
    let lapsed = json!([{"name": "linear", "status": "needs-auth"}]);
    let fourth = turn_with_servers(&*session, &mut events, &cli, "t4", lapsed).await;
    assert_eq!(notices(&fourth).len(), 1);
    session.close().await;
}

#[tokio::test]
async fn a_server_still_pending_at_init_is_announced_once_its_status_settles() {
    let (session, mut events, cli) = open_fake().await;
    session.start_turn(turn("t1", "m", "hi")).await.unwrap();
    let _ = cli.next().await;
    cli.send(init_frame(json!([{"name": "linear", "status": "pending"}])))
        .await;
    let (id, _) = cli.expect_request("mcp_status").await;
    cli.reply(
        &id,
        json!({"mcpServers": [{"name": "linear", "status": "needs-auth", "scope": "project"}]}),
    )
    .await;
    cli.send(result_frame()).await;
    let seen = collect_turn(&mut events).await;
    assert_eq!(notices(&seen).len(), 1);
    session.close().await;
}

#[tokio::test]
async fn start_asks_the_cli_to_authenticate_and_returns_the_page_to_approve_on() {
    let (session, _events, cli) = open_fake().await;
    let task = tokio::spawn({
        let session = session;
        async move {
            let url = session.mcp_sign_in_start("linear").await;
            (session, url)
        }
    });
    let (id, request) = cli.expect_request("mcp_authenticate").await;
    assert_eq!(request["serverName"], "linear");
    cli.reply(
        &id,
        json!({"requiresUserAction": true, "authUrl": "https://auth.example/authorize?x=1"}),
    )
    .await;
    let (session, url) = task.await.unwrap();
    assert_eq!(
        url.unwrap().as_deref(),
        Some("https://auth.example/authorize?x=1")
    );

    // A server that needs no sign-in any more has no page.
    let task = tokio::spawn(async move {
        let url = session.mcp_sign_in_start("linear").await;
        (session, url)
    });
    let (id, _) = cli.expect_request("mcp_authenticate").await;
    cli.reply(&id, json!({"requiresUserAction": false})).await;
    let (session, url) = task.await.unwrap();
    assert_eq!(url.unwrap(), None);

    // It wants a sign-in but names no page: a failure, not "needs none".
    let task = tokio::spawn(async move {
        let url = session.mcp_sign_in_start("linear").await;
        (session, url)
    });
    let (id, _) = cli.expect_request("mcp_authenticate").await;
    cli.reply(&id, json!({"requiresUserAction": true})).await;
    let (session, url) = task.await.unwrap();
    assert!(matches!(url, Err(ProviderError::McpSignIn(_))));
    session.close().await;
}

#[tokio::test]
async fn a_failed_start_says_so_without_the_cli_s_words() {
    let (session, _events, cli) = open_fake().await;
    let task = tokio::spawn(async move {
        let result = session.mcp_sign_in_start("linear").await;
        (session, result)
    });
    let (id, _) = cli.expect_request("mcp_authenticate").await;
    cli.reply_error(&id, "boom https://secret.example/?code=abc")
        .await;
    let (session, result) = task.await.unwrap();
    match result {
        Err(ProviderError::McpSignIn(detail)) => {
            assert_eq!(detail, "Claude couldn't start the sign-in to linear.");
        }
        other => panic!("{other:?}"),
    }
    session.close().await;
}

#[tokio::test]
async fn complete_is_done_when_the_cli_already_connected_the_server() {
    let (session, _events, cli) = open_fake().await;
    let task = tokio::spawn(async move {
        let result = session
            .mcp_sign_in_complete("linear", "http://localhost:1/callback?code=1")
            .await;
        (session, result)
    });
    let (id, _) = cli.expect_request("mcp_status").await;
    cli.reply(
        &id,
        json!({"mcpServers": [{"name": "linear", "status": "connected"}]}),
    )
    .await;
    let (session, result) = task.await.unwrap();
    result.unwrap();
    session.close().await;
}

#[tokio::test]
async fn complete_submits_the_pasted_address_then_reconnects() {
    let (session, _events, cli) = open_fake().await;
    let task = tokio::spawn(async move {
        // A pasted address that lost its scheme still works.
        let result = session
            .mcp_sign_in_complete("linear", " localhost:1/callback?code=1&state=s ")
            .await;
        (session, result)
    });
    let (id, _) = cli.expect_request("mcp_status").await;
    cli.reply(
        &id,
        json!({"mcpServers": [{"name": "linear", "status": "needs-auth"}]}),
    )
    .await;
    let (id, request) = cli.expect_request("mcp_oauth_callback_url").await;
    assert_eq!(request["serverName"], "linear");
    assert_eq!(
        request["callbackUrl"],
        "http://localhost:1/callback?code=1&state=s"
    );
    cli.reply(&id, json!({})).await;
    let (id, request) = cli.expect_request("mcp_reconnect").await;
    assert_eq!(request["serverName"], "linear");
    cli.reply(&id, json!({})).await;
    let (session, result) = task.await.unwrap();
    result.unwrap();
    session.close().await;
}

#[tokio::test]
async fn complete_rejects_something_that_is_not_an_address_and_a_refused_one() {
    let (session, _events, cli) = open_fake().await;
    let task = tokio::spawn(async move {
        let result = session
            .mcp_sign_in_complete("linear", "not an address")
            .await;
        (session, result)
    });
    let (id, _) = cli.expect_request("mcp_status").await;
    cli.reply(&id, json!({"mcpServers": []})).await;
    let (session, result) = task.await.unwrap();
    match result {
        Err(ProviderError::McpSignIn(detail)) => {
            assert_eq!(
                detail,
                "That isn't an address. Paste the whole address from your browser."
            );
        }
        other => panic!("{other:?}"),
    }

    let task = tokio::spawn(async move {
        let result = session
            .mcp_sign_in_complete("linear", "http://localhost:1/cb?code=1")
            .await;
        (session, result)
    });
    let (id, _) = cli.expect_request("mcp_status").await;
    cli.reply(&id, json!({"mcpServers": []})).await;
    let (id, _) = cli.expect_request("mcp_oauth_callback_url").await;
    cli.reply_error(&id, "bad code abc").await;
    let (session, result) = task.await.unwrap();
    match result {
        Err(ProviderError::McpSignIn(detail)) => {
            assert!(
                detail.starts_with("Claude didn't accept that address."),
                "{detail}"
            );
            assert!(!detail.contains("abc"));
        }
        other => panic!("{other:?}"),
    }
    session.close().await;
}

#[tokio::test]
async fn a_failed_reconnect_after_the_callback_tells_the_user_to_restart() {
    let (session, _events, cli) = open_fake().await;
    let task = tokio::spawn(async move {
        let result = session.mcp_sign_in_reconnect("linear").await;
        (session, result)
    });
    let (id, request) = cli.expect_request("mcp_reconnect").await;
    assert_eq!(request["serverName"], "linear");
    cli.reply_error(&id, "nope").await;
    let (session, result) = task.await.unwrap();
    match result {
        Err(ProviderError::McpSignIn(detail)) => assert_eq!(
            detail,
            "Signed in, but linear didn't reconnect. Restart the agent session to use it."
        ),
        other => panic!("{other:?}"),
    }
    session.close().await;
}

#[tokio::test]
async fn providers_without_sign_in_are_unsupported_by_default() {
    // The trait default: an adapter that does not override the methods.
    struct Bare;
    #[async_trait]
    impl ProviderSession for Bare {
        fn native_thread_id(&self) -> &str {
            "x"
        }
        fn models(&self) -> Vec<kiln_providers::models::ProviderModel> {
            vec![]
        }
        async fn start_turn(&self, _: kiln_providers::provider::TurnInput) -> Result<()> {
            Ok(())
        }
        async fn interrupt_turn(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn respond_to_runtime_request(
            &self,
            _: kiln_providers::provider::RuntimeRequestResponse,
        ) -> Result<()> {
            Ok(())
        }
        async fn close(self: Box<Self>) {}
    }
    assert!(matches!(
        Bare.mcp_sign_in_start("s").await,
        Err(ProviderError::Unsupported { .. })
    ));
}
