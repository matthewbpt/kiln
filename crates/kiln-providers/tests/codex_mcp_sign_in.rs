//! MCP sign-in against a scripted `codex app-server`: the startup notice, `mcpServerStatus/list`,
//! `mcpServer/oauth/login`, `mcpServer/oauthLogin/completed` and `config/mcpServer/reload`.
//! Frame shapes follow Codex 0.177's generated schema.

mod support;

use kiln_providers::codex::replay::CodexReplay;
use kiln_providers::error::ProviderError;
use kiln_providers::events::{ProviderEvent, TurnItemKind};
use kiln_providers::provider::RuntimeMode;
use serde_json::{Value, json};
use support::codex;
use support::{WORKSPACE, collect_turn, turn};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SIMPLE: &str = include_str!("fixtures/codex/simple.ndjson");
const THREAD: &str = "01a0d5eb-f0c0-7481-a417-5e8871805cbc";

fn line(kind: &str, label: &str, frame: Value) -> String {
    json!({"type": kind, "label": label, "frame": frame}).to_string()
}

fn startup(name: &str, status: &str, extra: Value) -> String {
    let mut params = json!({"threadId": THREAD, "name": name, "status": status});
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    line(
        "emit_inbound",
        "mcpServer/startupStatus/updated",
        json!({"method": "mcpServer/startupStatus/updated", "params": params}),
    )
}

/// `simple` with `extra` spliced in after `after` of its lines.
fn simple_with(after: usize, extra: &[String]) -> CodexReplay {
    let mut lines: Vec<String> = SIMPLE.lines().map(String::from).collect();
    lines.splice(after..after, extra.iter().cloned());
    CodexReplay::parse(&lines.join("\n"), WORKSPACE).unwrap()
}

/// The recording up to the `thread/start` reply, then `extra`.
fn session_then(extra: &[String]) -> CodexReplay {
    let mut lines: Vec<String> = SIMPLE.lines().take(11).map(String::from).collect();
    lines.extend(extra.iter().cloned());
    CodexReplay::parse(&lines.join("\n"), WORKSPACE).unwrap()
}

fn status_request(id: u64) -> String {
    line(
        "expect_outbound",
        "mcpServerStatus/list",
        json!({"id": id, "method": "mcpServerStatus/list", "params": {
            "serverName": "linear", "threadId": THREAD, "detail": "toolsAndAuthOnly"}}),
    )
}

fn status_reply(id: u64, runtime: Value) -> String {
    line(
        "emit_inbound",
        "mcpServerStatus/list",
        json!({"id": id, "result": {"data": [{
            "name": "linear", "authStatus": "oAuth", "runtimeStatus": runtime,
            "tools": {}, "resources": [], "resourceTemplates": []}], "nextCursor": null}}),
    )
}

fn login_exchange(id: u64, url: &str) -> Vec<String> {
    vec![
        line(
            "expect_outbound",
            "mcpServer/oauth/login",
            json!({"id": id, "method": "mcpServer/oauth/login",
                "params": {"name": "linear", "threadId": THREAD}}),
        ),
        line(
            "emit_inbound",
            "mcpServer/oauth/login",
            json!({"id": id, "result": {"authorizationUrl": url, "loginId": "login-1"}}),
        ),
    ]
}

fn completed(success: bool, after_ms: u64) -> String {
    json!({"type": "emit_inbound", "label": "mcpServer/oauthLogin/completed", "afterMs": after_ms,
        "frame": {"method": "mcpServer/oauthLogin/completed", "params": {
            "name": "linear", "success": success, "error": null, "loginId": "login-1"}}})
    .to_string()
}

fn notices(events: &[ProviderEvent]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::TurnItemUpdated { turn_item }
                if matches!(
                    &turn_item.kind,
                    TurnItemKind::SystemNotice {
                        mcp_sign_in: Some(_),
                        ..
                    }
                ) =>
            {
                Some(serde_json::to_value(turn_item).unwrap())
            }
            _ => None,
        })
        .collect()
}

fn detail(error: ProviderError) -> String {
    match error {
        ProviderError::McpSignIn(detail) => detail,
        other => panic!("not a sign-in failure: {other:?}"),
    }
}

#[tokio::test]
async fn a_server_that_needs_a_sign_in_gets_a_notice_in_the_next_turn() {
    // After the `account/updated` line: before the session has a turn to show anything in.
    let replay = simple_with(
        10,
        &[
            startup(
                "linear",
                "failed",
                json!({"failureReason": "reauthenticationRequired", "error": "token expired"}),
            ),
            startup("broken", "failed", json!({"error": "spawn ENOENT"})),
        ],
    );
    let (session, mut events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;

    let notices = notices(&seen);
    assert_eq!(notices.len(), 1, "{notices:?}");
    let notice = &notices[0];
    assert_eq!(notice["id"], "mcp-startup-failed:turn-1:linear");
    assert_eq!(notice["title"], "MCP server linear failed to start");
    assert_eq!(notice["message"], "token expired");
    assert_eq!(notice["mcpSignIn"], json!({"server": "linear"}));
    assert_eq!(notice["status"], "completed");
}

#[tokio::test]
async fn a_server_already_connected_needs_no_sign_in() {
    let replay = session_then(&[status_request(4), status_reply(4, json!("connected"))]);
    let (session, _events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    assert_eq!(session.mcp_sign_in_start("linear").await.unwrap(), None);
    replay.script.finished().await.unwrap();
}

#[tokio::test]
async fn a_pasted_callback_reaches_codexs_listener_and_the_sign_in_finishes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let page = format!(
        "https://auth.example/authorize?client_id=c&redirect_uri={}&state=st4te",
        redirect.replace(':', "%3A").replace('/', "%2F")
    );
    let mut steps = vec![
        status_request(4),
        status_reply(4, json!("authenticationRequired")),
    ];
    steps.extend(login_exchange(5, &page));
    steps.push(completed(true, 600));
    let replay = session_then(&steps);
    let (session, _events) = codex::open(&replay, RuntimeMode::FullAccess).await;

    // Codex's callback page, which answers once and then closes.
    let served = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 1024];
        let read = stream.read(&mut buffer).await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        String::from_utf8_lossy(&buffer[..read]).into_owned()
    });

    assert_eq!(
        session.mcp_sign_in_start("linear").await.unwrap(),
        Some(page)
    );
    session
        .mcp_sign_in_complete(
            "linear",
            &format!("127.0.0.1:{port}/callback?code=abc&state=st4te"),
        )
        .await
        .unwrap();
    let request = served.await.unwrap();
    assert!(
        request.starts_with("GET /callback?code=abc&state=st4te HTTP/1.1"),
        "{request}"
    );
    replay.script.finished().await.unwrap();

    // The sign-in is spent.
    let again = session.mcp_sign_in_complete("linear", &redirect).await;
    assert_eq!(
        detail(again.unwrap_err()),
        "Start the sign-in to linear again."
    );
}

#[tokio::test]
async fn a_sign_in_codex_refuses_says_so() {
    let page =
        "https://auth.example/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcb&state=s";
    let mut steps = vec![
        status_request(4),
        status_reply(4, json!("authenticationRequired")),
    ];
    steps.extend(login_exchange(5, page));
    steps.push(completed(false, 50));
    let replay = session_then(&steps);
    let (session, _events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session.mcp_sign_in_start("linear").await.unwrap();
    // A browser on this machine reached Codex's page first, so there is nothing to deliver.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let failed = session
        .mcp_sign_in_complete("linear", "http://127.0.0.1:9/cb?code=a&state=s")
        .await;
    assert_eq!(
        detail(failed.unwrap_err()),
        "linear didn't accept the sign-in. Start again."
    );
}

#[tokio::test]
async fn an_address_from_another_sign_in_or_machine_is_refused_with_advice() {
    let page = "https://auth.example/authorize?redirect_uri=http%3A%2F%2F10.1.2.3%3A9%2Fcb&state=s";
    let mut steps = vec![
        status_request(4),
        status_reply(4, json!("authenticationRequired")),
    ];
    steps.extend(login_exchange(5, page));
    let replay = session_then(&steps);
    let (session, _events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session.mcp_sign_in_start("linear").await.unwrap();

    let wrong = session
        .mcp_sign_in_complete("linear", "http://10.1.2.3:9/cb?code=a&state=other")
        .await;
    assert_eq!(
        detail(wrong.unwrap_err()),
        "That address isn't from this sign-in. Paste the address your browser went to after you approved."
    );
    let remote = session
        .mcp_sign_in_complete("linear", "http://10.1.2.3:9/cb?code=a&state=s")
        .await;
    assert_eq!(
        detail(remote.unwrap_err()),
        "Codex takes this sign-in at 10.1.2.3:9. Finish it in a browser that can reach that address."
    );
}

#[tokio::test]
async fn reconnecting_reloads_codexs_mcp_servers() {
    let replay = session_then(&[
        line(
            "expect_outbound",
            "config/mcpServer/reload",
            json!({"id": 4, "method": "config/mcpServer/reload"}),
        ),
        line(
            "emit_inbound",
            "config/mcpServer/reload",
            json!({"id": 4, "result": {}}),
        ),
    ]);
    let (session, _events) = codex::open(&replay, RuntimeMode::FullAccess).await;
    session.mcp_sign_in_reconnect("linear").await.unwrap();
    replay.script.finished().await.unwrap();
}
