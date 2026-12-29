//! Switching network access and built-in Tailscale over the control socket of a running server.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kiln_server::control::{self, NetworkWatch, Reply, Request};
use kiln_server::network::{DESKTOP_SETTINGS_FILE, Exposure, NetworkChange, NetworkState};
use kiln_server::{App, RunningServer};
use kiln_tailnet::Status;
use kiln_tailnet::fake::FakeLauncher;

const SIGN_IN: &str = "https://login.tailscale.com/a/abc";

async fn serve(home: &Path, started_by_app: bool, launcher: Arc<FakeLauncher>) -> RunningServer {
    let mut options = support::options(home);
    options.started_by_app = started_by_app;
    options.tailnet_launcher = launcher;
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    app.serve(registry).await.unwrap()
}

fn launcher() -> Arc<FakeLauncher> {
    FakeLauncher::new(Status::NeedsLogin {
        url: Some(SIGN_IN.into()),
    })
}

async fn ask(home: &Path, change: NetworkChange) -> Reply {
    let request = Request::ChangeNetwork { change };
    control::request(home, &request).await.unwrap()
}

async fn changed(home: &Path, change: NetworkChange) -> NetworkState {
    match ask(home, change).await {
        Reply::Network(state) => state,
        other => panic!("{other:?}"),
    }
}

async fn refused(home: &Path, change: NetworkChange) -> String {
    match ask(home, change).await {
        Reply::Refused { reason } => reason,
        other => panic!("{other:?}"),
    }
}

fn access(exposure: Exposure, save: bool) -> NetworkChange {
    NetworkChange::Access { exposure, save }
}

fn saved(home: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read(home.join(DESKTOP_SETTINGS_FILE)).ok()?;
    Some(serde_json::from_slice(&text).unwrap())
}

async fn until(watch: &mut NetworkWatch, accept: impl Fn(&NetworkState) -> bool) -> NetworkState {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let state = watch.next().await.unwrap();
            if accept(&state) {
                return state;
            }
        }
    })
    .await
    .expect("the state in time")
}

#[tokio::test]
async fn network_access_is_switched_and_saved_without_closing_connections() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let home = tempfile::tempdir().unwrap();
    let server = serve(home.path(), true, launcher()).await;
    let port = server.local_addr().port();
    let mut kept = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();

    let state = changed(home.path(), access(Exposure::NetworkAccessible, true)).await;

    assert_eq!(state.exposure, Exposure::NetworkAccessible);
    assert_eq!(state.port, port);
    assert_eq!(server.local_addr().to_string(), format!("0.0.0.0:{port}"));
    let expected = serde_json::json!({"serverExposureMode": "network-accessible"});
    assert_eq!(saved(home.path()), Some(expected));
    kept.write_all(b"GET /.well-known/t3/environment HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut start = [0; 12];
    kept.read_exact(&mut start).await.unwrap();
    assert_eq!(&start, b"HTTP/1.1 200");
    server.shutdown().await;
}

/// `--remote-access` and `--local-only`.
#[tokio::test]
async fn a_change_for_now_is_not_saved_and_choosing_the_same_later_saves_it() {
    let home = tempfile::tempdir().unwrap();
    let server = serve(home.path(), true, launcher()).await;

    let state = changed(home.path(), access(Exposure::NetworkAccessible, false)).await;
    assert_eq!(state.exposure, Exposure::NetworkAccessible);
    assert_eq!(saved(home.path()), None);

    changed(home.path(), access(Exposure::NetworkAccessible, true)).await;
    let saved = saved(home.path()).unwrap();
    assert_eq!(saved["serverExposureMode"], "network-accessible");
    server.shutdown().await;
}

#[tokio::test]
async fn tailscale_is_switched_and_its_progress_follows() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(DESKTOP_SETTINGS_FILE),
        r#"{"serverExposureMode": "network-accessible",
            "kilnBuiltInTailscale": {"enabled": false, "hostname": "work-mac"}}"#,
    )
    .unwrap();
    let launcher = launcher();
    let server = serve(home.path(), true, launcher.clone()).await;
    let mut watch = control::watch_network(home.path()).await.unwrap();
    let before = watch.next().await.unwrap();
    assert!(before.tailscale.available);
    assert!(!before.tailscale.enabled);
    assert_eq!(before.tailscale.hostname, "work-mac");

    let state = changed(home.path(), NetworkChange::Tailscale { enabled: true }).await;
    assert!(state.tailscale.enabled);
    assert_eq!(launcher.configs()[0].hostname, "work-mac");
    let signing_in = Some(Status::NeedsLogin {
        url: Some(SIGN_IN.into()),
    });
    until(&mut watch, |state| state.tailscale.status == signing_in).await;
    let running = FakeLauncher::running("work-mac.tail1234.ts.net");
    launcher.last().unwrap().set_status(running.clone());
    until(&mut watch, |state| {
        state.tailscale.status == Some(running.clone())
    })
    .await;

    let rename = |name: &str| NetworkChange::TailscaleHostname {
        hostname: Some(name.into()),
    };
    let renamed = changed(home.path(), rename("My Studio")).await;
    assert_eq!(renamed.tailscale.hostname, "my-studio");
    assert_eq!(launcher.configs()[1].hostname, "my-studio");
    let reason = refused(home.path(), rename(" ✓ ")).await;
    assert!(reason.contains("not a device name"), "{reason}");

    // Beside the choice that was there.
    let expected = serde_json::json!({
        "serverExposureMode": "network-accessible",
        "kilnBuiltInTailscale": {"enabled": true, "hostname": "my-studio"},
    });
    assert_eq!(saved(home.path()), Some(expected));

    changed(home.path(), NetworkChange::Tailscale { enabled: false }).await;
    until(&mut watch, |state| state.tailscale.status.is_none()).await;
    server.shutdown().await;
    assert!(watch.next().await.is_err(), "it ends with the server");
}

#[tokio::test]
async fn a_device_that_cannot_start_is_refused_with_its_reason_and_not_saved() {
    let home = tempfile::tempdir().unwrap();
    let server = serve(home.path(), true, FakeLauncher::refusing("no network")).await;
    let reason = refused(home.path(), NetworkChange::Tailscale { enabled: true }).await;
    assert!(reason.contains("no network"), "{reason}");
    assert_eq!(saved(home.path()), None);
    server.shutdown().await;
}

#[tokio::test]
async fn the_users_own_server_refuses_changes_but_can_be_watched() {
    let home = tempfile::tempdir().unwrap();
    let server = serve(home.path(), false, launcher()).await;
    for change in [
        access(Exposure::NetworkAccessible, true),
        NetworkChange::Tailscale { enabled: true },
        NetworkChange::TailscaleHostname { hostname: None },
    ] {
        let reason = refused(home.path(), change).await;
        assert!(reason.contains("not started by the app"), "{reason}");
    }
    assert_eq!(saved(home.path()), None);
    let mut watch = control::watch_network(home.path()).await.unwrap();
    let state = watch.next().await.unwrap();
    assert_eq!(state.exposure, Exposure::LocalOnly);
    assert!(!state.tailscale.enabled);
    server.shutdown().await;
}

/// The requests are no RPC methods, whatever a paired device's scopes.
#[tokio::test]
async fn a_paired_device_cannot_change_them() {
    let home = tempfile::tempdir().unwrap();
    let server = serve(home.path(), true, launcher()).await;
    let addr = server.local_addr();
    let harness = support::Harness {
        home,
        server,
        base: format!("http://{addr}"),
        http: reqwest::Client::new(),
    };
    let mut device = harness.rpc().await;

    for request in [
        Request::Stop { pid: None },
        Request::WatchNetwork,
        Request::ChangeNetwork {
            change: access(Exposure::NetworkAccessible, true),
        },
        Request::ChangeNetwork {
            change: NetworkChange::Tailscale { enabled: true },
        },
    ] {
        let request = serde_json::to_value(&request).unwrap();
        let name = request["type"].as_str().unwrap().to_owned();
        for method in [name.clone(), format!("server.{name}")] {
            assert!(device.call(&method, request.clone()).await.is_err());
        }
    }
    // What it may change of the server's settings doesn't reach these either.
    let patch = serde_json::json!({"patch": {
        "serverExposureMode": "network-accessible",
        "kilnBuiltInTailscale": {"enabled": true},
    }});
    let _ = device.call("server.updateSettings", patch).await;

    assert_eq!(harness.server.local_addr(), addr);
    assert_eq!(*harness.server.tailnet_status().borrow(), None);
    assert_eq!(saved(harness.home.path()), None);
    harness.stop().await;
}
