//! Built-in Tailscale (Kiln-only, TSN1): the server is also its own device on the tailnet. A fake
//! node stands in for Tailscale: it hands the server connections from chosen tailnet addresses.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kiln_server::{App, TailscaleOptions};
use kiln_tailnet::fake::{FakeLauncher, FakeNode};
use kiln_tailnet::{AuthKey, Node, Status, WhoIs};
use serde_json::{Value, json};
use support::Harness;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DNS_NAME: &str = "kiln.tail1234.ts.net";

async fn start(launcher: Arc<FakeLauncher>, tailscale: Option<TailscaleOptions>) -> Harness {
    let home = tempfile::tempdir().unwrap();
    let mut options = support::options(home.path());
    options.tailnet_launcher = launcher;
    options.tailscale = tailscale;
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let base = format!("http://{}", server.local_addr());
    Harness {
        home,
        server,
        base,
        http: reqwest::Client::new(),
    }
}

fn on() -> Option<TailscaleOptions> {
    Some(TailscaleOptions {
        hostname: "kiln".into(),
        auth_key: AuthKey::new("tskey-auth-test"),
        control_url: None,
    })
}

async fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..200 {
        if let Some(found) = check() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never: {what}");
}

async fn listening(launcher: &FakeLauncher) -> Arc<FakeNode> {
    eventually("the node listens", || {
        launcher.last().filter(|node| node.listening())
    })
    .await
}

fn tailnet_status(harness: &Harness) -> Option<Status> {
    kiln_server::runtime_state::read(harness.home.path()).and_then(|state| state.tailscale)
}

/// One HTTP/1.1 request over a tailnet connection from `from`; the status and the JSON body.
async fn request(
    node: &FakeNode,
    from: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let from: SocketAddr = from.parse().unwrap();
    let mut stream = node.connect(from).await.expect("a listener");
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {DNS_NAME}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let status = response[9..12].parse().unwrap();
    let (_, payload) = response.split_once("\r\n\r\n").unwrap();
    // Chunked or not, the JSON object is what lies between the outer braces.
    let json = match (payload.find('{'), payload.rfind('}')) {
        (Some(start), Some(end)) => serde_json::from_str(&payload[start..=end]).unwrap(),
        _ => Value::Null,
    };
    (status, json)
}

#[tokio::test]
async fn the_server_answers_on_its_tailnet_device_and_says_it_is_remotely_reachable() {
    let launcher = FakeLauncher::new(FakeLauncher::running(DNS_NAME));
    let harness = start(launcher.clone(), on()).await;
    let node = listening(&launcher).await;

    let config = &launcher.configs()[0];
    assert_eq!(config.dir, harness.home.path().join("tailscale"));
    assert_eq!(config.hostname, "kiln");
    assert_eq!(config.auth_key, AuthKey::new("tskey-auth-test"));

    // The same API on the tailnet: the normal listener stays on loopback, yet other devices can
    // now reach the server.
    let (status, session) =
        request(&node, "100.64.0.5:41000", "GET", "/api/auth/session", None).await;
    assert_eq!(status, 200);
    assert_eq!(session["auth"]["policy"], "remote-reachable");
    assert_eq!(
        session["authenticated"], false,
        "pairing still gates the tailnet"
    );
    let local: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(local["auth"]["policy"], "remote-reachable");

    let state = kiln_server::runtime_state::read(harness.home.path()).unwrap();
    assert_eq!(state.host, "127.0.0.1");
    assert_eq!(state.tailscale, Some(FakeLauncher::running(DNS_NAME)));
}

#[tokio::test]
async fn a_caller_through_the_tailnet_is_seen_at_its_tailnet_address_and_named_by_the_node() {
    let launcher = FakeLauncher::new(FakeLauncher::running(DNS_NAME));
    let harness = start(launcher.clone(), on()).await;
    let node = listening(&launcher).await;
    node.add_peer(
        "100.64.0.5".parse().unwrap(),
        WhoIs {
            node: "linux-box".into(),
            user: Some("ada@example.com".into()),
        },
    );
    let mut rpc = harness.rpc().await;
    rpc.ok("kiln.accessRequests.setEnabled", json!({"enabled": true}))
        .await;
    let stream = rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;

    // Access requests come only from this machine, a LAN or the tailnet: the tailnet address
    // passes, and the request is never mistaken for one from this machine.
    let (status, _) = request(
        &node,
        "100.64.0.5:41000",
        "POST",
        "/api/kiln/peer-link/access-requests",
        Some(json!({"environmentId": "env-x", "label": "X", "requestedAccess": "auto"})),
    )
    .await;
    assert_eq!(status, 200);
    let snapshot = rpc
        .next_matching(stream, |s| s["incoming"][0]["tailscaleNode"].is_string())
        .await;
    assert_eq!(snapshot["incoming"][0]["sourceAddress"], "100.64.0.5");
    assert_eq!(
        snapshot["incoming"][0]["tailscaleNode"],
        "linux-box (ada@example.com)"
    );
}

#[tokio::test]
async fn turning_it_off_takes_the_device_off_the_tailnet_and_leaves_the_server_running() {
    let launcher = FakeLauncher::new(FakeLauncher::running(DNS_NAME));
    let harness = start(launcher.clone(), on()).await;
    let first = listening(&launcher).await;
    let mut rpc = harness.rpc().await;

    harness.server.set_tailscale(None).await.unwrap();
    assert!(!first.listening());
    assert_eq!(*first.status().borrow(), Status::Stopped);
    assert_eq!(tailnet_status(&harness), None);
    // Loopback clients carry on, and the server is back to this machine only.
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert!(config.is_object());
    let local: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(local["auth"]["policy"], "loopback-browser");

    // And on again, as a new device with the name asked for.
    let mut renamed = on().unwrap();
    renamed.hostname = "kiln-mac".into();
    harness.server.set_tailscale(Some(renamed)).await.unwrap();
    let second = listening(&launcher).await;
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(launcher.configs()[1].hostname, "kiln-mac");
    let (status, _) = request(&second, "100.64.0.7:5000", "GET", "/api/auth/session", None).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn the_sign_in_link_and_a_tailnet_without_https_show_in_the_runtime_state() {
    let launcher = FakeLauncher::new(Status::NeedsLogin {
        url: Some("https://login.tailscale.com/a/abc".into()),
    });
    let harness = start(launcher.clone(), on()).await;
    eventually("the sign-in link is published", || {
        (tailnet_status(&harness)
            == Some(Status::NeedsLogin {
                url: Some("https://login.tailscale.com/a/abc".into()),
            }))
        .then_some(())
    })
    .await;

    let node = launcher.last().unwrap();
    node.fail_listen("tsnet: you must enable HTTPS in the admin panel to proceed");
    node.set_status(FakeLauncher::running(DNS_NAME));
    let failed = eventually("the failure is published", || {
        tailnet_status(&harness).filter(|s| matches!(s, Status::Failed { .. }))
    })
    .await;
    assert_eq!(
        failed,
        Status::Failed {
            reason: "tsnet: you must enable HTTPS in the admin panel to proceed".into()
        }
    );
    // A device that cannot serve leaves the tailnet rather than idling on it.
    assert_eq!(*node.status().borrow(), Status::Stopped);
}

/// Signed in is not yet serving: until the TLS listener is up (the certificate can take half a
/// minute) the device reads as starting, the server is not remotely reachable, and pairing links
/// do not point at it.
#[tokio::test]
async fn the_device_counts_as_serving_only_once_its_listener_is_up() {
    let launcher = FakeLauncher::new(Status::Starting);
    let harness = start(launcher.clone(), on()).await;
    let node = launcher.last().unwrap();
    node.hold_listen(true);
    node.set_status(FakeLauncher::running(DNS_NAME));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(tailnet_status(&harness), Some(Status::Starting));
    let local: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(local["auth"]["policy"], "loopback-browser");

    node.hold_listen(false);
    eventually("the device serves", || {
        (tailnet_status(&harness) == Some(FakeLauncher::running(DNS_NAME))).then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_build_without_tailscale_still_serves_and_says_why_the_device_is_missing() {
    let launcher = FakeLauncher::refusing("this build of Kiln has no built-in Tailscale");
    let harness = start(launcher, on()).await;
    let ok = harness
        .http
        .get(harness.url("/api/auth/session"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(
        tailnet_status(&harness),
        Some(Status::Failed {
            reason: "this build of Kiln has no built-in Tailscale".into()
        })
    );
    assert!(harness.server.set_tailscale(on()).await.is_err());
}
