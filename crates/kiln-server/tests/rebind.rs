//! Switching network access moves the listener without restarting the server: running turns,
//! provider sessions and open sockets carry on, and remote clients still need pairing.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::Harness;
use support::fake_provider::{FakeProvider, hold_at};
use support::rpc::Rpc;

async fn wait_for(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..200 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state: {last:#}");
}

async fn policy(harness: &Harness, base: &str) -> Value {
    let body: Value = harness
        .http
        .get(format!("{base}/api/auth/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["auth"]["policy"].clone()
}

#[tokio::test]
async fn turning_on_network_access_keeps_running_turns_and_still_requires_pairing() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let port = harness.server.local_addr().port();
    let repo = support::init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "go", "done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Work",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-4-6"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "work", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    wait_for(&mut rpc, &thread, |p| p["runs"][0]["status"] == "running").await;
    assert_eq!(policy(&harness, &harness.base).await, "loopback-browser");

    let addr = harness.server.rebind("0.0.0.0").await.unwrap();
    assert_eq!(addr, std::net::SocketAddr::from(([0, 0, 0, 0], port)));
    assert_eq!(harness.server.local_addr(), addr);
    assert_eq!(
        kiln_server::runtime_state::read(harness.home.path())
            .unwrap()
            .host,
        "0.0.0.0"
    );

    // The socket opened before the switch still works, and the turn is still running.
    let still = wait_for(&mut rpc, &thread, |_| true).await;
    assert_eq!(still["runs"][0]["status"], "running");

    // The new listener answers on the same port, says it is reachable remotely, and a client
    // without a pairing token gets nothing.
    let base = format!("http://127.0.0.1:{port}");
    assert_eq!(policy(&harness, &base).await, "remote-reachable");
    let refused = harness
        .http
        .post(format!("{base}/api/auth/websocket-ticket/rpc"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 401);
    let bogus = format!("ws://127.0.0.1:{port}/ws?wsTicket=nope");
    assert!(tokio_tungstenite::connect_async(bogus).await.is_err());
    // A paired client connects on the new listener.
    let mut paired = harness.rpc().await;
    wait_for(&mut paired, &thread, |p| {
        p["runs"][0]["status"] == "running"
    })
    .await;

    fake.release("go");
    wait_for(&mut rpc, &thread, |p| p["runs"][0]["status"] == "completed").await;
    assert!(fake.interrupts().is_empty());

    // And back to loopback only, still without a restart.
    let addr = harness.server.rebind("127.0.0.1").await.unwrap();
    assert_eq!(addr, std::net::SocketAddr::from(([127, 0, 0, 1], port)));
    assert_eq!(policy(&harness, &base).await, "loopback-browser");
    wait_for(&mut rpc, &thread, |p| p["runs"][0]["status"] == "completed").await;
}

#[tokio::test]
async fn a_host_that_cannot_be_bound_leaves_the_old_listener_serving() {
    let harness = Harness::start().await;
    let before = harness.server.local_addr();
    // TEST-NET-3: never an address of this machine.
    assert!(harness.server.rebind("203.0.113.7").await.is_err());
    assert_eq!(harness.server.local_addr(), before);
    assert_eq!(policy(&harness, &harness.base).await, "loopback-browser");
    assert_eq!(
        kiln_server::runtime_state::read(harness.home.path())
            .unwrap()
            .host,
        "127.0.0.1"
    );
}
